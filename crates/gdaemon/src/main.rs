#![deny(clippy::print_stderr)]

use std::env;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use gobby_core::bootstrap::{bootstrap_path, postgres_database_url_from_bootstrap_file};
use gobby_core::degradation::redact_database_url;
use gobby_core::postgres::connect_readwrite;
use gobby_core::schema::{
    SchemaIdentityContract, SchemaRunner, sweep_test_schemas as sweep_orphaned_test_schemas,
};
use gobby_daemon::front_door::compare;
use gobby_daemon::front_door::waivers::WaiverManifest;
use gobby_daemon::logging;
use gobby_daemon::startup::hub::{
    DriverFailure, SchemaConnectUnavailable, transient_schema_failure, verify_database_identity,
};
use time::OffsetDateTime;

const DATABASE_URL_ENV: &str = "GOBBY_DATABASE_URL";

#[derive(Debug, Parser)]
#[command(name = "gdaemon", version, about = "Gobby schema authority")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    Schema {
        #[command(subcommand)]
        command: SchemaCommand,
    },
    /// Own the public HTTP and WS ports and proxy to the Python backend.
    Serve,
    /// Summarize the front-door compare log; exits 1 on any diff, native_error or
    /// mismatch, and on an empty window.
    CompareReport {
        /// Count only records at or after this Unix time in seconds.
        #[arg(long)]
        since: Option<i64>,
    },
}

#[derive(Debug, Subcommand)]
enum SchemaCommand {
    Apply {
        #[arg(long)]
        schema: Option<String>,
    },
    Plan {
        #[arg(long)]
        schema: Option<String>,
    },
    Preflight {
        #[arg(long)]
        schema: Option<String>,
    },
    SweepTestSchemas {
        #[arg(long, default_value_t = 1)]
        age_hours: u64,
    },
    Verify,
    Version {
        #[arg(long)]
        json: bool,
    },
}

fn main() -> Result<()> {
    // Before any thread exists: the local offset read is refused once others run.
    logging::install_pre_config();
    logging::capture_local_offset();
    let cli = Cli::parse();
    let verifying = matches!(
        &cli.command,
        Command::Schema {
            command: SchemaCommand::Verify
        }
    );
    let result = match cli.command {
        Command::Schema {
            command: SchemaCommand::Version { json },
        } => print_schema_identity(json),
        Command::Schema {
            command: SchemaCommand::Apply { schema },
        } => apply_schema(schema.as_deref()),
        Command::Schema {
            command: SchemaCommand::Plan { schema },
        } => inspect_schema(schema.as_deref(), false),
        Command::Schema {
            command: SchemaCommand::Preflight { schema },
        } => inspect_schema(schema.as_deref(), true),
        Command::Schema {
            command: SchemaCommand::Verify,
        } => verify_schema(),
        Command::Schema {
            command: SchemaCommand::SweepTestSchemas { age_hours },
        } => sweep_test_schemas(age_hours),
        Command::Serve => gobby_daemon::serve::run(),
        Command::CompareReport { since } => compare_report(since),
    };
    if let Err(error) = &result
        && verifying
        && transient_schema_failure(error)
    {
        logging::raw_stderr(&error.to_string());
        std::process::exit(75);
    }
    result
}

fn compare_report(since: Option<i64>) -> Result<()> {
    let path = compare::log_path(&gobby_core::gobby_home()?);
    let manifest = WaiverManifest::embedded()?;
    let report = compare::report(&path, since, &manifest)?;
    println!("{}", serde_json::to_string_pretty(&report)?);
    if !report.passes() {
        std::process::exit(1);
    }
    Ok(())
}

fn sweep_test_schemas(age_hours: u64) -> Result<()> {
    let age_seconds =
        i64::try_from(age_hours.saturating_mul(60 * 60)).context("--age-hours is too large")?;
    let cutoff_epoch = OffsetDateTime::now_utc()
        .unix_timestamp()
        .checked_sub(age_seconds)
        .context("--age-hours is too large")?;
    let database_url = resolve_database_url()?;
    let mut client = connect_readwrite(&database_url).map_err(|_| {
        anyhow::anyhow!(
            "failed to connect to the Gobby PostgreSQL hub at {}",
            redact_database_url(&database_url)
        )
    })?;
    let schema = client
        .query_one("SELECT current_schema()", &[])?
        .get::<_, Option<String>>(0)
        .context("PostgreSQL connection has no current schema")?;
    verify_database_identity(&mut SchemaRunner::new(&mut client, &schema)?, true)
        .map_err(DriverFailure::redact)?;
    let dropped = sweep_orphaned_test_schemas(&mut client, cutoff_epoch)?;
    println!("swept {dropped} orphaned PostgreSQL test schema(s)");
    Ok(())
}

fn apply_schema(schema: Option<&str>) -> Result<()> {
    if let Some(schema) = schema {
        validate_schema_name(schema)?;
    }
    let database_url = resolve_database_url()?;
    let mut client = connect_readwrite(&database_url).map_err(|_| {
        anyhow::anyhow!(
            "failed to connect to the Gobby PostgreSQL hub at {}",
            redact_database_url(&database_url)
        )
    })?;
    let schema = match schema {
        Some(schema) => schema.to_owned(),
        None => client
            .query_one("SELECT current_schema()", &[])?
            .get::<_, Option<String>>(0)
            .context("PostgreSQL connection has no current schema")?,
    };
    validate_schema_name(&schema)?;
    let report = SchemaRunner::new(&mut client, &schema)?.apply()?;
    println!(
        "schema {schema} ready (baseline_applied={}, migrations_applied={})",
        report.baseline_applied, report.migrations_applied
    );
    Ok(())
}

/// Report pending work, optionally proving it inside a rolled-back transaction.
///
/// Mirrors `apply_schema`'s connection handling only. It never calls
/// `verify_database_identity` and never calls `SchemaRunner::verify`: both bail
/// exactly when the database head differs from the embedded head, which is the
/// normal state of every migration-owing restart and of every cutover.
fn inspect_schema(schema: Option<&str>, data_preflight: bool) -> Result<()> {
    if let Some(schema) = schema {
        validate_schema_name(schema)?;
    }
    let database_url = resolve_database_url()?;
    let mut client = connect_readwrite(&database_url).map_err(|_| {
        anyhow::anyhow!(
            "failed to connect to the Gobby PostgreSQL hub at {}",
            redact_database_url(&database_url)
        )
    })?;
    let schema = match schema {
        Some(schema) => schema.to_owned(),
        None => client
            .query_one("SELECT current_schema()", &[])?
            .get::<_, Option<String>>(0)
            .context("PostgreSQL connection has no current schema")?,
    };
    validate_schema_name(&schema)?;
    let mut runner = SchemaRunner::new(&mut client, &schema)?;
    let (action, report) = if data_preflight {
        ("preflight", runner.preflight()?)
    } else {
        ("plan", runner.plan()?)
    };
    let versions = report
        .pending_versions
        .iter()
        .map(i32::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    println!(
        "schema {schema} {action}: database v{}, code v{}, baseline_pending={}, \
         pending_migrations={} [{versions}]",
        report.database_head,
        report.code_head,
        report.baseline_pending,
        report.pending_versions.len()
    );
    Ok(())
}

fn verify_schema() -> Result<()> {
    let database_url = resolve_database_url()?;
    let mut client = connect_readwrite(&database_url)
        .map_err(|_| SchemaConnectUnavailable(redact_database_url(&database_url)))?;
    let schema = client
        .query_one("SELECT current_schema()", &[])?
        .get::<_, Option<String>>(0)
        .context("PostgreSQL connection has no current schema")?;
    let report = verify_database_identity(&mut SchemaRunner::new(&mut client, &schema)?, false)
        .map_err(DriverFailure::redact)?
        .context("database schema is not initialized")?;
    println!(
        "schema verified (receipts={}, seed_rows={}, catalog_objects={})",
        report.checked_receipts, report.checked_seed_rows, report.checked_catalog_objects
    );
    Ok(())
}

fn validate_schema_name(schema: &str) -> Result<()> {
    let mut bytes = schema.bytes();
    let valid = (1..=63).contains(&schema.len())
        && matches!(bytes.next(), Some(byte) if byte.is_ascii_lowercase() || byte == b'_')
        && bytes.all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_');
    if valid {
        Ok(())
    } else {
        anyhow::bail!("invalid PostgreSQL schema name; expected ^[a-z_][a-z0-9_]{{0,62}}$")
    }
}

fn resolve_database_url() -> Result<String> {
    if let Some(database_url) = env::var_os(DATABASE_URL_ENV) {
        let database_url = database_url
            .into_string()
            .map_err(|_| anyhow::anyhow!("{DATABASE_URL_ENV} must be valid UTF-8"))?;
        if !database_url.trim().is_empty() {
            return Ok(database_url);
        }
    }
    let path = bootstrap_path().context("cannot resolve Gobby bootstrap path")?;
    postgres_database_url_from_bootstrap_file(&path)?
        .context("database_url is missing from bootstrap.yaml")
}

fn print_schema_identity(json: bool) -> Result<()> {
    let identity = SchemaIdentityContract::embedded();
    if json {
        println!("{}", serde_json::to_string(&identity)?);
    } else {
        println!("runner protocol: {}", identity.runner_protocol);
        println!(
            "baseline: v{} {}",
            identity.baseline_version, identity.baseline_checksum
        );
        println!(
            "latest: v{} {}",
            identity.latest_version, identity.latest_checksum
        );
        println!("assets root: {}", identity.assets_root_hash);
    }
    Ok(())
}
