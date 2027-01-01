//! `gdaemon managed-services`: starts, stops, installs and reports the compose services.
//!
//! Exit 0 is success, with an optional message for the operator on stdout. Exit 1 is a refusal or
//! a failure, with its reason on stderr. For `refusal`, exit 0 means that every service is
//! healthy.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gobby_core::activation;
use gobby_core::bootstrap::{postgres_database_url_from_bootstrap_file, read_files_home_view_at};
use gobby_core::child::CancelSignal;
use gobby_core::hub_identity::ensure_personal_project;
use gobby_maintenance::services::environment::{Hub, Profile, SETTINGS};
use gobby_maintenance::services::{
    FALKOR_INSTALL_PORT, FalkorInstallConfig, FalkorInstallOutcome, InstallTarget, Services,
    validate_falkordb_install_password,
};
use gobby_runtime::secrets::SecretStore;
use gobby_runtime::{
    config_write,
    json::Json,
    validation::candidate::{ConfigPatch, StoredConfig},
};
use serde_json::Value;
use uuid::Uuid;

use super::Caller;
use super::datastores::{falkordb_host, falkordb_password_patch};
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
        /// Verify the enabled daemon sandbox after managed services start.
        #[arg(long)]
        verify_start_srt: bool,
    },
    /// Stop every service and keep its container.
    Stop {
        #[command(flatten)]
        assets: Assets,
    },
    /// Say why a start would fail on an unhealthy service.
    Refusal {
        /// Check the local bootstrap prerequisites before writing install assets.
        #[arg(long)]
        install: bool,
    },
    /// Install one local managed datastore.
    Install {
        #[arg(value_enum)]
        datastore: Datastore,
        #[arg(long, value_parser = clap::value_parser!(u16).range(1..=65534))]
        port: Option<u16>,
        /// Prepare the hub schema after PostgreSQL is ready for a full stack install.
        #[arg(long)]
        prepare_config_schema: bool,
        #[command(flatten)]
        assets: Assets,
    },
    /// Save and apply the restart policy for the managed local stack.
    RestartPolicy {
        #[arg(value_enum)]
        policy: RestartPolicy,
        #[command(flatten)]
        assets: Assets,
    },
    /// Check that the stored settings are enough to start the services.
    EnvironmentCheck {
        #[command(flatten)]
        assets: Assets,
        /// A service to check. Without one, every service is checked.
        #[arg(long = "profile", value_parser = parse_profile)]
        profiles: Vec<Profile>,
    },
}

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
enum Datastore {
    Postgres,
    Qdrant,
    #[value(name = "falkordb")]
    FalkorDb,
}

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
enum RestartPolicy {
    No,
    UnlessStopped,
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
            Self::Refusal { .. }
            | Self::Install { .. }
            | Self::RestartPolicy { .. }
            | Self::EnvironmentCheck { .. } => "managed-services",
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
                verify_start_srt,
            } => {
                let message = services(assets.assets)
                    .start(&hub, require_schema_owner, &cancel)
                    .await?;
                if verify_start_srt {
                    let url = hub.database_url()?;
                    let srt_home = home.clone();
                    tokio::task::spawn_blocking(move || {
                        crate::lifecycle::start_proof::verify_enabled_start_srt(&srt_home, &url)
                    })
                    .await
                    .map_err(|_| "Managed SRT sandbox preflight failed")??;
                }
                Ok(Some(message))
            }
            Action::Stop { assets } => services(assets.assets).stop(&cancel).await.map(|()| None),
            Action::Refusal { install: true } => services(PathBuf::new())
                .install_preflight()
                .await
                .map(|()| None),
            Action::Refusal { install: false } => match services(PathBuf::new()).refusal().await {
                Some(refusal) => Err(refusal),
                None => Ok(None),
            },
            Action::Install {
                datastore,
                port,
                prepare_config_schema,
                assets,
            } => {
                if prepare_config_schema && !matches!(datastore, Datastore::Postgres) {
                    return Err("Only the PostgreSQL install prepares the hub schema".into());
                }
                let installer = services(assets.assets);
                match datastore {
                    Datastore::Postgres => {
                        if port.is_some() {
                            return Err("PostgreSQL uses the port in bootstrap.yaml".into());
                        }
                        let _lock = installer.install(InstallTarget::Postgres, &cancel).await?;
                        if prepare_config_schema {
                            hub.apply_schema(false).await?;
                        }
                        Ok(Some("PostgreSQL installed via Docker Compose.".into()))
                    }
                    Datastore::Qdrant => {
                        let port = port.unwrap_or(6333);
                        let _lock = installer
                            .install(InstallTarget::Qdrant { port }, &cancel)
                            .await?;
                        qdrant_install_message(hub.publish_qdrant(port))
                            .await
                            .map(Some)
                    }
                    Datastore::FalkorDb => {
                        if port.is_some() {
                            return Err("FalkorDB uses its managed default port".into());
                        }
                        let outcome = installer
                            .install_falkordb(async || hub.prepare_falkordb().await, &cancel)
                            .await?;
                        Ok(Some(falkordb_install_message(outcome)))
                    }
                }
            }
            Action::RestartPolicy { policy, assets } => {
                services(assets.assets)
                    .set_restart_policy(matches!(policy, RestartPolicy::UnlessStopped), &cancel)
                    .await?;
                Ok(Some("Managed container restart policy applied.".into()))
            }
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
        postgres_database_url_from_bootstrap_file(&gobby_core::bootstrap::runtime_bootstrap_path(
            self.home,
        ))
        .map_err(|_| "bootstrap.yaml cannot be read")?
        .ok_or_else(|| "bootstrap.yaml has no database_url".into())
    }

    pub(super) fn pool(&self) -> Result<Arc<gobby_core::postgres_pool::Pool>, String> {
        native_pools::build_serve(&self.database_url()?)
            .map(Arc::new)
            .map_err(|_| "the hub's database_url cannot be used".into())
    }

    async fn prepare_falkordb(&self) -> Result<FalkorInstallConfig, String> {
        self.apply_schema(false).await?;
        let pool = self.pool()?;
        let store = SecretStore::new(Arc::clone(&pool), self.home.to_owned());
        let prepared: Result<_, config_write::ConfigWriteError> = pool
            .transaction(None, async |tx| {
                let snapshot = config_write::locked_snapshot(tx, &store).await?;
                let config = match falkordb_install_config(&snapshot.stored) {
                    Ok(config) => config,
                    Err(reason) => return Ok(Err(reason)),
                };
                let patch = falkordb_password_patch(&config.host, &config.password);
                config_write::commit_in(
                    tx,
                    &store,
                    &config_write::ConfigWrite {
                        patch: &patch,
                        expected_revision: snapshot.revision,
                        source: "cli",
                        allow_internal: false,
                        namespace: None,
                    },
                )
                .await?;
                Ok(Ok(config))
            })
            .await;
        prepared
            .map_err(|_| "Could not write FalkorDB configuration to the hub")?
            .map_err(str::to_owned)
    }

    async fn publish_qdrant(&self, port: u16) -> Result<String, String> {
        let pool = self.pool()?;
        let store = SecretStore::new(Arc::clone(&pool), self.home.to_owned());
        let written: Result<String, config_write::ConfigWriteError> = pool
            .transaction(None, async |tx| {
                let snapshot = config_write::locked_snapshot(tx, &store).await?;
                let row = tx
                    .query_opt(
                        "SELECT value FROM config_store WHERE key = 'databases.published_host'",
                        &[],
                    )
                    .await?;
                let host = row
                    .and_then(|row| row.try_get::<_, String>(0).ok())
                    .and_then(|value| serde_json::from_str::<String>(&value).ok());
                let qdrant_url = published_qdrant_url(host.as_deref(), port)?;
                let patch = ConfigPatch {
                    values: vec![
                        (
                            "databases.qdrant.port".into(),
                            Json::from(&Value::from(port)),
                        ),
                        (
                            "databases.qdrant.url".into(),
                            Json::from(&Value::String(qdrant_url.clone())),
                        ),
                    ],
                    unset: Default::default(),
                    secrets: Vec::new(),
                };
                config_write::commit_in(
                    tx,
                    &store,
                    &config_write::ConfigWrite {
                        patch: &patch,
                        expected_revision: snapshot.revision,
                        source: "cli",
                        allow_internal: false,
                        namespace: None,
                    },
                )
                .await?;
                Ok(qdrant_url)
            })
            .await;
        written.map_err(|_| "Could not write Qdrant configuration to the hub".into())
    }
}

fn falkordb_install_config(stored: &StoredConfig) -> Result<FalkorInstallConfig, &'static str> {
    const PASSWORD: &str = "databases.falkordb.password";
    let configured = stored.overrides.iter().any(|(key, _)| {
        matches!(
            key.as_str(),
            "databases.falkordb.host" | "databases.falkordb.port" | PASSWORD
        )
    });
    let password = if configured {
        let binding = stored
            .bindings
            .get(PASSWORD)
            .ok_or("Stored FalkorDB configuration requires a SecretStore password reference")?;
        let password = binding
            .plaintext
            .as_deref()
            .ok_or("The stored FalkorDB secret is missing")?;
        validate_falkordb_install_password(password)?;
        password.to_owned()
    } else {
        format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
    };
    Ok(FalkorInstallConfig {
        host: falkordb_host(stored).to_owned(),
        password,
        generated: !configured,
    })
}

fn falkordb_install_message(outcome: FalkorInstallOutcome) -> String {
    let mut message = String::from("FalkorDB installed (docker mode)");
    if let Some(password) = outcome.generated_password {
        message.push_str(&format!("\n  Generated FalkorDB password: {password}"));
    } else {
        message.push_str("\n  Reusing existing FalkorDB password from config_store");
    }
    message.push_str(&format!(
        "\n  Redis: redis://127.0.0.1:{FALKOR_INSTALL_PORT}\n  Browser: http://localhost:13000\n  Compose: {}",
        outcome.manifest.display()
    ));
    let other_services: Vec<_> = outcome
        .reconciliation
        .changed_services
        .iter()
        .filter(|name| name.as_str() != Profile::FalkorDb.name())
        .map(String::as_str)
        .collect();
    if outcome.reconciliation.had_deployed_manifest && !other_services.is_empty() {
        message.push_str(&format!(
            "\nManaged Compose definitions changed for {}; restart required to apply them.",
            other_services.join(", ")
        ));
    }
    message.push_str("\n\nRestart the daemon to apply: gobby restart");
    message
}

async fn qdrant_install_message(
    publication: impl std::future::Future<Output = Result<String, String>>,
) -> Result<String, String> {
    let url = publication.await.map_err(|_| {
        "Qdrant started, but its hub configuration could not be confirmed. Re-run this install with the same port to finish setup."
    })?;
    Ok(format!(
        "Qdrant installed successfully\n  URL: {url}\n\nRestart the daemon to apply: gobby restart"
    ))
}

fn published_qdrant_url(
    host: Option<&str>,
    port: u16,
) -> Result<String, config_write::ConfigWriteError> {
    let invalid = || config_write::ConfigWriteError::Invalid {
        message: "the published Qdrant endpoint is invalid".into(),
        key: Some("databases.published_host".into()),
    };
    let host = host
        .map(str::trim)
        .filter(|host| !host.is_empty())
        .unwrap_or("localhost");
    let mut url = reqwest::Url::parse("http://localhost").map_err(|_| invalid())?;
    url.set_host(Some(host)).map_err(|_| invalid())?;
    url.set_port(Some(port)).map_err(|()| invalid())?;
    Ok(url.as_str().trim_end_matches('/').to_owned())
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
pub(super) fn apply(
    database_url: String,
    pid_file: &Path,
    require_owner: bool,
) -> Result<(), String> {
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
    let home = pid_file.parent().ok_or("the Gobby home is unavailable")?;
    let view = read_files_home_view_at(&gobby_core::bootstrap::runtime_bootstrap_path(home))
        .map_err(|_| "bootstrap.yaml cannot be read")?;
    // The daemon's start repeats this step and logs its notices.
    ensure_personal_project(&mut client, &view, &mut Vec::new())
        .map_err(|error| format!("the personal project could not be ensured: {error}"))
}
