//! Offline operator reads of the token event ledger.

use std::io::{self, Write};
use std::time::Duration;

use clap::Args;
use gobby_core::bootstrap::postgres_database_url_from_bootstrap_file;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::tool_error_text::sanitize_record_text;
use gobby_sessions::usage::{LedgerStats, ledger_stats};

#[derive(Args, Debug)]
pub struct StatsOptions {
    #[arg(long, allow_hyphen_values = true)]
    project: Option<String>,
}

pub fn stats(options: StatsOptions) -> i32 {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();
    match runtime.ok().and_then(|runtime| {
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
    let url = match std::env::var("GOBBY_DATABASE_URL")
        .ok()
        .filter(|url| !url.trim().is_empty())
    {
        Some(url) => url,
        None => {
            let home = gobby_core::gobby_home()?;
            postgres_database_url_from_bootstrap_file(&home.join("bootstrap.yaml"))?
                .ok_or_else(|| anyhow::anyhow!("database URL is unavailable"))?
        }
    };
    let pool = Pool::build(
        &url,
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-token-ledger-stats".into(),
            acquire_timeout: Duration::from_secs(10),
        },
    )?;
    Ok(pool
        .read_snapshot(async |tx| ledger_stats(tx, project).await)
        .await?)
}
