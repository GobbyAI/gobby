//! Changes a datastore password so that a crash at any point leaves one that works.
//!
//! The new password is in the bootstrap file, next to the old one, before the server learns it.
//! It becomes the only one there after the server has confirmed the change.

use std::cell::Cell;
use std::path::Path;
use std::time::Duration;

use gobby_core::child::{CancelSignal, ProviderEnvironment};
use gobby_core::durable_file::FileLock;
use gobby_core::local_api_key::{
    AdoptionError, is_local, publish_bootstrap_expecting, read_regular_bootstrap,
};
use postgres_protocol::escape::escape_identifier;
use postgres_protocol::password::scram_sha_256;
use serde_yaml::{Mapping, Value};
use tokio_postgres::{Config, NoTls};
use uuid::Uuid;

use crate::bootstrap_file;
use crate::services::lock;

mod target;
#[cfg(all(test, unix))]
mod tests;

use target::Target;

const POLL: Duration = Duration::from_millis(50);
const URL: &str = "database_url";
const PENDING: &str = "credential_rotation";

/// Why a rotation did not finish. No text holds a password, a verifier or a database URL.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum RotationError {
    /// The command does not fit this machine: exit 2.
    #[error("{0}")]
    Usage(String),
    #[error("{0}")]
    Failed(String),
}

fn failed<T>(message: impl Into<String>) -> Result<T, RotationError> {
    Err(RotationError::Failed(message.into()))
}

/// The rotation of the hub role's password.
pub struct PostgresRotation<'a> {
    pub home: &'a Path,
    /// Searched for libpq settings that would send the change somewhere else.
    pub environment: &'a ProviderEnvironment,
    /// How long another holder of the managed-services lock is waited for.
    pub lock_limit: Duration,
    /// How long connecting, `ALTER ROLE` and `COMMIT` may take together.
    pub alter_limit: Duration,
}

impl PostgresRotation<'_> {
    pub async fn run(&self, cancel: &CancelSignal) -> Result<(), RotationError> {
        local_bootstrap(self.home)?;
        let path = gobby_core::bootstrap::runtime_bootstrap_path(self.home);
        let _services = lock::acquire(
            self.home,
            "rotate PostgreSQL credentials",
            self.lock_limit,
            cancel,
        )
        .await
        .map_err(RotationError::Failed)?;
        let file = bootstrap_file::lock(&path, self.lock_limit, cancel)
            .await
            .map_err(RotationError::Failed)?;
        self.rotate(&path, &file, cancel).await
    }

    async fn rotate(
        &self,
        path: &Path,
        lock: &FileLock,
        cancel: &CancelSignal,
    ) -> Result<(), RotationError> {
        // Another command may have changed the file before the locks were free.
        let current = read(path)?;
        if !is_local(&current) {
            return failed("phase=validate credential rotation requires local mode");
        }
        let Some(url) = current
            .get(URL)
            .and_then(Value::as_str)
            .filter(|url| !url.is_empty())
        else {
            return failed(format!(
                "{} has no database_url; run `gobby install`",
                path.display()
            ));
        };
        let target = Target::parse(url, self.environment).map_err(RotationError::Failed)?;

        let mut prepared = current.clone();
        let resumed = pending_password(&current, &target.role)?;
        let password = resumed.clone().unwrap_or_else(|| {
            let password = new_password();
            prepared.insert(PENDING.into(), pending(&target, &password));
            password
        });
        let (new_url, new_config) = target
            .with_password(&password)
            .map_err(RotationError::Failed)?;
        // A resumed rotation publishes too: that the pair can be read does not prove that it
        // survives a crash.
        publish_bootstrap_expecting(lock, path, &prepared, &current).or_else(|error| {
            failed(format!(
                "phase=prepare could not publish the pending credential pair: {error}. Re-run \
                 `gobby datastores rotate-password postgres` to resume if pending is present; \
                 otherwise repair bootstrap storage before retrying."
            ))
        })?;
        let prepared = read(path)?;

        // The server may already have the pending password, but only on a resumed rotation.
        let second = resumed.is_some().then_some(&new_config);
        self.alter(&target, second, &password, cancel).await?;
        finalize(
            &prepared,
            &new_url,
            || read_regular_bootstrap(path),
            |data, expected| publish_bootstrap_expecting(lock, path, data, expected),
        )
    }

    /// Changes the password on the server, and returns `Ok` only once the server confirms it.
    async fn alter(
        &self,
        target: &Target,
        second: Option<&Config>,
        password: &str,
        cancel: &CancelSignal,
    ) -> Result<(), RotationError> {
        let role = escape_identifier(&target.role);
        // The server gets a verifier, so its logs never hold the password. The verifier's
        // alphabet has no quote.
        let verifier = scram_sha_256(password.as_bytes());
        let statement = format!("ALTER ROLE {role} PASSWORD '{verifier}'");

        let committing = Cell::new(false);
        let work = async {
            let connected = Cell::new(false);
            let first = change(&target.config, &statement, &connected, &committing).await;
            match (first, second) {
                (Err(_), Some(second)) if !connected.get() => {
                    change(second, &statement, &connected, &committing).await
                }
                (first, _) => first,
            }
        };
        let interrupted = async {
            while !cancel.is_cancelled() {
                tokio::time::sleep(POLL).await;
            }
        };
        let class = tokio::select! {
            biased;
            changed = work => match changed {
                Ok(()) => return Ok(()),
                Err(error) => error.code().map_or_else(
                    || "ConnectionError".to_owned(),
                    |state| format!("SQLSTATE {}", state.code()),
                ),
            },
            () = interrupted => "Interrupted".to_owned(),
            () = tokio::time::sleep(self.alter_limit) => "TimedOut".to_owned(),
        };
        if committing.get() {
            return failed(format!(
                "phase=alter COMMIT outcome unobserved; the pending pair is preserved. Re-run \
                 `gobby datastores rotate-password postgres` to resume. ({class})"
            ));
        }
        failed(format!(
            "phase=alter PostgreSQL password rotation failed: {class}. Re-run \
             `gobby datastores rotate-password postgres` to resume."
        ))
    }
}

/// Runs the statement in a transaction. Dropping the future closes the connection at once.
async fn change(
    config: &Config,
    statement: &str,
    connected: &Cell<bool>,
    committing: &Cell<bool>,
) -> Result<(), tokio_postgres::Error> {
    let (client, connection) = config.connect(NoTls).await?;
    connected.set(true);
    let work = async {
        client.batch_execute("BEGIN").await?;
        client.batch_execute(statement).await?;
        committing.set(true);
        client.batch_execute("COMMIT").await
    };
    // Only drives the connection: when it ends, the work gets the error.
    let serve = async {
        let _ = connection.await;
        std::future::pending::<std::convert::Infallible>().await
    };
    tokio::select! {
        result = work => result,
        never = serve => match never {},
    }
}

/// Makes the new URL the only credential in the file. When that fails, the pending pair is put
/// back, because a rename may have taken effect before its failure was reported.
fn finalize(
    prepared: &Mapping,
    new_url: &str,
    read: impl Fn() -> Result<Mapping, AdoptionError>,
    publish: impl Fn(&Mapping, &Mapping) -> Result<(), AdoptionError>,
) -> Result<(), RotationError> {
    let mut completed = prepared.clone();
    completed.insert(URL.into(), new_url.into());
    completed.shift_remove(PENDING);
    let Err(error) = publish(&completed, prepared) else {
        return Ok(());
    };
    let credentials = |data: &Mapping| (data.get(URL).cloned(), data.get(PENDING).cloned());
    let restore = || {
        let visible = read()?;
        let seen = credentials(&visible);
        if seen != credentials(prepared) && seen != credentials(&completed) {
            return Err(AdoptionError::Refused(
                "credential state changed during publication".to_owned(),
            ));
        }
        // Only the credentials go back, so that another writer's change of the file stays.
        let mut restored = visible.clone();
        for key in [URL, PENDING] {
            if let Some(value) = prepared.get(key) {
                restored.insert(key.into(), value.clone());
            }
        }
        publish(&restored, &visible)
    };
    match restore() {
        Ok(()) => failed(format!(
            "phase=finalize pending-restored; COMMIT was observed and the pending pair was \
             durably restored. Re-run `gobby datastores rotate-password postgres` to resume. \
             ({error})"
        )),
        Err(restoration) => failed(format!(
            "phase=finalize indeterminate-publication; durable pending restoration could not be \
             proved. Re-run `gobby datastores rotate-password postgres` to resume if pending is \
             present; otherwise reconcile the canonical bootstrap before retrying. \
             (publication={error}, restoration={restoration})"
        )),
    }
}

fn read(path: &Path) -> Result<Mapping, RotationError> {
    read_regular_bootstrap(path).or_else(|error| failed(format!("phase=validate {error}")))
}

/// Refuses a home without a bootstrap file, and one whose hub is on another machine.
fn local_bootstrap(home: &Path) -> Result<(), RotationError> {
    let path = gobby_core::bootstrap::runtime_bootstrap_path(home);
    let data = read(&path)?;
    if data.is_empty() {
        return failed(format!(
            "{} is missing; run `gobby install`",
            path.display()
        ));
    }
    if !is_local(&data) {
        return Err(RotationError::Usage(
            "rotate-password needs datastore_mode: local; remote clients hold no datastore \
             credentials."
                .to_owned(),
        ));
    }
    Ok(())
}

/// The password of a rotation that did not finish.
fn pending_password(data: &Mapping, role: &str) -> Result<Option<String>, RotationError> {
    let Some(pair) = data.get(PENDING).filter(|pair| !pair.is_null()) else {
        return Ok(None);
    };
    let field = |key: &str| {
        pair.get(key)
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
    };
    let (Some(owner), Some(password)) = (field("role"), field("pending_password")) else {
        return failed(
            "phase=validate bootstrap credential_rotation is incomplete; resolve the pending pair \
             before rotating",
        );
    };
    if owner != role {
        return failed(
            "phase=validate bootstrap credential_rotation.role no longer matches database_url; \
             resolve the pending pair before rotating",
        );
    }
    Ok(Some(password.to_owned()))
}

fn pending(target: &Target, password: &str) -> Value {
    let pair = [
        ("role", target.role.as_str()),
        ("pending_password", password),
        ("previous_password", target.password.as_str()),
    ];
    Value::Mapping(
        pair.into_iter()
            .map(|(key, text)| (Value::from(key), Value::from(text)))
            .collect(),
    )
}

/// 244 random bits from the system's source, in letters and digits that need no quoting in a URL
/// or on a command line.
fn new_password() -> String {
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

/// Where the FalkorDB password is kept: the hub's secret store and settings.
pub trait FalkorDbStore: Sync {
    /// Stores the secret, and the endpoint that belongs to it, in one change.
    fn store_password(&self, password: &str) -> impl Future<Output = Result<(), String>> + Send;
}

/// Stores a new FalkorDB password. The container keeps its own until it is started again.
pub async fn rotate_falkordb(home: &Path, store: &impl FalkorDbStore) -> Result<(), RotationError> {
    local_bootstrap(home)?;
    store
        .store_password(&new_password())
        .await
        .or_else(|error| failed(format!("FalkorDB password rotation failed: {error}")))
}
