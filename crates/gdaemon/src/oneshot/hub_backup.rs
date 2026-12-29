//! `gdaemon hub-backup`: backs up every hub datastore, or restores one backup.

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
use std::path::Path;
use std::path::PathBuf;

use gobby_core::activation;
#[cfg(any(target_os = "linux", target_vendor = "apple"))]
use gobby_core::{bootstrap, child::CancelSignal, deployment::deployment_token};
#[cfg(any(test, target_os = "linux", target_vendor = "apple"))]
use gobby_maintenance::hub_backup::{manifest::HubBackupManifest, volumes::ColdServiceLimits};
#[cfg(any(target_os = "linux", target_vendor = "apple"))]
use gobby_maintenance::{
    hub_backup::restore,
    postgres_backup::{HubDatabase, PostgresBackup},
};
#[cfg(any(test, target_os = "linux", target_vendor = "apple"))]
use gobby_runtime::config::ActiveState;

use super::Caller;
use crate::logging;

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
mod sources;

const HELD: &str = "gdaemon hub-backup is not active yet. Use Python's hub-backup command.";

#[derive(Debug, clap::Args)]
pub struct Options {
    #[command(subcommand)]
    action: Option<Action>,
}

#[derive(Debug, clap::Subcommand)]
enum Action {
    /// Capture and verify a hub backup.
    Run {
        #[arg(long)]
        output: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Restore the files archive and logical PostgreSQL backup.
    Restore {
        backup: PathBuf,
        #[arg(long)]
        clean: bool,
    },
}

pub fn run(options: Options, caller: Caller) -> i32 {
    run_admitted(options, |operation| {
        activation::refusal(operation, caller.agent_token_present()).or(Some(HELD))
    })
}

/// Run with the supplied caller admission decision.
pub fn run_admitted(options: Options, refusal: impl FnOnce(&str) -> Option<&'static str>) -> i32 {
    let result = match refusal("hub-backup") {
        Some(reason) => Err(reason.to_owned()),
        None => options
            .action
            .ok_or_else(|| "Choose hub-backup run or hub-backup restore".into())
            .and_then(perform),
    };
    match result {
        Ok(output) => {
            println!("{output}");
            0
        }
        Err(reason) => {
            logging::raw_stderr(&format!("Error: {reason}"));
            1
        }
    }
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
fn perform(action: Action) -> Result<String, String> {
    let home = gobby_core::gobby_home().map_err(|_| "the Gobby home is unavailable")?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|_| "the hub-backup runtime could not start")?;
    let environment = std::env::vars_os()
        .filter(|(key, _)| key != "GOBBY_DATABASE_URL")
        .collect();
    let postgres = PostgresBackup::new(home, environment);
    runtime.block_on(async {
        let cancel = CancelSignal::new();
        super::managed_services::cancel_on_signal(cancel.clone());
        match action {
            Action::Run { output, json } => run_backup(&postgres, output, json, &cancel).await,
            Action::Restore { backup, clean } => {
                let url = std::env::var("GOBBY_DATABASE_URL")
                    .ok()
                    .filter(|value| !value.trim().is_empty())
                    .ok_or("GOBBY_DATABASE_URL must name the restore target")?;
                let files_home = files_home(&postgres.home)?;
                let request = restore::RestoreRequest {
                    backup: &backup,
                    files_home: &files_home,
                    database_url: &url,
                    clean,
                };
                restore::restore(&postgres, &HubDatabase, request, &cancel).await?;
                Ok("Hub backup restored".into())
            }
        }
    })
}

#[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
fn perform(action: Action) -> Result<String, String> {
    match action {
        Action::Run { output, json } => drop((output, json)),
        Action::Restore { backup, clean } => drop((backup, clean)),
    }
    Err("Native hub backup is unavailable on this platform".into())
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
fn files_home(home: &Path) -> Result<PathBuf, String> {
    bootstrap::read_files_home_view_at(&home.join("bootstrap.yaml"))
        .map_err(|_| "the local files_home could not be read")?
        .files_home
        .ok_or_else(|| "a local files_home is required".into())
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
async fn run_backup(
    postgres: &PostgresBackup,
    output: Option<PathBuf>,
    json: bool,
    cancel: &CancelSignal,
) -> Result<String, String> {
    const UNREADABLE: &str = "the hub backup configuration could not be read";
    let url =
        bootstrap::postgres_database_url_from_bootstrap_file(&postgres.home.join("bootstrap.yaml"))
            .map_err(|_| UNREADABLE)?
            .ok_or(UNREADABLE)?;
    let pool = std::sync::Arc::new(crate::native_pools::build_serve(&url).map_err(|_| UNREADABLE)?);
    let token = deployment_token(&postgres.home);
    let files_home = files_home(&postgres.home)?;
    let output = output.unwrap_or_else(|| {
        postgres
            .home
            .join("backups/hub")
            .join(chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string())
    });
    let manifest = capture_with_config(
        gobby_runtime::config::active_state(&pool, &token),
        async |limits, active| {
            let sources =
                sources::Sources::admit(postgres, &url, &pool, active.as_ref(), cancel).await?;
            sources
                .capture(postgres, &url, &output, &files_home, limits, cancel)
                .await
        },
    )
    .await?;
    if json {
        serde_json::to_string(&manifest)
            .map_err(|_| "the hub backup report could not be encoded".into())
    } else {
        Ok(format!("Hub backup verified: {}", output.display()))
    }
}

#[cfg(any(test, target_os = "linux", target_vendor = "apple"))]
type ReadState = Result<Option<ActiveState>, Box<dyn std::error::Error + Send + Sync>>;

#[cfg(any(test, target_os = "linux", target_vendor = "apple"))]
async fn capture_with_config(
    read_state: impl Future<Output = ReadState>,
    capture: impl AsyncFnOnce(
        ColdServiceLimits,
        Option<ActiveState>,
    ) -> Result<HubBackupManifest, String>,
) -> Result<HubBackupManifest, String> {
    let state = read_state
        .await
        .map_err(|_| "the hub backup configuration could not be read")?;
    let seconds = |key| {
        state
            .as_ref()
            .and_then(|active| active.document.active_values.get(key))
            .or_else(|| gobby_core::config::exact_key_default(key))
            .and_then(serde_json::Value::as_u64)
            .and_then(|value| u32::try_from(value).ok())
            .filter(|value| *value > 0)
            .ok_or_else(|| format!("Invalid hub backup timing: {key}"))
    };
    let limits = ColdServiceLimits {
        stop_grace_seconds: seconds("hub_backup.volume_stop_grace_seconds")?,
        restart_health_seconds: seconds("hub_backup.volume_restart_health_seconds")?,
    };
    capture(limits, state).await
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::future::ready;

    use serde_json::json;

    use super::*;

    #[tokio::test]
    async fn one_published_config_supplies_both_capture_timings() -> anyhow::Result<()> {
        let document = serde_json::from_value(json!({
            "desired_values": {
                "hub_backup.volume_stop_grace_seconds": 45,
                "hub_backup.volume_restart_health_seconds": 120,
            },
            "active_values": {
                "hub_backup.volume_stop_grace_seconds": 27,
                "hub_backup.volume_restart_health_seconds": 51,
            },
            "desired_overrides": {},
            "pending_restart_keys": [],
            "failed_live_keys": {},
            "desired_bindings": {},
            "active_bindings": {},
        }))?;
        let reads = Cell::new(0);
        let received = Cell::new(None);
        let result = capture_with_config(
            async {
                reads.set(reads.get() + 1);
                Ok(Some(ActiveState {
                    revision: 7,
                    document,
                }))
            },
            async |limits, _| {
                assert_eq!(reads.get(), 1, "capture must follow the configuration read");
                received.set(Some((
                    limits.stop_grace_seconds,
                    limits.restart_health_seconds,
                )));
                Err("fixture capture failure".into())
            },
        )
        .await;
        assert_eq!(received.get(), Some((27, 51)));
        assert_eq!(result.err().as_deref(), Some("fixture capture failure"));
        Ok(())
    }

    #[tokio::test]
    async fn unavailable_config_refuses_before_capture() {
        let started = Cell::new(false);
        let result = capture_with_config(
            ready(Err(std::io::Error::other("fixture hub unavailable").into())),
            async |_, _| {
                started.set(true);
                Err("fixture capture failure".into())
            },
        )
        .await;
        assert!(!started.get(), "capture reached the managed services");
        assert_eq!(
            result.err().as_deref(),
            Some("the hub backup configuration could not be read"),
        );
    }
}
