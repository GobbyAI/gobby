//! `gdaemon hub-backup`: backs up every hub datastore, or restores one backup.

use std::path::PathBuf;

use super::{Caller, not_ported};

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
    },
    /// Restore the files archive and logical PostgreSQL backup.
    Restore {
        backup: PathBuf,
        #[arg(long)]
        clean: bool,
    },
}

pub fn run(options: Options, caller: Caller) -> i32 {
    match options.action {
        Some(Action::Run { output }) => drop(output),
        Some(Action::Restore { backup, clean }) => drop((backup, clean)),
        None => (),
    }
    not_ported("hub-backup", caller)
}

/// Run with the supplied caller admission decision.
pub fn run_admitted(options: Options, _refusal: impl FnOnce(&str) -> Option<&'static str>) -> i32 {
    run(options, Caller::with_agent_token(false))
}

#[cfg(test)]
use gobby_maintenance::hub_backup::{manifest::HubBackupManifest, volumes::ColdServiceLimits};
#[cfg(test)]
use gobby_runtime::config::ActiveState;

#[cfg(test)]
type ReadState = Result<Option<ActiveState>, Box<dyn std::error::Error + Send + Sync>>;

#[cfg(test)]
async fn capture_with_config(
    _read_state: impl Future<Output = ReadState>,
    _capture: impl AsyncFnOnce(ColdServiceLimits) -> Result<HubBackupManifest, String>,
) -> Result<HubBackupManifest, String> {
    Err("hub-backup runtime is not wired".into())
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
            async |limits| {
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
            async |_| {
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
