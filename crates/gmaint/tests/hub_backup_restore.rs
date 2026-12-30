//! Restoring a hub backup.

use std::{fs, io::Write, path::Path};

use chrono::{DateTime, TimeDelta, Utc};
use gobby_maintenance::hub_backup::{
    integrity::{file_digest, open_exclusive_binary},
    manifest::{
        ArtifactRecord, DEFAULT_MAX_AGE, HubBackupManifest, MANIFEST_FORMAT, MANIFEST_NAME,
        MANIFEST_VERSION, STORE_KEYS, SourceIdentity, StoreRecord, VerificationState,
        check_manifest_gate, load_manifest, write_manifest,
    },
};

pub(super) fn fixture_manifest(
    root: &Path,
    now: DateTime<Utc>,
) -> std::io::Result<HubBackupManifest> {
    let artifact = root.join("fixture.txt");
    open_exclusive_binary(&artifact)?.write_all(b"fixture")?;
    let (sha256, size_bytes) = file_digest(&artifact)?;
    let verified = VerificationState {
        verified: true,
        method: Some("fixture".into()),
        timestamp: Some(now.to_rfc3339()),
    };
    Ok(HubBackupManifest {
        manifest_format: MANIFEST_FORMAT.into(),
        manifest_version: MANIFEST_VERSION,
        created_at: now.to_rfc3339(),
        gobby_version: "0.9.0".into(),
        source_identity: SourceIdentity {
            pg_system_identifier: "987654321".into(),
            database_name: "fixture".into(),
            database_oid: 16_384,
        },
        backup_starting_head: 7,
        row_count_probes: Default::default(),
        artifacts: vec![ArtifactRecord {
            name: "fixture".into(),
            path: "fixture.txt".into(),
            sha256,
            size_bytes,
        }],
        stores: STORE_KEYS
            .into_iter()
            .map(|name| {
                (
                    name.into(),
                    StoreRecord {
                        archive_verified: verified.clone(),
                        restore_verified: verified.clone(),
                        details: Default::default(),
                    },
                )
            })
            .collect(),
        epoch_id: None,
    })
}

fn written_manifest(root: &Path, now: DateTime<Utc>) -> std::io::Result<HubBackupManifest> {
    let manifest = fixture_manifest(root, now)?;
    let path = root.join(MANIFEST_NAME);
    write_manifest(&manifest, &path)?;
    load_manifest(&path)
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
struct RestoreFixture {
    _temp: tempfile::TempDir,
    home: std::path::PathBuf,
    backup: std::path::PathBuf,
    destination: std::path::PathBuf,
    manifest: HubBackupManifest,
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
impl RestoreFixture {
    fn new() -> Result<Self, Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;

        use gobby_maintenance::{
            files_archive::write::archive_files_home,
            hub_backup::postgres::{DUMP_PATH, GLOBALS_PATH},
        };

        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let home = root.join("home");
        let backup = root.join("backup");
        let destination = root.join("destination");
        let source = root.join("source");
        for directory in [&home, &backup, &destination, &source] {
            fs::create_dir(directory)?;
            fs::set_permissions(directory, fs::Permissions::from_mode(0o700))?;
        }
        fs::create_dir(backup.join("postgres"))?;
        fs::create_dir(backup.join("files"))?;

        let bootstrap = home.join("bootstrap.yaml");
        open_exclusive_binary(&bootstrap)?.write_all(b"# destination bootstrap\n")?;
        fs::write(source.join("NOTE.md"), b"restored note")?;
        archive_files_home(&source, &home, &backup.join("files/files_home.tar"))?;
        open_exclusive_binary(&backup.join(DUMP_PATH))?.write_all(b"fake PostgreSQL archive")?;
        open_exclusive_binary(&backup.join(GLOBALS_PATH))?.write_all(
            b"CREATE ROLE fixture_stable_role;\n\
              ALTER ROLE fixture_stable_role WITH LOGIN PASSWORD 'archived-test-password';\n",
        )?;

        let mut manifest = fixture_manifest(&backup, Utc::now())?;
        for (name, relative) in [
            ("postgres-dump", DUMP_PATH),
            ("postgres-globals", GLOBALS_PATH),
            ("files-home", "files/files_home.tar"),
        ] {
            let (sha256, size_bytes) = file_digest(&backup.join(relative))?;
            manifest.artifacts.push(ArtifactRecord {
                name: name.into(),
                path: relative.into(),
                sha256,
                size_bytes,
            });
        }
        Ok(Self {
            _temp: temp,
            home,
            backup,
            destination,
            manifest,
        })
    }

    fn write_manifest(&self) -> std::io::Result<()> {
        use gobby_maintenance::hub_backup::integrity::verify_artifacts;

        let path = self.backup.join(MANIFEST_NAME);
        write_manifest(&self.manifest, &path)?;
        let written = load_manifest(&path)?;
        verify_artifacts(&self.backup, &written.artifacts)
    }

    fn write_python_manifest(&self) -> Result<(), Box<dyn std::error::Error>> {
        use std::process::Command;

        let input = self.home.join("manifest-input.json");
        write_manifest(&self.manifest, &input)?;
        let output = Command::new("uv")
            .args([
                "run",
                "--no-sync",
                "--offline",
                "python",
                "-I",
                "-c",
                "from pathlib import Path\n\
                 from sys import argv\n\
                 from gobby.cli.hub_backup._manifest import load_manifest, write_manifest\n\
                 write_manifest(load_manifest(Path(argv[1])), Path(argv[2]))",
            ])
            .arg(input)
            .arg(self.backup.join(MANIFEST_NAME))
            .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
            .env("GOBBY_TEST_PROTECT", "1")
            .env_remove("DATABASE_URL")
            .env_remove("GOBBY_SCHEMA_TEST_DATABASE_URL")
            .env_remove("GOBBY_HUB_REHEARSAL_PROFILE")
            .output()?;
        assert!(
            output.status.success(),
            "Python manifest writer: {:?}",
            output
        );
        let written = load_manifest(&self.backup.join(MANIFEST_NAME))?;
        gobby_maintenance::hub_backup::integrity::verify_artifacts(
            &self.backup,
            &written.artifacts,
        )?;
        Ok(())
    }
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
mod replay {
    use super::*;
    use std::fs::OpenOptions;
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    use gobby_core::child::{CancelSignal, ProviderEnvironment};
    use gobby_core::pid_file::{Role, claim_pid_file};
    use gobby_maintenance::hub_backup::integrity::file_digest;
    use gobby_maintenance::hub_backup::restore::{RestoreDatabase, RestoreRequest, restore};
    use gobby_maintenance::postgres_backup::{Database, Inspection, PostgresBackup};
    use uuid::Uuid;

    const ADDRESS: &str = "postgresql://gobby_test:fixture-secret@127.0.0.1:60892/gobby_test";
    const LIST: &str = "exec|-i|gobby-postgres-test-1|pg_restore|--list|";
    const GLOBALS: &str =
        "exec|-i|gobby-postgres-test-1|psql|-U|gobby_test|-d|postgres|-v|ON_ERROR_STOP=1|";
    const DUMP: &str = "exec|-i|-e|PGOPTIONS=-c event_triggers=off|gobby-postgres-test-1|pg_restore|--no-owner|-U|gobby_test|-d|gobby_test|";

    struct FakeDatabase<'a>(&'a RestoreFixture);

    impl FakeDatabase<'_> {
        fn record(&self, database_url: &str, step: &str) -> Result<(), String> {
            assert!(
                database_url == ADDRESS,
                "resolved address changed during restore"
            );
            let locked = claim_pid_file(&self.0.home.join("gobby.pid"), Role::Daemon)
                .map_err(|error| error.to_string())?;
            assert!(locked.is_none(), "daemons must be excluded during {step}");
            let mut calls = OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.0.home.join("calls"))
                .map_err(|error| error.to_string())?;
            writeln!(calls, "{step}").map_err(|error| error.to_string())
        }
    }

    impl Database for FakeDatabase<'_> {
        async fn inspect(&self, database_url: &str) -> Result<Inspection, String> {
            self.record(database_url, "inspect")?;
            Ok(Inspection {
                server_version: "18".into(),
                pg_search: true,
                pgaudit: true,
                pgcrypto: true,
            })
        }

        async fn reset(&self, database_url: &str) -> Result<(), String> {
            self.record(database_url, "reset")
        }

        async fn release_restored_epoch(&self, database_url: &str) -> Result<Option<Uuid>, String> {
            self.record(database_url, "epoch")?;
            Ok(None)
        }
    }

    impl RestoreDatabase for FakeDatabase<'_> {
        async fn system_identifier(&self, database_url: &str) -> Result<String, String> {
            self.record(database_url, "identity")?;
            Ok("987654321".into())
        }

        async fn drain_restored_principals(&self, database_url: &str) -> Result<i64, String> {
            self.record(database_url, "drain")?;
            if self.0.home.join("principal-remains").exists() {
                return Err("an ephemeral PostgreSQL login remains".into());
            }
            Ok(1)
        }
    }

    fn runner(fixture: &RestoreFixture) -> std::io::Result<PostgresBackup> {
        let bin = fixture.home.join("bin");
        fs::create_dir(&bin)?;
        let docker = bin.join("docker");
        fs::write(
            &docker,
            r#"#!/bin/sh
set -eu
cd "$(dirname "$0")/.."
{ printf '%s|' "$@"; printf '\n'; } >> calls
case "$*" in
  *pg_control_system*) printf '%s\n' 987654321 ;;
  *'pg_restore --list')
    test ! -e ../destination/NOTE.md
    cat > listed
    ;;
  *'psql -U gobby_test -d postgres -v ON_ERROR_STOP=1')
    test "$(cat ../destination/NOTE.md)" = 'restored note'
    cat > globals
    if test -f pause-globals; then
      : > globals-ready
      exec /bin/sleep 30
    fi
    if test -f change-original-dump; then
      printf 'original dump changed' > ../backup/postgres/gobby.dump
    fi
    ;;
  *'pg_restore --no-owner -U gobby_test -d gobby_test')
    test -s globals
    cat > applied
    ;;
  *) exit 64 ;;
esac
"#,
        )?;
        fs::set_permissions(&docker, fs::Permissions::from_mode(0o700))?;
        let environment = ProviderEnvironment::from([
            (
                "PATH".into(),
                format!("{}:/usr/bin:/bin", bin.display()).into(),
            ),
            ("GOBBY_TEST_PROTECT".into(), "1".into()),
            ("GOBBY_TEST_ALLOW_DOCKER".into(), "1".into()),
        ]);
        Ok(PostgresBackup::new(fixture.home.clone(), environment))
    }

    async fn replay(
        fixture: &RestoreFixture,
        runner: &PostgresBackup,
        address: &str,
    ) -> Result<(), String> {
        restore(
            runner,
            &FakeDatabase(fixture),
            RestoreRequest {
                backup: &fixture.backup,
                files_home: &fixture.destination,
                database_url: address,
                clean: false,
            },
            &CancelSignal::new(),
        )
        .await?;
        Ok(())
    }

    #[tokio::test]
    async fn invalid_globals_leave_files_home_untouched() -> Result<(), Box<dyn std::error::Error>>
    {
        let mut fixture = RestoreFixture::new()?;
        let record = fixture
            .manifest
            .artifacts
            .iter_mut()
            .find(|record| record.path == "postgres/globals.sql")
            .ok_or("fixture globals artifact is missing")?;
        let globals_path = fixture.backup.join(&record.path);
        fs::write(&globals_path, [0xff])?;
        (record.sha256, record.size_bytes) = file_digest(&globals_path)?;
        fixture.write_manifest()?;
        let written = load_manifest(&fixture.backup.join(MANIFEST_NAME))?;
        gobby_maintenance::hub_backup::integrity::verify_artifacts(
            &fixture.backup,
            &written.artifacts,
        )?;

        assert!(replay(&fixture, &runner(&fixture)?, ADDRESS).await.is_err());
        assert!(fixture.destination.read_dir()?.next().is_none());
        assert!(!fixture.home.join("globals").exists());
        assert!(!fixture.home.join("applied").exists());
        Ok(())
    }

    #[tokio::test]
    async fn cancel_during_globals_prevents_reset() -> Result<(), Box<dyn std::error::Error>> {
        let fixture = RestoreFixture::new()?;
        fixture.write_manifest()?;
        fs::write(fixture.home.join("pause-globals"), [])?;
        let runner = runner(&fixture)?;
        let database = FakeDatabase(&fixture);
        let cancel = CancelSignal::new();
        let ready = fixture.home.join("globals-ready");
        let interrupt = async {
            let observed = tokio::time::timeout(Duration::from_secs(10), async {
                let mut checks = tokio::time::interval(Duration::from_millis(10));
                while !ready.is_file() {
                    checks.tick().await;
                }
            })
            .await;
            cancel.cancel();
            observed
        };
        let (result, observed) = tokio::join!(
            restore(
                &runner,
                &database,
                RestoreRequest {
                    backup: &fixture.backup,
                    files_home: &fixture.destination,
                    database_url: ADDRESS,
                    clean: true,
                },
                &cancel,
            ),
            interrupt,
        );
        observed?;
        let error = result.expect_err("restore must report interruption");
        assert!(error.contains("files_home restored"), "{error}");
        assert!(error.contains("run the restore again"), "{error}");
        assert!(!error.contains("before any change"), "{error}");
        assert_eq!(
            fs::read(fixture.destination.join("NOTE.md"))?,
            b"restored note"
        );
        let calls = fs::read_to_string(fixture.home.join("calls"))?;
        assert!(!calls.lines().any(|call| call == "reset" || call == DUMP));
        Ok(())
    }

    #[tokio::test]
    async fn a_python_manifest_drives_the_restore_in_order()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut fixture = RestoreFixture::new()?;
        fixture.manifest.created_at = (Utc::now() - chrono::Duration::days(30)).to_rfc3339();
        fixture.manifest.source_identity.pg_system_identifier = "123456789".into();
        fixture.write_python_manifest()?;
        fs::write(fixture.home.join("change-original-dump"), [])?;
        replay(&fixture, &runner(&fixture)?, ADDRESS).await?;

        let calls = fs::read_to_string(fixture.home.join("calls"))?;
        assert!(!calls.contains("fixture-secret"));
        let actions: Vec<_> = calls
            .lines()
            .filter(|line| !line.contains("pg_control_system") && *line != "identity")
            .collect();
        assert_eq!(actions, [LIST, GLOBALS, DUMP, "epoch", "inspect", "drain"]);
        assert_eq!(
            fs::read(fixture.home.join("listed"))?,
            b"fake PostgreSQL archive"
        );
        assert_eq!(
            fs::read(fixture.home.join("applied"))?,
            b"fake PostgreSQL archive"
        );
        assert_eq!(
            fs::read(fixture.backup.join("postgres/gobby.dump"))?,
            b"original dump changed"
        );
        let globals = fs::read_to_string(fixture.home.join("globals"))?;
        assert!(globals.contains("CREATE ROLE fixture_stable_role;"));
        assert!(globals.contains("ALTER ROLE fixture_stable_role WITH LOGIN"));
        assert!(!globals.contains("archived-test-password"));
        assert_eq!(
            fs::read(fixture.destination.join("NOTE.md"))?,
            b"restored note"
        );
        Ok(())
    }

    #[tokio::test]
    async fn an_ungated_restore_writes_nothing() -> Result<(), Box<dyn std::error::Error>> {
        for failure in [
            "unverified archive",
            "unverified restore",
            "duplicate",
            "changed",
            "unnamed target",
        ] {
            let mut fixture = RestoreFixture::new()?;
            let store = fixture
                .manifest
                .stores
                .get_mut("postgres")
                .expect("postgres store");
            let unverified = VerificationState {
                verified: false,
                method: None,
                timestamp: None,
            };
            match failure {
                "unverified archive" => store.archive_verified = unverified,
                "unverified restore" => store.restore_verified = unverified,
                "duplicate" => fixture
                    .manifest
                    .artifacts
                    .push(fixture.manifest.artifacts[1].clone()),
                _ => {}
            }
            fixture.write_manifest()?;
            if failure == "changed" {
                fs::write(
                    fixture.backup.join("fixture.txt"),
                    b"changed after manifest write",
                )?;
            }
            let address = if failure == "unnamed target" {
                "postgresql://gobby_test:fixture-secret@127.0.0.1:60893/gobby_test"
            } else {
                ADDRESS
            };
            let error = replay(&fixture, &runner(&fixture)?, address)
                .await
                .expect_err("restore refused");
            assert!(!error.contains("fixture-secret"));
            assert!(
                !fixture.home.join("calls").exists(),
                "database access after {failure}"
            );
            assert!(
                fixture.destination.read_dir()?.next().is_none(),
                "files restored after {failure}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn no_daemon_runs_during_a_restore() -> Result<(), Box<dyn std::error::Error>> {
        let fixture = RestoreFixture::new()?;
        fixture.write_manifest()?;
        let runner = runner(&fixture)?;
        let pid = fixture.home.join("gobby.pid");
        let daemon = claim_pid_file(&pid, Role::Daemon)?.expect("fixture daemon acquired lock");
        assert!(replay(&fixture, &runner, ADDRESS).await.is_err());
        assert!(!fixture.home.join("calls").exists());
        assert!(fixture.destination.read_dir()?.next().is_none());
        drop(daemon);

        replay(&fixture, &runner, ADDRESS).await?;
        // FakeDatabase attempts the actual daemon claim at each database call, through drain.
        assert!(claim_pid_file(&pid, Role::Daemon)?.is_some());
        Ok(())
    }

    #[tokio::test]
    async fn the_database_target_must_match() -> Result<(), Box<dyn std::error::Error>> {
        for (field, address) in [
            ("port", "postgresql://gobby_test@127.0.0.1:60893/gobby_test"),
            (
                "user",
                "postgresql://another_user@127.0.0.1:60892/gobby_test",
            ),
            (
                "database",
                "postgresql://gobby_test@127.0.0.1:60892/another_db",
            ),
        ] {
            let fixture = RestoreFixture::new()?;
            fixture.write_manifest()?;
            assert!(
                replay(&fixture, &runner(&fixture)?, address).await.is_err(),
                "{field} must match"
            );
            assert!(!fixture.home.join("calls").exists());
            assert!(fixture.destination.read_dir()?.next().is_none());
        }

        let fixture = RestoreFixture::new()?;
        fixture.write_manifest()?;
        let runner = runner(&fixture)?;
        let script = fixture.home.join("bin/docker");
        let command = fs::read_to_string(&script)?.replace("987654321", "987654322");
        fs::write(&script, command)?;
        let error = replay(&fixture, &runner, ADDRESS)
            .await
            .expect_err("another PostgreSQL system");
        assert!(!error.contains("fixture-secret"));
        let calls = fs::read_to_string(fixture.home.join("calls"))?;
        assert!(calls.contains("pg_control_system"));
        assert!(!calls.contains("pg_restore"));
        assert!(
            !calls
                .lines()
                .any(|call| [GLOBALS, "reset", "drain"].contains(&call))
        );
        assert!(fixture.destination.read_dir()?.next().is_none());
        Ok(())
    }

    #[tokio::test]
    async fn restored_run_principals_are_removed() -> Result<(), Box<dyn std::error::Error>> {
        let fixture = RestoreFixture::new()?;
        fixture.write_manifest()?;
        let runner = runner(&fixture)?;
        fs::write(fixture.home.join("principal-remains"), [])?;
        let error = replay(&fixture, &runner, ADDRESS)
            .await
            .expect_err("remaining principal must refuse success");
        assert!(error.contains("an ephemeral PostgreSQL login remains"));
        assert_eq!(
            fs::read(fixture.home.join("applied"))?,
            b"fake PostgreSQL archive"
        );
        assert_eq!(
            fs::read_to_string(fixture.home.join("calls"))?
                .lines()
                .last(),
            Some("drain")
        );
        Ok(())
    }

    #[tokio::test]
    async fn the_bootstrap_is_unchanged() -> Result<(), Box<dyn std::error::Error>> {
        for fail in [false, true] {
            let fixture = RestoreFixture::new()?;
            fixture.write_manifest()?;
            let bootstrap = fixture.home.join("bootstrap.yaml");
            let bytes = fs::read(&bootstrap)?;
            let mode = fs::metadata(&bootstrap)?.permissions().mode();
            let runner = runner(&fixture)?;
            if fail {
                // The subprocess refuses globals replay after files have been restored.
                fs::create_dir(fixture.home.join("globals"))?;
            }
            let result = replay(&fixture, &runner, ADDRESS).await;
            if fail {
                let error = result.expect_err("globals replay must fail");
                assert!(error.contains("files_home restored"), "{error}");
                assert!(error.contains("run the restore again"), "{error}");
            } else {
                result?;
            }
            assert_eq!(
                fs::read(fixture.destination.join("NOTE.md"))?,
                b"restored note"
            );
            assert_eq!(fs::read(&bootstrap)?, bytes);
            assert_eq!(fs::metadata(&bootstrap)?.permissions().mode(), mode);
            assert!(!fixture.backup.join("bootstrap.yaml").exists());
        }
        Ok(())
    }

    #[tokio::test]
    #[ignore = "drops and recreates a database: select it by name, on the dedicated rehearsal stack"]
    async fn a_python_backup_restores() -> Result<(), Box<dyn std::error::Error>> {
        // test-quality: allow UNCONDITIONAL_SKIP -- drops and recreates a database, so it runs only by name on the dedicated rehearsal stack
        use std::path::PathBuf;

        use gobby_maintenance::hub_backup::{
            postgres::inventory,
            rehearsal::{PROFILE_ENV, RehearsalProfile},
        };
        use gobby_maintenance::postgres_backup::HubDatabase;

        let profile_path = std::env::var_os(PROFILE_ENV)
            .map(PathBuf::from)
            .ok_or("the dedicated rehearsal profile is required")?;
        let backup = std::env::var_os("GOBBY_HUB_REHEARSAL_PYTHON_BACKUP")
            .map(PathBuf::from)
            .ok_or("a Python backup from the rehearsal is required")?;
        let profile: RehearsalProfile = serde_json::from_slice(&fs::read(profile_path)?)?;
        let runner = PostgresBackup::new(profile.gobby_home.clone(), std::env::vars_os().collect());
        let target = runner.target().await?;
        let service = &profile.services["postgres"];
        assert_eq!(target.container, service.container_id);
        let config = target.database_url.parse::<tokio_postgres::Config>()?;
        assert_eq!(config.get_ports(), [service.port]);
        assert_eq!(config.get_dbname(), Some("gobby_test"));

        let files = tempfile::tempdir()?;
        let manifest = load_manifest(&backup.join(MANIFEST_NAME))?;
        assert!(!manifest.row_count_probes.is_empty());
        restore(
            &runner,
            &HubDatabase,
            RestoreRequest {
                backup: &backup,
                files_home: &files.path().canonicalize()?,
                database_url: &target.database_url,
                clean: true,
            },
            &CancelSignal::new(),
        )
        .await?;
        assert_eq!(
            inventory(&target.database_url).await?.row_counts,
            manifest.row_count_probes
        );
        Ok(())
    }
}

#[test]
fn the_manifest_gate_names_each_refusal() -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let now = "2026-12-28T00:00:00Z".parse::<DateTime<Utc>>()?;
    let manifest = written_manifest(&root, now)?;
    let gate = |candidate: &HubBackupManifest, source: &SourceIdentity| {
        check_manifest_gate(candidate, &root, source, now, DEFAULT_MAX_AGE)
    };
    let source = &manifest.source_identity;
    let sound = gate(&manifest, source);
    assert!(
        sound.ok,
        "fixture is not a verified backup: {:?}",
        sound.reasons
    );

    let mut old = manifest.clone();
    old.created_at = (now - DEFAULT_MAX_AGE - TimeDelta::seconds(1)).to_rfc3339();
    let decision = gate(&old, source);
    assert!(
        !decision.ok
            && decision
                .reasons
                .iter()
                .any(|reason| reason.contains("maximum age"))
    );

    let mut other = source.clone();
    other.database_oid += 1;
    let decision = gate(&manifest, &other);
    assert!(
        !decision.ok
            && decision
                .reasons
                .iter()
                .any(|reason| reason.contains("identity"))
    );

    let mut unverified = manifest.clone();
    unverified
        .stores
        .get_mut("qdrant")
        .unwrap()
        .restore_verified
        .verified = false;
    let decision = gate(&unverified, source);
    assert!(
        !decision.ok
            && decision
                .reasons
                .iter()
                .any(|reason| reason.contains("qdrant"))
    );

    let mut future = manifest.clone();
    future.created_at = (now + TimeDelta::seconds(300)).to_rfc3339();
    assert!(
        gate(&future, source).ok,
        "exactly 300 seconds ahead is allowed"
    );
    future.created_at = (now + TimeDelta::seconds(301)).to_rfc3339();
    let over_limit = gate(&future, source);

    fs::write(root.join("fixture.txt"), b"changed")?;
    let decision = gate(&manifest, source);
    assert!(
        !decision.ok
            && decision
                .reasons
                .iter()
                .any(|reason| reason.contains("fixture.txt"))
    );
    assert!(
        !over_limit.ok
            && over_limit
                .reasons
                .iter()
                .any(|reason| reason.contains("future")),
        "a backup dated more than 300 seconds ahead must name the future timestamp refusal"
    );
    Ok(())
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
#[test]
fn a_restore_needs_a_proven_absence() -> Result<(), Box<dyn std::error::Error>> {
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};

    use gobby_core::pid_file::{Role, claim_pid_file};
    use gobby_maintenance::hub_backup::restore::claim;

    if let Some(home) = std::env::var_os("GOBBY_BACKUP_FIXTURE_HOME") {
        return hold_fixture_maintenance_claim(Path::new(&home));
    }

    let temp = tempfile::tempdir()?;
    let home = temp.path().canonicalize()?;
    let pid_file = home.join("gobby.pid");

    let absent = claim(&home)?;
    assert!(claim_pid_file(&pid_file, Role::Daemon)?.is_none());
    drop(absent);

    let daemon = claim_pid_file(&pid_file, Role::Daemon)?.expect("fixture daemon acquired lock");
    assert!(claim(&home).is_err(), "an admitted daemon blocks restore");
    drop(daemon);

    let mut other = Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "hub_backup_restore::a_restore_needs_a_proven_absence",
            "--nocapture",
        ])
        .env("GOBBY_BACKUP_FIXTURE_HOME", &home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut output = BufReader::new(other.stdout.take().expect("child stdout"));
    let reached = (&mut output)
        .lines()
        .any(|line| line.is_ok_and(|line| line == "maintenance claim held"));
    let result = reached.then(|| claim(&home));
    let status = other.wait()?;
    assert!(
        status.success() && reached,
        "maintenance fixture acquired its claim"
    );
    assert!(
        result.expect("claim attempted").is_err(),
        "an independent maintenance lock blocks restore"
    );

    let mut child = Command::new("/bin/cat")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()?;
    let child_pid = format!("{}\n", child.id());
    let live_result = fs::write(&pid_file, &child_pid).map(|()| claim(&home));
    let child_status = child.wait()?;
    assert!(child_status.success());
    assert!(
        live_result?.is_err(),
        "a live PID without a lock blocks restore"
    );

    let dead = claim(&home)?;
    assert!(claim_pid_file(&pid_file, Role::Daemon)?.is_none());
    drop(dead);

    fs::write(&pid_file, b"malformed")?;
    assert!(
        claim(&home).is_err(),
        "a malformed PID record blocks restore"
    );
    assert_eq!(fs::read(&pid_file)?, b"malformed");
    Ok(())
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
fn hold_fixture_maintenance_claim(home: &Path) -> Result<(), Box<dyn std::error::Error>> {
    use std::io::{self, Read};

    use gobby_core::pid_file::{Role, claim_pid_file};

    let pid = home.join("gobby.pid");
    let _claim = claim_pid_file(&pid, Role::Maintenance)?.expect("fixture acquired claim");
    println!("maintenance claim held");
    io::stdout().flush()?;
    io::stdin().read_to_end(&mut Vec::new())?;
    Ok(())
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
#[test]
fn a_partial_files_restore_keeps_the_first_member() -> Result<(), Box<dyn std::error::Error>> {
    use std::{
        fs::File,
        io::{self, Read, Seek, SeekFrom},
        os::unix::fs::PermissionsExt,
    };

    use gobby_maintenance::files_archive::{
        FilesArchiveError, maintenance_claim,
        restore::{RestoreOptions, restore_files_home},
        write::archive_files_home,
    };

    struct FailingSeek {
        file: File,
        offset: u64,
    }

    impl Read for FailingSeek {
        fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
            self.file.read(output)
        }
    }

    impl Seek for FailingSeek {
        fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
            if position == SeekFrom::Start(self.offset) {
                return Err(io::Error::other("injected second-member read failure"));
            }
            self.file.seek(position)
        }
    }

    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let source = root.join("source");
    let destination = root.join("destination");
    let home = root.join("home");
    for directory in [&source, &destination, &home] {
        fs::create_dir(directory)?;
        fs::set_permissions(directory, fs::Permissions::from_mode(0o700))?;
    }
    fs::write(source.join("a.txt"), b"first")?;
    fs::write(source.join("b.txt"), b"second")?;
    let path = root.join("files.tar");
    let summary = archive_files_home(&source, &home, &path)?;

    let mut archive = tar::Archive::new(File::open(&path)?);
    let mut entries = archive.entries()?;
    let first = entries.next().expect("written first member")?;
    assert_eq!(first.path()?.as_os_str(), "a.txt");
    let second = entries.next().expect("written second member")?;
    assert_eq!(second.path()?.as_os_str(), "b.txt");
    let offset = second.raw_file_position();

    let claim = maintenance_claim(&home)?;
    let result = restore_files_home(
        FailingSeek {
            file: File::open(&path)?,
            offset,
        },
        &destination,
        RestoreOptions {
            prefix: "",
            expected_sha256: Some(&summary.sha256),
        },
        &claim,
    );
    assert!(matches!(
        result,
        Err(FilesArchiveError::Io(io::ErrorKind::Other))
    ));
    assert_eq!(fs::read(destination.join("a.txt"))?, b"first");
    assert!(!destination.join("b.txt").exists());
    Ok(())
}
