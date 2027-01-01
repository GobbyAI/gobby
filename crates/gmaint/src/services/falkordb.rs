//! Installation of the local managed FalkorDB profile.

use std::ffi::OsStr;
use std::path::PathBuf;

use gobby_core::bootstrap::runtime_bootstrap_path;
use gobby_core::files_home::held_folder::HeldFolder;

use super::{CancelSignal, Docker, Profile, Services, compose, environment, install, lock};

pub const FALKOR_INSTALL_PORT: u16 = 16379;

/// Credentials prepared by the installer's hub configuration writer.
pub struct FalkorInstallConfig {
    pub host: String,
    pub password: String,
    pub generated: bool,
}

/// The generated credential is returned only after the container becomes healthy.
pub struct FalkorInstallOutcome {
    pub generated_password: Option<String>,
    pub manifest: PathBuf,
    pub reconciliation: compose::Reconciliation,
}

/// FalkorDB's Compose password must survive Docker's Redis argument handling.
pub fn validate_falkordb_install_password(password: &str) -> Result<(), &'static str> {
    if password.is_empty() {
        return Err("FalkorDB password must not be empty");
    }
    if !password.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err("FalkorDB password must use printable ASCII without whitespace");
    }
    Ok(())
}

impl Services {
    /// Installs the configured FalkorDB profile and returns a newly generated password, if any.
    pub async fn install_falkordb(
        &self,
        prepare: impl AsyncFnOnce() -> Result<FalkorInstallConfig, String>,
        cancel: &CancelSignal,
    ) -> Result<FalkorInstallOutcome, String> {
        let _lock = lock::acquire(
            &self.home,
            "managed-services install FalkorDB",
            self.limits.lock,
            cancel,
        )
        .await?;
        let home = HeldFolder::hold(&self.home).map_err(|error| error.to_string())?;
        let bootstrap_path = runtime_bootstrap_path(&self.home);
        let (_, bootstrap) = install::read_bootstrap_at(&bootstrap_path)?;
        let directory = self.install_assets(&home, &self.home.join("services"))?;
        self.check_install_docker().await?;
        let docker = Docker::find(&self.environment)
            .ok_or("Docker executable is unavailable; install Docker and retry")?;
        if cancel.is_cancelled() {
            return Err("Interrupted before preparing FalkorDB configuration".into());
        }

        let mut runtime = environment::postgres_runtime(&bootstrap, &bootstrap_path, &self.assets)?;
        let config = prepare().await?;
        validate_falkordb_install_password(&config.password)?;
        environment::set_falkor(
            &mut runtime,
            &config.host,
            FALKOR_INSTALL_PORT,
            &config.password,
        )?;
        let reconciliation = compose::reconcile_private(
            &directory,
            OsStr::new(compose::TEMPLATE),
            OsStr::new("docker-compose.yml"),
        )?;
        let manifest = self.manifest();
        compose::validate_profiles(&manifest)?;
        self.compose(
            &docker,
            &runtime,
            &[Profile::FalkorDb],
            &["up", "-d", "--remove-orphans", "--wait", "falkordb"],
            self.limits.up,
            cancel,
        )
        .await?;
        Ok(FalkorInstallOutcome {
            generated_password: config.generated.then_some(config.password),
            manifest,
            reconciliation,
        })
    }
}
