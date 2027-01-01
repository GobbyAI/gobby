//! `gdaemon datastores`: exposes the datastores, or rotates one datastore password.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use gobby_core::activation;
use gobby_core::child::{CancelSignal, ProviderEnvironment};
use gobby_core::json::{COMPACT, Json, dumps};
use gobby_maintenance::expose::{SharedEndpoints, endpoints, expose, validate_bind};
use gobby_maintenance::rotation::{
    FalkorDbStore, PostgresRotation, RotationError, rotate_falkordb,
};
use gobby_maintenance::services::environment::Hub;
use gobby_maintenance::services::{FALKOR_INSTALL_PORT, Limits, Services};
use gobby_runtime::config_write::{ConfigWrite, ConfigWriteError, commit_in, locked_snapshot};
use gobby_runtime::secrets::SecretStore;
use gobby_runtime::validation::candidate::{ConfigPatch, SecretUpdate, StoredConfig};
use serde_json::Value;

use super::Caller;
use super::managed_services::{OperatorHub, cancel_on_signal};
use crate::logging;

#[cfg(all(test, unix))]
mod tests;

/// How long connecting, `ALTER ROLE` and `COMMIT` may take together.
const ALTER_LIMIT: Duration = Duration::from_secs(10);

#[derive(Debug, clap::Args)]
pub struct Options {
    #[command(subcommand)]
    action: Action,
}

#[derive(Debug, clap::Subcommand)]
enum Action {
    /// Bind the services to a Tailscale address, and publish the name that clients dial.
    Expose {
        /// The directory with the compose template and the pg_search pins.
        #[arg(long)]
        assets: PathBuf,
        #[arg(long, allow_hyphen_values = true)]
        bind: String,
        #[arg(long, allow_hyphen_values = true)]
        host: String,
    },
    /// Store a new password for one service.
    RotatePassword { service: Service },
}

impl Action {
    fn operation(&self) -> &'static str {
        match self {
            Self::Expose { .. } => "datastores expose",
            Self::RotatePassword { .. } => "datastores rotate-password",
        }
    }
}

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
enum Service {
    Postgres,
    Falkordb,
}

/// The first exposure or rotation of the real services needs the operator's word, so no
/// production caller gets in yet. The activation commit removes this.
const HELD: &str = "gdaemon datastores is not active yet. Use Python's `gobby datastores`.";

/// Goes when Qdrant has an API key, or when the operator accepts its open ports.
const QDRANT_IS_OPEN: &str = "datastores expose accepts only a loopback --bind for now: Qdrant \
                              has no password, so every device that reaches the address could \
                              read and change it.";

pub fn run(options: Options, caller: Caller) -> i32 {
    run_admitted(options, |operation| {
        activation::refusal(operation, caller.agent_token_present()).or(Some(HELD))
    })
}

/// Runs the action when `refusal` does not refuse its operation. A refusal or a failure goes to
/// stderr with exit 1, and a command that does not fit this machine with exit 2.
pub fn run_admitted(options: Options, refusal: impl FnOnce(&str) -> Option<&'static str>) -> i32 {
    let result = match refusal(options.action.operation()) {
        Some(refusal) => Err(RotationError::Failed(refusal.to_owned())),
        None => start(options.action),
    };
    match result {
        Ok(line) => {
            println!("{line}");
            0
        }
        Err(error) => {
            logging::raw_stderr(&format!("Error: {error}"));
            match error {
                RotationError::Usage(_) => 2,
                RotationError::Failed(_) => 1,
            }
        }
    }
}

fn start(action: Action) -> Result<String, RotationError> {
    let failed = |error: String| RotationError::Failed(error);
    let home = gobby_core::gobby_home().map_err(|error| failed(error.to_string()))?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|error| failed(format!("the datastores runtime could not start: {error}")))?;
    runtime.block_on(async {
        let cancel = CancelSignal::new();
        cancel_on_signal(cancel.clone());
        perform(action, &home, &std::env::vars_os().collect(), &cancel).await
    })
}

/// Does the action on the hub that `home` names, and returns the line that reports its success.
async fn perform(
    action: Action,
    home: &Path,
    environment: &ProviderEnvironment,
    cancel: &CancelSignal,
) -> Result<String, RotationError> {
    let hub = DatastoreHub { home };
    let service = match action {
        Action::Expose { assets, bind, host } => {
            let address = validate_bind(&bind, environment, cancel)
                .await
                .map_err(RotationError::Failed)?;
            if !address.is_loopback() {
                return Err(RotationError::Failed(QDRANT_IS_OPEN.to_owned()));
            }
            let services = Services::new(home.to_owned(), assets, environment.clone());
            let exposed = expose(&services, &hub, &bind, &host, cancel)
                .await
                .map_err(RotationError::Failed)?;
            return Ok(format!(
                "Datastores exposed on {}; clients use {}",
                exposed.bind, exposed.host
            ));
        }
        Action::RotatePassword {
            service: Service::Postgres,
        } => {
            let rotation = PostgresRotation {
                home,
                environment,
                lock_limit: Limits::default().lock,
                alter_limit: ALTER_LIMIT,
            };
            rotation.run(cancel).await?;
            "postgres"
        }
        Action::RotatePassword {
            service: Service::Falkordb,
        } => {
            rotate_falkordb(home, &hub).await?;
            "falkordb"
        }
    };
    Ok(format!(
        "Run `gobby restart` to apply the new {service} password."
    ))
}

/// The settings and secrets of the hub that `home` names.
pub struct DatastoreHub<'a> {
    pub home: &'a Path,
}

impl DatastoreHub<'_> {
    fn operator(&self) -> OperatorHub<'_> {
        OperatorHub { home: self.home }
    }

    /// Stores the endpoints for `host` in one change.
    pub async fn publish_endpoints(&self, host: &str) -> Result<(), String> {
        self.change(|stored| {
            let port = match setting(stored, "databases.qdrant.port") {
                Some(port) => dumps(port, COMPACT)
                    .ok()
                    .and_then(|text| serde_json::from_str(&text).ok())
                    .ok_or("stored datastore port is invalid")?,
                None => Value::Null,
            };
            Ok(ConfigPatch {
                values: endpoints(host, Some(&port))?
                    .into_iter()
                    .map(|(key, value)| (key.to_owned(), Json::Str(value)))
                    .collect(),
                unset: BTreeSet::new(),
                secrets: Vec::new(),
            })
        })
        .await
    }

    /// Reads the settings and writes the patch made from them in one transaction, so that no
    /// other writer comes between.
    async fn change(
        &self,
        patch: impl Fn(&StoredConfig) -> Result<ConfigPatch, String> + Send + Sync,
    ) -> Result<(), String> {
        let pool = self.operator().pool()?;
        let store = SecretStore::new(Arc::clone(&pool), self.home.to_owned());
        pool.transaction(None, async |tx| {
            let snapshot = locked_snapshot(tx, &store).await?;
            let patch = patch(&snapshot.stored).map_err(ConfigWriteError::Internal)?;
            let write = ConfigWrite {
                patch: &patch,
                expected_revision: snapshot.revision,
                source: "user",
                allow_internal: false,
                namespace: None,
            };
            commit_in(tx, &store, &write).await
        })
        .await
        .map(|_| ())
        // The driver's and the validator's own texts can quote an address or a value.
        .map_err(|error: ConfigWriteError| match error {
            ConfigWriteError::Database(_) => "the hub is unavailable".to_owned(),
            ConfigWriteError::Secret(_) => "the hub's secret store is unavailable".to_owned(),
            ConfigWriteError::Invalid { .. } => "the hub refused the new settings".to_owned(),
            other => other.to_string(),
        })
    }
}

/// The stored value of `key`.
fn setting<'a>(stored: &'a StoredConfig, key: &str) -> Option<&'a Json> {
    stored
        .overrides
        .iter()
        .find_map(|(name, value)| (name == key).then_some(value))
}

impl Hub for DatastoreHub<'_> {
    async fn apply_schema(&self, require_owner: bool) -> Result<(), String> {
        self.operator().apply_schema(require_owner).await
    }

    async fn settings(&self) -> Result<BTreeMap<String, Value>, String> {
        self.operator().settings().await
    }

    async fn secret(&self, name: &str) -> Result<Option<String>, String> {
        self.operator().secret(name).await
    }
}

impl SharedEndpoints for DatastoreHub<'_> {
    async fn publish(&self, host: &str) -> Result<(), String> {
        self.publish_endpoints(host).await
    }
}

impl FalkorDbStore for DatastoreHub<'_> {
    async fn store_password(&self, password: &str) -> Result<(), String> {
        self.change(|stored| Ok(falkordb_password_patch(falkordb_host(stored), password)))
            .await
    }
}

pub(super) fn falkordb_host(stored: &StoredConfig) -> &str {
    match setting(stored, "databases.published_host") {
        Some(Json::Str(host)) if !host.trim().is_empty() => host.trim(),
        _ => "127.0.0.1",
    }
}

pub(super) fn falkordb_password_patch(host: &str, password: &str) -> ConfigPatch {
    ConfigPatch {
        values: vec![
            (
                "databases.falkordb.host".to_owned(),
                Json::Str(host.to_owned()),
            ),
            (
                "databases.falkordb.port".to_owned(),
                Json::Int(FALKOR_INSTALL_PORT.to_string()),
            ),
        ],
        unset: BTreeSet::new(),
        secrets: vec![(
            "databases.falkordb.password".to_owned(),
            SecretUpdate {
                plaintext: password.to_owned(),
                name: None,
                category: "general".to_owned(),
                description: None,
            },
        )],
    }
}
