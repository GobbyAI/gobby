//! FalkorDB provisioning with temporary assets and a fake Docker program.

#![cfg(unix)]

use std::cell::Cell;
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use gobby_core::child::{CancelSignal, ProviderEnvironment};
use gobby_maintenance::services::{FalkorInstallConfig, Services};
use tempfile::TempDir;

const PASSWORD: &str = "synthetic-falkor-marker";
const BOOTSTRAP: &str =
    "database_url: postgresql://example:synthetic-postgres-marker@127.0.0.1:1/example\n";

struct Fixture {
    _root: TempDir,
    home: PathBuf,
    services: Services,
}

impl Fixture {
    fn new() -> Result<Self, Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let home = root.path().canonicalize()?;
        let assets = home.join("services");
        fs::create_dir_all(assets.join("postgres-pgsearch"))?;
        fs::write(
            assets.join("docker-compose.services.yml"),
            include_bytes!("../../../src/gobby/data/docker-compose.services.yml"),
        )?;
        fs::write(
            assets.join("postgres-pgsearch/version.json"),
            include_bytes!("../../../src/gobby/data/postgres-pgsearch/version.json"),
        )?;
        let docker = home.join("docker");
        fs::write(
            &docker,
            r#"#!/bin/sh
case "$1" in
    ps) printf '%s' queried > "$0.queried" ;;
    compose)
        test "$4" = --profile && test "$5" = falkordb && test "$6" = up || exit 91
        case "$*" in *--wait*falkordb) ;; *) exit 92 ;; esac
        case "$*" in *synthetic-falkor-marker*) exit 93 ;; esac
        test -f prepared && test "$GOBBY_FALKORDB_PASSWORD" = synthetic-falkor-marker || exit 94
        test "$GOBBY_FALKORDB_HOST" = graph.example && test "$GOBBY_FALKORDB_PORT" = 16379 || exit 95
        printf '%s' ready > started
        if test -f refuse; then
            printf 'FalkorDB fixture failed: %s\n' "$GOBBY_FALKORDB_PASSWORD" >&2
            exit 19
        fi
        ;;
    *) exit 96 ;;
esac
"#,
        )?;
        fs::set_permissions(&docker, fs::Permissions::from_mode(0o700))?;
        let environment = ProviderEnvironment::from([("PATH".into(), home.as_os_str().into())]);
        let services = Services::new(home.clone(), assets, environment);
        let fixture = Self {
            _root: root,
            home,
            services,
        };
        fixture.bootstrap()?;
        Ok(fixture)
    }

    fn bootstrap(&self) -> std::io::Result<()> {
        let bootstrap = self.home.join("bootstrap.yaml");
        fs::write(
            &bootstrap,
            format!("files_home: {}\n{BOOTSTRAP}", self.home.display()),
        )?;
        fs::set_permissions(bootstrap, fs::Permissions::from_mode(0o600))
    }

    fn assets(&self) -> &Path {
        &self.services.assets
    }

    fn prepare(&self, generated: bool) -> Result<FalkorInstallConfig, String> {
        fs::write(self.assets().join("prepared"), []).map_err(|error| error.to_string())?;
        Ok(FalkorInstallConfig {
            host: "graph.example".into(),
            password: PASSWORD.into(),
            generated,
        })
    }
}

#[tokio::test]
async fn falkordb_uses_persisted_config_and_its_own_healthy_profile()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new()?;
    let cancel = CancelSignal::new();
    let generated = fixture
        .services
        .install_falkordb(async || fixture.prepare(true), &cancel)
        .await?;
    let started = fs::read_to_string(fixture.assets().join("started"));
    assert_eq!(started.as_deref().ok(), Some("ready"), "{started:?}");
    assert!(
        generated
            .generated_password
            .is_some_and(|password| password == PASSWORD)
    );

    let reused = fixture
        .services
        .install_falkordb(async || fixture.prepare(false), &cancel)
        .await?;
    assert!(reused.generated_password.is_none());

    fs::write(fixture.assets().join("refuse"), [])?;
    let Err(error) = fixture
        .services
        .install_falkordb(async || fixture.prepare(false), &cancel)
        .await
    else {
        panic!("fake Compose must refuse the deployment");
    };
    assert!(error.contains("FalkorDB fixture failed: [redacted]"));
    assert!(!error.contains(PASSWORD));
    Ok(())
}

#[tokio::test]
async fn a_remote_hub_cannot_prepare_local_falkordb_config()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new()?;
    fs::write(
        fixture.home.join("bootstrap.yaml"),
        "datastore_mode: remote\nhub_daemon_url: https://hub.example.test:60887\n",
    )?;
    let prepared = Cell::new(false);
    let Err(error) = fixture
        .services
        .install_falkordb(
            async || {
                prepared.set(true);
                fixture.prepare(false)
            },
            &CancelSignal::new(),
        )
        .await
    else {
        panic!("remote bootstrap must refuse local provisioning");
    };
    assert!(error.contains("local hub"), "{error}");
    assert!(fixture.services.install_preflight().await.is_err());
    assert!(!prepared.get());
    assert!(!fixture.home.join("docker.queried").exists());
    assert!(!fixture.assets().join("docker-compose.yml").exists());
    Ok(())
}
