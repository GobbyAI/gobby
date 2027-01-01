#![deny(clippy::print_stderr)]

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use gobby_core::degradation::redact_database_url;
use gobby_core::family::ConfigEpoch;
use gobby_core::postgres::connect_readwrite;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaIdentityContract, SchemaRunner};
use gobby_daemon::family_start::{ActiveConfigSource, ConfigEpochSource};
use gobby_daemon::front_door::compare;
use gobby_daemon::front_door::waivers::WaiverManifest;
use gobby_daemon::lifecycle::pid_file::{InheritedClaimError, InheritedClaimInput};
use gobby_daemon::lifecycle::reexec::{ReexecTarget, reexec_self};
use gobby_daemon::logging;
use gobby_daemon::oneshot::{Caller, Oneshot};
use gobby_daemon::periodic::sweep::run_sweep_cli;
use gobby_daemon::serve::ServeExit;
use gobby_daemon::startup::hub::{
    DriverFailure, SchemaConnectUnavailable, resolve_database_url, transient_schema_failure,
    verify_database_identity,
};
use gobby_sessions::transcript_check::{self, CheckError, Report};
use gobby_sessions::transcripts::paths::TranscriptFolders;

#[cfg(all(test, unix))]
#[path = "main/tests.rs"]
mod tests;

#[cfg(unix)]
mod node_cli;

#[derive(Debug, Parser)]
#[command(name = "gdaemon", version, about = "Gobby schema authority")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Inspect or set up a Gobby node.
    #[cfg(unix)]
    Node {
        #[command(subcommand)]
        command: node_cli::NodeCommand,
    },
    Schema {
        #[command(subcommand)]
        command: SchemaCommand,
    },
    /// Own the public HTTP and WS ports and proxy to the Python backend.
    Serve {
        /// The process this one replaces, waited for before anything starts.
        #[cfg(windows)]
        #[arg(long, hide = true)]
        after_pid: Option<u32>,
    },
    /// Summarize the front-door compare log; exits 1 on any diff, native_error or
    /// mismatch, and on an empty window.
    CompareReport {
        /// Count only records at or after this Unix time in seconds.
        #[arg(long)]
        since: Option<i64>,
    },
    /// Sign in to an external MCP server as the operator.
    McpAuth {
        name: String,
        #[arg(long)]
        project_id: Option<uuid::Uuid>,
        #[arg(long, default_value_t = 300.0)]
        timeout: f64,
        #[arg(long)]
        shape: bool,
    },
    Transcripts {
        #[command(subcommand)]
        command: TranscriptsCommand,
    },
    #[command(flatten)]
    Oneshot(Oneshot),
}

#[derive(Debug, Subcommand)]
enum TranscriptsCommand {
    /// Report this hub's sessions whose stored transcript path the Rust readers would refuse.
    /// Read only. Exits 0 when none is stale, 1 when any is, 2 when the check cannot run.
    Check {
        #[arg(long, value_enum, default_value_t = ReportFormat::Text)]
        format: ReportFormat,
    },
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum ReportFormat {
    Text,
    Json,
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

/// The identity of the pane a daemon was started from, and that pane's agent token. They name one
/// terminal, so no child of the daemon may inherit them. The worker removes the same pane names
/// (`IDENTITY_ENV_VARS`, `src/gobby/agents/constants.py`).
const INHERITED_IDENTITY: [&str; 8] = [
    "GOBBY_TERMINAL_ID",
    "GOBBY_NODE_ID",
    "GOBBY_NODE_REF",
    "GOBBY_WORKSPACE_ID",
    "GOBBY_TAB_ID",
    "GOBBY_PANE_ID",
    "GOBBY_PANE_REF",
    gobby_core::local_token::AGENT_API_TOKEN_ENV,
];

fn main() -> Result<()> {
    gobby_daemon::panic_line::install();
    if let Some(code) = gobby_core::child::dispatch_watchdog() {
        std::process::exit(code);
    }
    if let Some(code) = gobby_daemon::nodes::agents::launch::dispatch_private_stdin() {
        std::process::exit(code);
    }
    let agent_seat = std::env::var_os("GOBBY_AGENT_RUN_ID").is_some_and(|value| !value.is_empty());
    // SAFETY: both early dispatches return without starting a thread, so no other thread reads
    // the environment.
    let inherited = unsafe { InheritedClaimInput::capture() };
    // Before the loop below removes the agent token that marks a spawned caller.
    let caller = Caller::capture();
    for name in INHERITED_IDENTITY {
        // SAFETY: still before any thread, logging, runtime or subprocess exists.
        unsafe { std::env::remove_var(name) };
    }
    // Before any thread exists: the local offset read is refused once others run.
    logging::install_pre_config();
    logging::capture_local_offset();
    let target = ReexecTarget::capture();
    let cli = Cli::parse();
    // Only `serve` may adopt a handed-over claim; any other command refuses it unread.
    if inherited.is_some() && !matches!(cli.command, Command::Serve { .. }) {
        return Err(InheritedClaimError::WrongCommand.into());
    }
    let verifying = matches!(
        &cli.command,
        Command::Schema {
            command: SchemaCommand::Verify
        }
    );
    let result = match cli.command {
        #[cfg(unix)]
        Command::Node { command } => node_cli::run(command),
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
        } => run_sweep_cli(age_hours),
        Command::Serve {
            #[cfg(windows)]
            after_pid,
        } => {
            #[cfg(windows)]
            if let Some(pid) = after_pid {
                gobby_daemon::lifecycle::reexec::await_predecessor(pid)?;
            }
            serve(target, inherited)
        }
        Command::CompareReport { since } => compare_report(since),
        Command::McpAuth {
            name,
            project_id,
            timeout,
            shape,
        } => gobby_daemon::mcp::oauth::cli::run(&name, project_id, timeout, shape, agent_seat),
        Command::Transcripts {
            command: TranscriptsCommand::Check { format },
        } => check_transcripts(format),
        Command::Oneshot(oneshot) => std::process::exit(oneshot.run(caller)),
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

/// Serves, then re-executes `target` when a restart asked for it. A re-exec that fails exits 1,
/// and the service manager starts gdaemon again.
fn serve(
    target: std::io::Result<ReexecTarget>,
    inherited: Option<InheritedClaimInput>,
) -> Result<()> {
    match gobby_daemon::serve::run(inherited)? {
        ServeExit::Exit => Ok(()),
        ServeExit::ReExec => {
            let error = match target {
                Ok(target) => reexec_self(&target),
                Err(error) => anyhow::Error::new(error).context("no re-exec target at start"),
            };
            tracing::error!(target: "gobby.daemon", "restart failed: {error:#}");
            Err(error)
        }
    }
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

/// Prints the transcript check's report and exits with its code. A check that cannot run
/// prints its class alone, never its cause.
fn check_transcripts(format: ReportFormat) -> Result<()> {
    let report = match run_transcript_check() {
        Ok(report) => report,
        Err(error) => {
            logging::raw_stderr(&error.to_string());
            std::process::exit(error.exit_code());
        }
    };
    match format {
        ReportFormat::Text => print!("{}", report.render_text()),
        ReportFormat::Json => println!("{}", serde_json::to_string(&report)?),
    }
    let code = report.exit_code();
    if code != 0 {
        std::process::exit(code);
    }
    Ok(())
}

fn run_transcript_check() -> Result<Report, CheckError> {
    let gobby_home = gobby_core::gobby_home().map_err(|_| CheckError::NoHubId)?;
    let user_home = std::env::home_dir().ok_or(CheckError::ConfigUnreadable)?;
    let database_url = resolve_database_url().map_err(|_| CheckError::DatabaseUnreachable)?;
    let epoch = active_epoch(&database_url, &gobby_home)?;
    let folders = TranscriptFolders::new(&user_home, Some(&epoch));
    transcript_check::check(&database_url, &gobby_home, &folders)
}

/// The active configuration, read as the daemon's own epoch source reads it.
fn active_epoch(database_url: &str, gobby_home: &Path) -> Result<ConfigEpoch, CheckError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| CheckError::ConfigUnreadable)?;
    runtime.block_on(async {
        let pool = Pool::build(
            database_url,
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-transcript-check".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .map_err(|_| CheckError::DatabaseUnreachable)?;
        // A hub that cannot be reached is told apart from a configuration that cannot be read.
        drop(
            pool.get()
                .await
                .map_err(|_| CheckError::DatabaseUnreachable)?,
        );
        let source = ActiveConfigSource {
            pool: Arc::new(pool),
            token: gobby_core::grant::deployment_token(gobby_home),
        };
        source
            .read()
            .await
            .map_err(|_| CheckError::ConfigUnreadable)
    })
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
    // Restart and cutover run the preflight before they stop the daemon, so a start that the
    // routes would refuse is refused here.
    if data_preflight && let Some(path) = gobby_core::bootstrap::bootstrap_path() {
        gobby_daemon::serve::check_start_routes(&path)?;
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
