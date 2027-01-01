//! The compose services that hold the hub's datastores: environment, lock, start and stop.
//!
//! Every function takes the caller's environment as a snapshot, and docker is reached only
//! through [`docker_guard::Docker`]. Errors are fixed texts or compose's own output with the
//! passwords masked.

use std::path::PathBuf;
use std::time::Duration;

use gobby_core::bootstrap::DatastoreMode;
use gobby_core::child::{CancelSignal, ProviderEnvironment};

pub mod compose;
pub mod docker_guard;
pub mod environment;
mod falkordb;
mod install;
pub mod lock;

pub use falkordb::{
    FALKOR_INSTALL_PORT, FalkorInstallConfig, FalkorInstallOutcome,
    validate_falkordb_install_password,
};
pub use install::InstallTarget;

use docker_guard::{Docker, DockerError, Invocation};
use environment::{Bootstrap, ComposeRuntime, Hub, Profile};
use lock::ServicesLock;

/// How long each step may take. The defaults are Python's.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub lock: Duration,
    pub up: Duration,
    pub stop: Duration,
    pub query: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            lock: Duration::from_secs(30),
            up: Duration::from_secs(120),
            stop: Duration::from_secs(60),
            query: Duration::from_secs(10),
        }
    }
}

/// The managed services of one Gobby home.
pub struct Services {
    pub home: PathBuf,
    /// Holds `docker-compose.services.yml` and `postgres-pgsearch/version.json`.
    pub assets: PathBuf,
    /// What docker inherits, and where it is looked up.
    pub environment: ProviderEnvironment,
    pub limits: Limits,
}

impl Services {
    pub fn new(home: PathBuf, assets: PathBuf, environment: ProviderEnvironment) -> Self {
        Self {
            home,
            assets,
            environment,
            limits: Limits::default(),
        }
    }

    /// Starts every service and waits until its container is healthy. The answer is the line to
    /// show. PostgreSQL starts first, because the other services' settings are in the hub.
    pub async fn start(
        &self,
        hub: &impl Hub,
        require_schema_owner: bool,
        cancel: &CancelSignal,
    ) -> Result<String, String> {
        let lock = lock::acquire(&self.home, "services start", self.limits.lock, cancel).await?;
        self.start_locked(&lock, hub, require_schema_owner, cancel)
            .await
    }

    /// [`Self::start`] for a caller that holds the managed-services lock.
    pub(crate) async fn start_locked(
        &self,
        _lock: &ServicesLock,
        hub: &impl Hub,
        require_schema_owner: bool,
        cancel: &CancelSignal,
    ) -> Result<String, String> {
        let bootstrap = Bootstrap::read(&gobby_core::bootstrap::runtime_bootstrap_path(&self.home))
            .map_err(|error| format!("Invalid bootstrap.yaml: {error}"))?;
        if bootstrap.datastore_mode == DatastoreMode::Remote {
            return Ok(format!(
                "Remote datastore mode: using shared services at {}",
                bootstrap.database_host()
            ));
        }
        let docker = Docker::find(&self.environment)
            .ok_or("Docker executable is unavailable; install Docker and retry")?;
        let manifest = self.manifest();
        if !manifest.exists() {
            return Err(format!(
                "Compose file is missing: {}; run `gobby install`",
                manifest.display()
            ));
        }
        compose::reconcile(&self.assets.join(compose::TEMPLATE), &manifest)
            .map_err(|error| format!("Could not refresh managed Compose file: {error}"))?;
        compose::validate_profiles(&manifest)?;

        let unresolved = |error| format!("Could not resolve Docker service config: {error}");
        let postgres = environment::resolve(&self.home, &self.assets, hub, &[Profile::Postgres])
            .await
            .map_err(unresolved)?;
        self.up(&docker, &postgres, cancel).await?;
        // The settings are read with the current contract, and an upgrade meets an older hub.
        hub.apply_schema(require_schema_owner)
            .await
            .map_err(|error| format!("Could not apply the hub schema contract: {error}"))?;
        let every = environment::resolve(&self.home, &self.assets, hub, &Profile::ALL)
            .await
            .map_err(unresolved)?;
        self.up(&docker, &every, cancel).await?;
        Ok("Docker services started".into())
    }

    /// Stops the containers and keeps them, so that the next start brings the same ones back.
    /// It never asks the hub, because PostgreSQL may already be unhealthy.
    pub async fn stop(&self, cancel: &CancelSignal) -> Result<(), String> {
        let lock = lock::acquire(&self.home, "services stop", self.limits.lock, cancel).await?;
        self.stop_locked(&lock, cancel).await
    }

    /// Whether compose reports a running service. Without a compose file there is none; every
    /// other missing answer is an error.
    pub(crate) async fn running(&self, cancel: &CancelSignal) -> Result<bool, String> {
        let manifest = self.manifest();
        let exists = manifest
            .try_exists()
            .map_err(|error| format!("Could not read {}: {error}", manifest.display()))?;
        if !exists {
            return Ok(false);
        }
        let docker = Docker::find(&self.environment).ok_or("Docker executable is unavailable")?;
        let runtime = environment::resolve_postgres(&self.home, &self.assets)
            .map_err(|error| format!("Could not resolve config for services: {error}"))?;
        let action = ["ps", "--status", "running", "--services"];
        let listed = self
            .compose(&docker, &runtime, &[], &action, self.limits.query, cancel)
            .await?;
        Ok(!listed.trim_ascii().is_empty())
    }

    /// [`Self::stop`] for a caller that holds the managed-services lock.
    pub(crate) async fn stop_locked(
        &self,
        _lock: &ServicesLock,
        cancel: &CancelSignal,
    ) -> Result<(), String> {
        let docker = Docker::find(&self.environment).ok_or("Docker executable is unavailable")?;
        let manifest = self.manifest();
        if !manifest.exists() {
            return Err(format!("Compose file is missing: {}", manifest.display()));
        }
        let runtime = environment::resolve_postgres(&self.home, &self.assets).map_err(|error| {
            format!("Could not resolve config for services; skipping Docker shutdown: {error}")
        })?;
        self.compose(
            &docker,
            &runtime,
            &Profile::ALL,
            &["stop"],
            self.limits.stop,
            cancel,
        )
        .await
        .map(drop)
    }

    /// Whether `profiles` could be started with the stored settings. Nothing is changed.
    pub async fn check_environment(
        &self,
        hub: &impl Hub,
        profiles: &[Profile],
    ) -> Result<(), String> {
        environment::resolve(&self.home, &self.assets, hub, profiles)
            .await
            .map(drop)
    }

    /// Names each service that would fail a start, or nothing when all are healthy. What docker
    /// cannot answer is a refusal too, and docker's own error text is never quoted.
    pub async fn refusal(&self) -> Option<String> {
        compose::refusal(&self.environment, &self.home, self.limits.query).await
    }

    fn manifest(&self) -> PathBuf {
        self.home.join("services").join("docker-compose.yml")
    }

    async fn up(
        &self,
        docker: &Docker,
        runtime: &ComposeRuntime,
        cancel: &CancelSignal,
    ) -> Result<(), String> {
        let action = ["up", "-d", "--remove-orphans", "--wait"];
        self.compose(
            docker,
            runtime,
            runtime.profiles(),
            &action,
            self.limits.up,
            cancel,
        )
        .await
        .map(drop)
    }

    /// What docker printed, when the action succeeds.
    async fn compose(
        &self,
        docker: &Docker,
        runtime: &ComposeRuntime,
        profiles: &[Profile],
        action: &[&str],
        limit: Duration,
        cancel: &CancelSignal,
    ) -> Result<Vec<u8>, String> {
        let verb = action[0];
        if cancel.is_cancelled() {
            return Err(format!("Docker compose {verb} was interrupted"));
        }
        let manifest = self.manifest();
        let output = docker
            .run(Invocation {
                context: &format!("managed-services compose {verb}"),
                args: compose::arguments(&manifest, profiles, action),
                directory: &self.home.join("services"),
                environment: &self.environment,
                overlay: runtime.environment().clone(),
                limit,
                cancel,
            })
            .await
            .map_err(|error| match error {
                DockerError::Protected(text) => text,
                DockerError::TimedOut => format!(
                    "Docker compose {verb} timed out after {}s",
                    limit.as_secs_f64()
                ),
                DockerError::Interrupted => format!("Docker compose {verb} was interrupted"),
                DockerError::Failed(cause) => {
                    format!("Docker compose execution failed: {cause}")
                }
            })?;
        if output.code == 0 {
            return Ok(output.stdout);
        }
        let text = if output.stderr.is_empty() {
            output.stdout
        } else {
            output.stderr
        };
        Err(format!(
            "Docker compose {verb} failed: {}",
            runtime.mask(&String::from_utf8_lossy(&text))
        ))
    }
}
