//! Provision one managed datastore from the assets deployed by the operator CLI.

use std::ffi::{OsStr, OsString};
use std::io::Read as _;
use std::path::Path;
use std::time::Duration;

use gobby_core::bootstrap::{DatastoreMode, runtime_bootstrap_path};
use gobby_core::degradation::{redact_database_diagnostic, redact_terminal_output};
use gobby_core::durable_file::FileLock;
use gobby_core::files_home::held_folder::HeldFolder;
use gobby_core::local_api_key::publish_bootstrap_expecting;
use serde_yaml::{Mapping, Value};

use crate::bootstrap_file;

use super::{
    CancelSignal, Docker, DockerError, Invocation, Profile, ProviderEnvironment, Services, compose,
    environment, lock,
};

#[derive(Clone, Copy, Debug)]
pub enum InstallTarget {
    Postgres,
    Qdrant { port: u16 },
}

impl Services {
    /// Persists and applies the restart policy for the managed local stack.
    pub async fn set_restart_policy(
        &self,
        enabled: bool,
        cancel: &CancelSignal,
    ) -> Result<(), String> {
        let services = self.home.join("services");
        let _lock = lock::acquire(
            &self.home,
            "managed-services restart policy",
            self.limits.lock,
            cancel,
        )
        .await?;
        let home = HeldFolder::hold(&self.home).map_err(|error| error.to_string())?;
        let (_, bootstrap) = read_bootstrap_at(&runtime_bootstrap_path(&self.home))?;
        let directory = self.install_assets(&home, &services)?;
        if cancel.is_cancelled() {
            return Err("Interrupted before saving the managed restart policy".into());
        }
        compose::write_restart_policy(&directory, enabled)?;

        let saved =
            |cause: &str| format!("Restart policy was saved but could not be applied: {cause}");
        let docker = Docker::find(&self.environment).ok_or_else(|| saved("Docker not found"))?;
        let policy = if enabled { "unless-stopped" } else { "no" };
        let output = docker
            .run(Invocation {
                context: "managed-services docker update",
                args: [
                    "update",
                    "--restart",
                    policy,
                    "gobby-postgres",
                    "services-falkordb-1",
                    "services-qdrant-1",
                ]
                .map(OsString::from)
                .to_vec(),
                directory: &services,
                environment: &self.environment,
                overlay: ProviderEnvironment::new(),
                limit: self.limits.stop,
                cancel,
            })
            .await
            .map_err(|error| match error {
                DockerError::Protected(text) => saved(&text),
                DockerError::TimedOut => saved("Docker update timed out"),
                DockerError::Interrupted => saved("Docker update was interrupted"),
                DockerError::Failed(error) => saved(&format!("Docker update failed: {error}")),
            })?;
        if output.code != 0 {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            let reason = if stderr.trim().is_empty() {
                &stdout
            } else {
                &stderr
            };
            let reason = redact_database_diagnostic(
                reason,
                bootstrap.database_url.as_deref().unwrap_or_default(),
            );
            let detail = compose::printable(&redact_terminal_output(&reason));
            let mut status = format!("Docker update exited with status {}", output.code);
            if !detail.is_empty() {
                status.push_str(": ");
                status.push_str(&detail);
            }
            return Err(saved(&status));
        }
        Ok(())
    }

    /// Checks the managed-install prerequisites before the client deploys any assets.
    pub async fn install_preflight(&self) -> Result<(), String> {
        read_bootstrap_at(&runtime_bootstrap_path(&self.home))?;
        self.check_install_docker().await
    }

    /// Installs one service and returns its lock for any final configuration publication.
    pub async fn install(
        &self,
        target: InstallTarget,
        cancel: &CancelSignal,
    ) -> Result<lock::ServicesLock, String> {
        self.check_install_docker().await?;
        let services = self.home.join("services");
        let home = HeldFolder::hold(&self.home).map_err(|error| error.to_string())?;
        let directory = self.install_assets(&home, &services)?;
        let lock = lock::acquire(
            &self.home,
            "managed-services install",
            self.limits.lock,
            cancel,
        )
        .await?;
        let docker = Docker::find(&self.environment)
            .ok_or("Docker executable is unavailable; install Docker and retry")?;

        let bootstrap_path = runtime_bootstrap_path(&self.home);
        let (bootstrap_parent, bootstrap_name) = bootstrap_location(&bootstrap_path)?;
        let selected_parent = (bootstrap_parent != self.home)
            .then(|| HeldFolder::hold(bootstrap_parent))
            .transpose()
            .map_err(|error| error.to_string())?;
        let bootstrap_dir = selected_parent.as_ref().unwrap_or(&home);
        let (runtime, postgres_url) = match target {
            InstallTarget::Postgres => {
                let bootstrap_lock =
                    bootstrap_file::lock(&bootstrap_path, self.limits.lock, cancel).await?;
                let (document, bootstrap) = read_bootstrap(bootstrap_dir, bootstrap_name)?;
                let runtime =
                    environment::postgres_runtime(&bootstrap, &bootstrap_path, &self.assets)?;
                if cancel.is_cancelled() {
                    return Err("Interrupted before updating bootstrap.yaml".into());
                }
                write_postgres_defaults(&bootstrap_lock, &bootstrap_path, &document)?;
                (runtime, bootstrap.database_url)
            }
            InstallTarget::Qdrant { port } => {
                let (_, bootstrap) = read_bootstrap(bootstrap_dir, bootstrap_name)?;
                let runtime = environment::resolve_qdrant_install(
                    &bootstrap,
                    &bootstrap_path,
                    &self.assets,
                    port,
                )?;
                (runtime, None)
            }
        };

        compose::reconcile_private(
            &directory,
            OsStr::new(compose::TEMPLATE),
            OsStr::new("docker-compose.yml"),
        )?;
        compose::validate_profiles(&self.manifest())?;
        let (profile, args): (Profile, &[&str]) = match target {
            InstallTarget::Postgres => (Profile::Postgres, &["up", "-d", "postgres"]),
            InstallTarget::Qdrant { .. } => (Profile::Qdrant, &["up", "-d", "--wait", "qdrant"]),
        };
        self.compose(&docker, &runtime, &[profile], args, self.limits.up, cancel)
            .await?;
        if let Some(url) = postgres_url.as_deref() {
            // Older volumes can start without pgaudit. Repair them before relying on the
            // container health check, which requires that extension to be present.
            tokio::time::timeout(self.limits.up, probe_extensions(url, cancel))
                .await
                .map_err(|_| "Managed PostgreSQL did not become ready in time")??;
        }
        Ok(lock)
    }

    pub(super) async fn check_install_docker(&self) -> Result<(), String> {
        match compose::install_refusal(&self.environment, &self.home, self.limits.query).await {
            Some(reason) => Err(reason),
            None => Ok(()),
        }
    }

    pub(super) fn install_assets(
        &self,
        home: &HeldFolder,
        services: &Path,
    ) -> Result<HeldFolder, String> {
        if self.assets != services {
            return Err(
                "Managed install assets must be in the Gobby home services directory".into(),
            );
        }
        home.folder(OsStr::new("services"))
            .map_err(|error| error.to_string())
    }
}

fn bootstrap_location(path: &Path) -> Result<(&Path, &OsStr), String> {
    path.parent()
        .zip(path.file_name())
        .ok_or_else(|| "invalid bootstrap path".into())
}

pub(super) fn read_bootstrap_at(path: &Path) -> Result<(Mapping, environment::Bootstrap), String> {
    let (directory, name) = bootstrap_location(path)?;
    let directory = HeldFolder::hold(directory).map_err(|error| error.to_string())?;
    read_bootstrap(&directory, name)
}

fn read_bootstrap(
    directory: &HeldFolder,
    name: &OsStr,
) -> Result<(Mapping, environment::Bootstrap), String> {
    let mut file = directory.open(name)
        .map_err(|_| "Local bootstrap must name an existing files_home. Run `gobby install --files-home <absolute-dir>`.")?;
    let metadata = file
        .metadata()
        .map_err(|_| "could not inspect bootstrap.yaml")?;
    if !metadata.is_file() {
        return Err("bootstrap.yaml must be a regular file".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if metadata.permissions().mode() & 0o077 != 0 {
            return Err("bootstrap.yaml must be private".into());
        }
    }
    let mut text = String::new();
    file.read_to_string(&mut text)
        .map_err(|_| "could not read bootstrap.yaml")?;
    let bootstrap = environment::Bootstrap::parse(&text)?;
    if bootstrap.datastore_mode != DatastoreMode::Local {
        return Err("Managed datastore installation runs on the local hub".into());
    }
    let files_home = bootstrap
        .files_home
        .as_deref()
        .ok_or("files_home is not configured")?;
    if !Path::new(files_home).is_dir() {
        return Err("the configured files_home is unavailable".into());
    }
    if bootstrap.database_url.is_none() {
        return Err(
            "bootstrap.yaml has no database_url. Run `gobby install` to configure PostgreSQL."
                .into(),
        );
    }
    let document = serde_yaml::from_str(&text).map_err(|_| "bootstrap.yaml is not valid YAML")?;
    Ok((document, bootstrap))
}

fn write_postgres_defaults(lock: &FileLock, path: &Path, expected: &Mapping) -> Result<(), String> {
    let mut document = expected.clone();
    for key in [
        "hub_backend",
        "database_path",
        "database_url_ref",
        "postgres_install_mode",
    ] {
        document.remove(Value::String(key.into()));
    }
    let pool = document
        .entry(Value::String("postgres_pool".into()))
        .or_insert_with(|| Value::Mapping(Mapping::new()));
    let pool = pool
        .as_mapping_mut()
        .ok_or("postgres_pool must be a mapping")?;
    for (key, value) in [
        ("min_size", Value::from(2)),
        ("max_size", Value::from(2)),
        ("acquire_timeout_seconds", Value::from(5.0)),
        ("open_timeout_seconds", Value::from(30.0)),
        ("max_lifetime_seconds", Value::from(300.0)),
    ] {
        pool.entry(Value::String(key.into())).or_insert(value);
    }
    if &document != expected {
        publish_bootstrap_expecting(lock, path, &document, expected)
            .map_err(|_| "could not publish PostgreSQL defaults to bootstrap.yaml")?;
    }
    Ok(())
}

async fn probe_extensions(database_url: &str, cancel: &CancelSignal) -> Result<(), String> {
    let mut config = database_url
        .parse::<tokio_postgres::Config>()
        .map_err(|_| "Could not use the managed PostgreSQL URL")?;
    config.connect_timeout(Duration::from_secs(2));
    let (client, connection) = loop {
        if cancel.is_cancelled() {
            return Err("Managed PostgreSQL installation was interrupted".into());
        }
        match config.connect(tokio_postgres::NoTls).await {
            Ok(connected) => break connected,
            Err(error)
                if error.code() == Some(&tokio_postgres::error::SqlState::INVALID_PASSWORD) =>
            {
                return Err("Managed PostgreSQL refused the configured password".into());
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(250)).await,
        }
    };
    let query = client.batch_execute(
        "CREATE EXTENSION IF NOT EXISTS pg_search; \
         CREATE EXTENSION IF NOT EXISTS pgaudit; \
         CREATE EXTENSION IF NOT EXISTS pgcrypto;",
    );
    tokio::select! {
        result = query => result.map_err(|_| "Could not provision the required PostgreSQL extensions".into()),
        _ = connection => Err("The managed PostgreSQL connection ended during the extension probe".into()),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;

    use gobby_core::child::ProviderEnvironment;

    use super::*;

    #[tokio::test]
    async fn qdrant_uses_only_its_profile_and_masks_a_compose_failure()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let home = root.path().canonicalize()?;
        let services = home.join("services");
        let files = home.join("files");
        fs::create_dir_all(services.join("postgres-pgsearch"))?;
        fs::create_dir(&files)?;
        let bootstrap = home.join("bootstrap.yaml");
        fs::write(
            &bootstrap,
            format!(
                "files_home: {}\ndatabase_url: postgresql://example:synthetic-marker@127.0.0.1:1/example\n",
                files.display()
            ),
        )?;
        fs::set_permissions(&bootstrap, fs::Permissions::from_mode(0o600))?;
        fs::write(
            services.join(compose::TEMPLATE),
            include_bytes!("../../../../src/gobby/data/docker-compose.services.yml"),
        )?;
        fs::write(
            services.join("postgres-pgsearch/version.json"),
            include_bytes!("../../../../src/gobby/data/postgres-pgsearch/version.json"),
        )?;
        let docker = home.join("docker");
        fs::write(
            &docker,
            r#"#!/bin/sh
case "$1" in
    ps) exit 0 ;;
    compose)
        test "$#" = 9 && test "$4" = --profile && test "$5" = qdrant &&
        test "$6" = up && test "$8" = --wait && test "$9" = qdrant &&
        test "$GOBBY_QDRANT_HTTP_PORT" = 16333 && test "$GOBBY_QDRANT_GRPC_PORT" = 16334 || exit 95
        case "$*" in *synthetic-marker*) exit 96 ;; esac
        if test -f refuse; then
            printf '%s\n' "$GOBBY_POSTGRES_PASSWORD" >&2
            exit 1
        fi
        exit 0
        ;;
    *) exit 97 ;;
esac
"#,
        )?;
        fs::set_permissions(&docker, fs::Permissions::from_mode(0o700))?;
        let environment = ProviderEnvironment::from([("PATH".into(), home.as_os_str().into())]);
        let installer = Services::new(home.clone(), services.clone(), environment);
        let target = InstallTarget::Qdrant { port: 16333 };
        let cancel = CancelSignal::new();
        let install_lock = installer.install(target, &cancel).await?;
        let manifest = services.join("docker-compose.yml");
        assert_eq!(fs::metadata(manifest)?.permissions().mode() & 0o777, 0o600);
        assert!(
            lock::acquire(&home, "test contention", Duration::ZERO, &cancel)
                .await
                .is_err()
        );
        drop(install_lock);

        fs::write(services.join("refuse"), [])?;
        let error = installer
            .install(target, &cancel)
            .await
            .err()
            .ok_or("fake Compose must fail")?;
        assert!(error.contains("[redacted]"));
        assert!(!error.contains("synthetic-marker"));
        Ok(())
    }

    fn postgres_install_fixture()
    -> Result<(tempfile::TempDir, Services), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let home = root.path().canonicalize()?;
        let services = home.join("services");
        let files = home.join("files");
        fs::create_dir_all(services.join("postgres-pgsearch"))?;
        fs::create_dir(&files)?;
        gobby_core::durable_file::durable_replace(
            &home.join("bootstrap.yaml"),
            format!("files_home: {}\n", files.display()).as_bytes(),
            0o600,
        )?;
        fs::write(
            services.join(compose::TEMPLATE),
            include_bytes!("../../../../src/gobby/data/docker-compose.services.yml"),
        )?;
        fs::write(
            services.join("postgres-pgsearch/version.json"),
            include_bytes!("../../../../src/gobby/data/postgres-pgsearch/version.json"),
        )?;
        let docker = home.join("docker");
        fs::write(
            &docker,
            r#"#!/bin/sh
case "$1" in
    ps) : > "${0%/*}/preflight-complete"; exit 0 ;;
    volume) test -f "${0%/*}/volume-exists" && printf '%s\n' gobby_postgres_data; exit 0 ;;
    compose)
        : > "${0%/*}/compose-called"
        if test "$GOBBY_POSTGRES_PASSWORD" = newer-synthetic-marker; then
            : > "${0%/*}/newer-value-used"
        fi
        exit 93
        ;;
    *) exit 97 ;;
esac
"#,
        )?;
        fs::set_permissions(&docker, fs::Permissions::from_mode(0o700))?;
        fs::write(home.join("volume-exists"), [])?;
        let environment = ProviderEnvironment::from([("PATH".into(), home.as_os_str().into())]);
        Ok((root, Services::new(home, services, environment)))
    }

    #[tokio::test]
    async fn postgres_install_with_existing_volume_and_no_dsn_preserves_bootstrap()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_root, installer) = postgres_install_fixture()?;
        let bootstrap = installer.home.join("bootstrap.yaml");
        let before = fs::read(&bootstrap)?;
        let result = installer
            .install(InstallTarget::Postgres, &CancelSignal::new())
            .await;
        let error = result
            .err()
            .ok_or("without a DSN the install must refuse")?;
        assert!(installer.home.join("volume-exists").is_file());
        assert!(
            fs::read(bootstrap)? == before,
            "existing bootstrap was replaced"
        );
        assert!(!installer.home.join("compose-called").exists());
        assert!(error.contains("no database_url") && error.contains("gobby install"));
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn postgres_install_waits_for_a_bootstrap_writer_and_uses_its_latest_dsn()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_root, installer) = postgres_install_fixture()?;
        let home = installer.home.clone();
        let bootstrap = home.join("bootstrap.yaml");
        let sidecar = gobby_core::durable_file::exclusive_file_lock(&bootstrap)?;
        let mut install = tokio::spawn(async move {
            installer
                .install(InstallTarget::Postgres, &CancelSignal::new())
                .await
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while !home.join("preflight-complete").is_file() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        let waiting = tokio::time::timeout(Duration::from_millis(300), &mut install)
            .await
            .is_err();
        let new_url = "postgresql://example:newer-synthetic-marker@127.0.0.1:1/example";
        let written = format!(
            "files_home: {}\ndatabase_url: {new_url}\napi_key_id: keep-this-id\n",
            home.join("files").display()
        );
        gobby_core::durable_file::durable_replace(&bootstrap, written.as_bytes(), 0o600)?;
        drop(sidecar);
        assert!(waiting, "installer ignored the shared bootstrap sidecar");
        assert!(
            install.await?.is_err(),
            "fake Compose always terminates the install"
        );
        let updated: Value = serde_yaml::from_str(&fs::read_to_string(bootstrap)?)?;
        assert!(
            updated["database_url"].as_str() == Some(new_url),
            "the newer DSN was overwritten"
        );
        assert_eq!(updated["api_key_id"].as_str(), Some("keep-this-id"));
        assert!(updated["postgres_pool"].is_mapping());
        assert!(home.join("newer-value-used").is_file());
        Ok(())
    }
}
