//! `gdaemon managed-services`: starts, stops, installs and reports the compose services.
//!
//! Exit 0 is success, with at most one line for the operator on stdout. Exit 1 is a refusal or
//! a failure, with its reason on stderr. For `refusal`, exit 0 means that every service is
//! healthy.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gobby_core::activation;
use gobby_core::bootstrap::{postgres_database_url_from_bootstrap_file, read_files_home_view_at};
use gobby_core::child::CancelSignal;
use gobby_core::hub_identity::ensure_personal_project;
use gobby_maintenance::services::Services;
use gobby_maintenance::services::environment::{Hub, Profile, SETTINGS};
use gobby_runtime::secrets::SecretStore;
use serde_json::Value;

use super::Caller;
use crate::lifecycle::pid_file::{Role, claim_pid_file};
use crate::logging;
use crate::native_pools;
use crate::startup::hub::{ConnectError, HubConnector as _, PgHubConnector};

#[cfg(all(test, unix))]
mod tests;

#[derive(Debug, clap::Args)]
pub struct Options {
    #[command(subcommand)]
    action: Action,
}

#[derive(Debug, clap::Subcommand)]
enum Action {
    /// Start every service and wait until it is healthy.
    Start {
        #[command(flatten)]
        assets: Assets,
        /// Fail, instead of skipping the hub's migration, when a daemon holds the singleton.
        #[arg(long)]
        require_schema_owner: bool,
    },
    /// Stop every service and keep its container.
    Stop {
        #[command(flatten)]
        assets: Assets,
    },
    /// Say why a start would fail on an unhealthy service.
    Refusal,
    /// Check that the stored settings are enough to start the services.
    EnvironmentCheck {
        #[command(flatten)]
        assets: Assets,
        /// A service to check. Without one, every service is checked.
        #[arg(long = "profile", value_parser = parse_profile)]
        profiles: Vec<Profile>,
    },
}

#[derive(Debug, clap::Args)]
struct Assets {
    /// The directory with the compose template and the pg_search pins.
    #[arg(long)]
    assets: PathBuf,
}

impl Action {
    fn operation(&self) -> &'static str {
        match self {
            Self::Start { .. } => "start",
            Self::Stop { .. } => "stop",
            Self::Refusal | Self::EnvironmentCheck { .. } => "managed-services",
        }
    }
}

fn parse_profile(name: &str) -> Result<Profile, String> {
    Profile::ALL
        .into_iter()
        .find(|profile| profile.name() == name)
        .ok_or_else(|| "expected postgres, qdrant or falkordb".into())
}

pub fn run(options: Options, caller: Caller) -> i32 {
    run_admitted(options, |operation| {
        activation::refusal(operation, caller.agent_token_present())
    })
}

/// Runs the action when `refusal` admits its caller. [`run`] gives the production check.
pub fn run_admitted(options: Options, refusal: impl FnOnce(&str) -> Option<&'static str>) -> i32 {
    let result = match refusal(options.action.operation()) {
        Some(refusal) => Err(refusal.to_owned()),
        None => perform(options.action),
    };
    match result {
        Ok(line) => {
            if let Some(line) = line {
                println!("{line}");
            }
            0
        }
        Err(reason) => {
            logging::raw_stderr(&reason);
            1
        }
    }
}

fn perform(action: Action) -> Result<Option<String>, String> {
    let home = gobby_core::gobby_home().map_err(|error| error.to_string())?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|error| format!("the managed-services runtime could not start: {error}"))?;
    let services = |assets| Services::new(home.clone(), assets, std::env::vars_os().collect());
    let hub = OperatorHub { home: &home };
    runtime.block_on(async {
        let cancel = CancelSignal::new();
        cancel_on_signal(cancel.clone());
        match action {
            Action::Start {
                assets,
                require_schema_owner,
            } => services(assets.assets)
                .start(&hub, require_schema_owner, &cancel)
                .await
                .map(Some),
            Action::Stop { assets } => services(assets.assets).stop(&cancel).await.map(|()| None),
            Action::Refusal => match services(PathBuf::new()).refusal().await {
                Some(refusal) => Err(refusal),
                None => Ok(None),
            },
            Action::EnvironmentCheck { assets, profiles } => {
                let profiles = if profiles.is_empty() {
                    &Profile::ALL
                } else {
                    profiles.as_slice()
                };
                services(assets.assets)
                    .check_environment(&hub, profiles)
                    .await
                    .map(|()| None)
            }
        }
    })
}

/// An interrupt ends the docker command with its children. The command has its own process group,
/// so the terminal's signal does not reach it.
pub(super) fn cancel_on_signal(cancel: CancelSignal) {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};

        for kind in [SignalKind::interrupt(), SignalKind::terminate()] {
            let cancel = cancel.clone();
            if let Ok(mut received) = signal(kind) {
                tokio::spawn(async move {
                    if received.recv().await.is_some() {
                        cancel.cancel();
                    }
                });
            }
        }
    }
    #[cfg(not(unix))]
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            cancel.cancel();
        }
    });
}

/// The hub that the operator's bootstrap file names.
pub(super) struct OperatorHub<'a> {
    pub(super) home: &'a Path,
}

impl OperatorHub<'_> {
    fn database_url(&self) -> Result<String, String> {
        // The error could quote the file, which holds the password.
        postgres_database_url_from_bootstrap_file(&self.home.join("bootstrap.yaml"))
            .map_err(|_| "bootstrap.yaml cannot be read")?
            .ok_or_else(|| "bootstrap.yaml has no database_url".into())
    }

    pub(super) fn pool(&self) -> Result<Arc<gobby_core::postgres_pool::Pool>, String> {
        native_pools::build_serve(&self.database_url()?)
            .map(Arc::new)
            .map_err(|_| "the hub's database_url cannot be used".into())
    }
}

impl Hub for OperatorHub<'_> {
    async fn apply_schema(&self, require_owner: bool) -> Result<(), String> {
        let database_url = self.database_url()?;
        let pid_file = self.home.join("gobby.pid");
        tokio::task::spawn_blocking(move || apply(database_url, &pid_file, require_owner))
            .await
            .map_err(|_| "the schema step stopped unexpectedly".to_owned())?
    }

    async fn settings(&self) -> Result<BTreeMap<String, Value>, String> {
        const UNREADABLE: &str = "the hub's settings cannot be read";
        let pool = self.pool()?;
        let client = pool.get().await.map_err(|_| "the hub is unavailable")?;
        let rows = client
            .query(
                "SELECT key, value FROM config_store WHERE key = ANY($1)",
                &[&SETTINGS.as_slice()],
            )
            .await
            .map_err(|_| UNREADABLE)?;
        rows.iter()
            .map(|row| {
                let key: String = row.try_get("key").map_err(|_| UNREADABLE)?;
                let value: String = row.try_get("value").map_err(|_| UNREADABLE)?;
                let value = serde_json::from_str(&value)
                    .map_err(|_| format!("the stored value of {key} is not JSON"))?;
                Ok((key, value))
            })
            .collect()
    }

    async fn secret(&self, name: &str) -> Result<Option<String>, String> {
        SecretStore::new(self.pool()?, self.home.to_owned())
            .secret(name)
            .await
            // Fixed texts: a database cause stays in the error's source.
            .map_err(|error| error.to_string())
    }
}

/// Holds the daemon's singleton for the whole migration, so that no daemon starts in between.
/// A running daemon owns the schema, and a newer binary must not move it.
fn apply(database_url: String, pid_file: &Path, require_owner: bool) -> Result<(), String> {
    let claim = claim_pid_file(pid_file, Role::Maintenance)
        .map_err(|error| format!("the daemon singleton could not be claimed: {error}"))?;
    let Some(_claim) = claim else {
        return if require_owner {
            Err(format!(
                "Hub schema apply needs the daemon singleton ({}.lock), but this process could \
                 not claim it; pending migrations were not applied",
                pid_file.display()
            ))
        } else {
            Ok(())
        };
    };
    let mut client = PgHubConnector::new(database_url)
        .connect_and_apply()
        .map_err(|error| match error {
            ConnectError::Transient(_) => "the hub is unavailable".to_owned(),
            ConnectError::Admission(class) => format!("the hub refused the login ({class})"),
            ConnectError::Refused(refusal) => refusal.public_reason().to_owned(),
            ConnectError::Exit(_) => "the hub's migrations failed".to_owned(),
        })?;
    let view = read_files_home_view_at(&pid_file.with_file_name("bootstrap.yaml"))
        .map_err(|_| "bootstrap.yaml cannot be read")?;
    // The daemon's start repeats this step and logs its notices.
    ensure_personal_project(&mut client, &view, &mut Vec::new())
        .map_err(|error| format!("the personal project could not be ensured: {error}"))
}
