//! `gdaemon hub-backup`: backs up every hub datastore, or restores one backup.

#[cfg(any(test, target_os = "linux", target_vendor = "apple"))]
use std::path::Path;
use std::path::PathBuf;

use gobby_core::activation;
#[cfg(any(target_os = "linux", target_vendor = "apple"))]
use gobby_core::{bootstrap, child::CancelSignal, deployment::deployment_token};
#[cfg(any(test, target_os = "linux", target_vendor = "apple"))]
use gobby_maintenance::hub_backup::{manifest::HubBackupManifest, volumes::ColdServiceLimits};
#[cfg(any(target_os = "linux", target_vendor = "apple"))]
use gobby_maintenance::{
    hub_backup::{integrity::backup_output_free_bytes, restore},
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
    /// Validate the backup target without taking the maintenance claim or writing output.
    Preflight {
        #[arg(long)]
        output: PathBuf,
    },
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
            Action::Preflight { output } => {
                backup(&postgres, Some(output), Backup::Preflight, &cancel).await
            }
            Action::Run { output, json } => {
                backup(&postgres, output, Backup::Capture { json }, &cancel).await
            }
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
        Action::Preflight { output } => drop(output),
        Action::Run { output, json } => drop((output, json)),
        Action::Restore { backup, clean } => drop((backup, clean)),
    }
    Err("Native hub backup is unavailable on this platform".into())
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
fn files_home(home: &Path) -> Result<PathBuf, String> {
    bootstrap::read_files_home_view_at(&bootstrap::runtime_bootstrap_path(home))
        .map_err(|_| "the local files_home could not be read")?
        .files_home
        .ok_or_else(|| "a local files_home is required".into())
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
enum Backup {
    Preflight,
    Capture { json: bool },
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
async fn backup(
    postgres: &PostgresBackup,
    output: Option<PathBuf>,
    action: Backup,
    cancel: &CancelSignal,
) -> Result<String, String> {
    const UNREADABLE: &str = "the hub backup configuration could not be read";
    let url = bootstrap::postgres_database_url_from_bootstrap_file(
        &bootstrap::runtime_bootstrap_path(&postgres.home),
    )
    .map_err(|_| UNREADABLE)?
    .ok_or(UNREADABLE)?;
    let output = output.unwrap_or_else(|| {
        postgres
            .home
            .join("backups/hub")
            .join(chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string())
    });
    require_backup_space(&output)?;
    let pool = std::sync::Arc::new(crate::native_pools::build_serve(&url).map_err(|_| UNREADABLE)?);
    let token = deployment_token(&postgres.home);
    let files_home = files_home(&postgres.home)?;
    capture_with_config(
        gobby_runtime::config::active_state(&pool, &token),
        async |limits, active| {
            let sources =
                sources::Sources::admit(postgres, &url, &pool, active.as_ref(), cancel).await?;
            match action {
                Backup::Preflight => Ok(serde_json::json!({"mode": sources.mode()}).to_string()),
                Backup::Capture { json } => {
                    let manifest = sources
                        .capture(postgres, &url, &output, &files_home, limits, cancel)
                        .await?;
                    Ok(backup_report(&manifest, &output, json))
                }
            }
        },
    )
    .await
}

#[cfg(any(test, target_os = "linux", target_vendor = "apple"))]
fn backup_report(manifest: &HubBackupManifest, output: &Path, json: bool) -> String {
    use gobby_core::json::{Json, indent::dumps2};
    use gobby_maintenance::hub_backup::manifest::MANIFEST_NAME;

    let manifest_path = output.join(MANIFEST_NAME);
    let artifacts = manifest.artifacts.len();
    if json {
        let stores = manifest.stores.iter().map(|(key, store)| {
            (
                key.clone(),
                Json::Object(vec![
                    (
                        "archive_verified".into(),
                        Json::Bool(store.archive_verified.verified),
                    ),
                    (
                        "restore_verified".into(),
                        Json::Bool(store.restore_verified.verified),
                    ),
                ]),
            )
        });
        return dumps2(&Json::Object(vec![
            ("artifacts".into(), Json::Int(artifacts.to_string())),
            (
                "backup_root".into(),
                Json::Str(output.display().to_string()),
            ),
            ("created_at".into(), Json::Str(manifest.created_at.clone())),
            (
                "manifest".into(),
                Json::Str(manifest_path.display().to_string()),
            ),
            ("stores".into(), Json::Object(stores.collect())),
        ]));
    }

    let mut report = format!(
        "Hub backup complete: {}\nManifest:  {}\nArtifacts: {artifacts}",
        output.display(),
        manifest_path.display()
    );
    for (key, store) in &manifest.stores {
        let archive = store.archive_verified.method.as_deref().unwrap_or("None");
        let restore = store.restore_verified.method.as_deref().unwrap_or("None");
        report.push_str(&format!("\n  {key}: archive={archive} restore={restore}"));
    }
    report
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
fn require_backup_space(output: &Path) -> Result<(), String> {
    const MIN_FREE_BYTES: u64 = 5 * 1024 * 1024 * 1024;
    let available = backup_output_free_bytes(output).map_err(|error| match error.kind() {
        std::io::ErrorKind::AlreadyExists => "the hub backup output already exists",
        _ => "the backup output path or available space could not be checked",
    })?;
    if available < MIN_FREE_BYTES {
        return Err(format!(
            "Insufficient free space for the hub backup: {available} bytes available, {MIN_FREE_BYTES} required"
        ));
    }
    Ok(())
}

#[cfg(any(test, target_os = "linux", target_vendor = "apple"))]
type ReadState = Result<Option<ActiveState>, Box<dyn std::error::Error + Send + Sync>>;

#[cfg(any(test, target_os = "linux", target_vendor = "apple"))]
async fn capture_with_config<T>(
    read_state: impl Future<Output = ReadState>,
    capture: impl AsyncFnOnce(ColdServiceLimits, Option<ActiveState>) -> Result<T, String>,
) -> Result<T, String> {
    let state = read_state
        .await
        .map_err(|_| "the hub backup configuration could not be read")?;
    let limits = cold_limits(state.as_ref())?;
    capture(limits, state).await
}

/// The limits for a machine that may have no reachable hub yet: the active configuration when
/// it can be read, otherwise the defaults.
#[cfg(any(target_os = "linux", target_vendor = "apple"))]
pub(super) async fn local_cold_limits(home: &Path) -> Result<ColdServiceLimits, String> {
    let url = bootstrap::postgres_database_url_from_bootstrap_file(&home.join("bootstrap.yaml"));
    let pool = url
        .ok()
        .flatten()
        .map(|url| crate::native_pools::build_serve(&url));
    let state = match pool {
        Some(Ok(pool)) => {
            let pool = std::sync::Arc::new(pool);
            gobby_runtime::config::active_state(&pool, &deployment_token(home))
                .await
                .ok()
                .flatten()
        }
        _ => None,
    };
    cold_limits(state.as_ref())
}

#[cfg(any(test, target_os = "linux", target_vendor = "apple"))]
fn cold_limits(state: Option<&ActiveState>) -> Result<ColdServiceLimits, String> {
    let seconds = |key| {
        state
            .and_then(|active| active.document.active_values.get(key))
            .or_else(|| gobby_core::config::exact_key_default(key))
            .and_then(serde_json::Value::as_u64)
            .and_then(|value| u32::try_from(value).ok())
            .filter(|value| *value > 0)
            .ok_or_else(|| format!("Invalid hub backup timing: {key}"))
    };
    Ok(ColdServiceLimits {
        stop_grace_seconds: seconds("hub_backup.volume_stop_grace_seconds")?,
        restart_health_seconds: seconds("hub_backup.volume_restart_health_seconds")?,
    })
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::future::ready;

    use serde_json::json;

    use super::*;

    #[test]
    fn backup_report_has_the_python_json_fields() -> anyhow::Result<()> {
        let manifest = serde_json::from_value(json!({
            "manifest_format": "gobby-hub-backup-manifest",
            "manifest_version": 3,
            "created_at": "2026-12-29T00:00:00Z",
            "gobby_version": "0.9.0",
            "source_identity": {
                "pg_system_identifier": "123",
                "database_name": "fixture",
                "database_oid": 42,
            },
            "backup_starting_head": 0,
            "row_count_probes": {},
            "artifacts": [{"name": "dump", "path": "dump", "sha256": "fixture", "size_bytes": 3}],
            "stores": {
                "postgres": {
                    "archive_verified": {"verified": true, "method": "archive", "timestamp": null},
                    "restore_verified": {"verified": false, "method": null, "timestamp": null},
                    "details": {},
                },
            },
        }))?;
        let output = Path::new("fixture/cold");
        let actual: serde_json::Value =
            serde_json::from_str(&backup_report(&manifest, output, true))?;
        assert_eq!(
            actual,
            json!({
                "artifacts": 1,
                "backup_root": "fixture/cold",
                "created_at": "2026-12-29T00:00:00Z",
                "manifest": output.join("manifest.json").display().to_string(),
                "stores": {"postgres": {"archive_verified": true, "restore_verified": false}},
            })
        );
        Ok(())
    }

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
                Err::<HubBackupManifest, _>("fixture capture failure".into())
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
        let result: Result<(), String> = capture_with_config(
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
