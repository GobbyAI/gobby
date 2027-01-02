//! Offline access to the token event ledger.

use std::io::{self, Write};
use std::time::Duration;

use clap::Args;
use gobby_core::bootstrap::postgres_database_url_from_bootstrap_file;
use gobby_core::machine::read_local_machine_id;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::project::{find_project_root, read_project_id};
use gobby_core::tool_error_text::sanitize_record_text;
use gobby_sessions::token_audit::{self, Options, Scope};
use gobby_sessions::usage::{LedgerStats, ledger_stats};

#[derive(Args, Debug)]
pub struct StatsOptions {
    #[arg(long, allow_hyphen_values = true)]
    project: Option<String>,
}

#[derive(Args, Debug)]
pub struct AuditOptions {
    #[arg(long, allow_hyphen_values = true)]
    session: Option<String>,
    #[arg(long)]
    all: bool,
    #[arg(long)]
    fix: bool,
    #[arg(long, allow_hyphen_values = true)]
    project: Option<String>,
}

pub fn audit(options: AuditOptions) -> i32 {
    let scope = match (options.all, options.session.as_deref()) {
        (true, _) => Scope::All,
        (false, Some(session)) if !session.is_empty() => Scope::Session(session),
        _ => {
            let _ = writeln!(io::stderr().lock(), "Error: Provide --session or --all");
            return 2;
        }
    };
    let result = runtime().and_then(|runtime| {
        runtime.block_on(async {
            let repair_on = if options.fix {
                let machine = read_local_machine_id().map_err(|error| {
                    token_audit::AuditError::Input(format!(
                        "Could not read the local machine ID ({})",
                        error.code()
                    ))
                })?;
                Some(machine.parse().map_err(|_| {
                    token_audit::AuditError::Input("The local machine ID is not a UUID".into())
                })?)
            } else {
                None
            };
            let pool = ledger_pool("gobby-gdaemon-token-ledger-audit")?;
            let current_project = std::env::current_dir()
                .ok()
                .and_then(|cwd| find_project_root(&cwd))
                .and_then(|root| read_project_id(&root).ok())
                .and_then(|id| id.parse().ok());
            Ok(token_audit::audit(
                &pool,
                Options {
                    scope,
                    project: options.project.as_deref().filter(|value| !value.is_empty()),
                    current_project,
                    repair_on,
                },
            )
            .await?)
        })
    });
    match result {
        Ok(report) => {
            let mut output = io::stdout().lock();
            let mut errors = io::stderr().lock();
            let failed = output
                .write_all(report.stdout.as_bytes())
                .and_then(|()| output.flush())
                .is_err();
            let _ = errors.write_all(report.stderr.as_bytes());
            i32::from(report.failed || failed)
        }
        Err(error) => {
            let message = error.downcast_ref::<token_audit::AuditError>().map_or_else(
                || "Could not read or repair the token event ledger.".into(),
                |error| error.to_string(),
            );
            let _ = writeln!(
                io::stderr().lock(),
                "Error: {}",
                sanitize_record_text(&message)
            );
            1
        }
    }
}

pub fn stats(options: StatsOptions) -> i32 {
    match runtime().ok().and_then(|runtime| {
        runtime
            .block_on(read_stats(options.project.as_deref()))
            .ok()
    }) {
        Some(Some(report)) => {
            let mut output = io::stdout().lock();
            i32::from(
                serde_json::to_writer(&mut output, &report).is_err()
                    || output
                        .write_all(b"\n")
                        .and_then(|()| output.flush())
                        .is_err(),
            )
        }
        Some(None) => {
            if let Some(project) = options.project {
                let _ = writeln!(
                    io::stderr().lock(),
                    "Project not found: {}",
                    sanitize_record_text(&project)
                );
            }
            1
        }
        None => {
            let _ = writeln!(
                io::stderr().lock(),
                "Error: Could not read token event ledger statistics."
            );
            1
        }
    }
}

async fn read_stats(project: Option<&str>) -> anyhow::Result<Option<LedgerStats>> {
    let pool = ledger_pool("gobby-gdaemon-token-ledger-stats")?;
    Ok(pool
        .read_snapshot(async |tx| ledger_stats(tx, project).await)
        .await?)
}

fn runtime() -> anyhow::Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?)
}

fn ledger_pool(application_name: &str) -> anyhow::Result<Pool> {
    let url = match std::env::var("GOBBY_DATABASE_URL")
        .ok()
        .filter(|url| !url.trim().is_empty())
    {
        Some(url) => url,
        None => {
            let home = gobby_core::gobby_home()?;
            postgres_database_url_from_bootstrap_file(
                &gobby_core::bootstrap::runtime_bootstrap_path(&home),
            )?
            .ok_or_else(|| anyhow::anyhow!("database URL is unavailable"))?
        }
    };
    Ok(Pool::build(
        &url,
        PoolSettings {
            max_size: 2,
            application_name: application_name.into(),
            acquire_timeout: Duration::from_secs(10),
        },
    )?)
}
