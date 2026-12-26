//! The logical PostgreSQL backup and its restore.
//!
//! `docker` is a script in the test's own directory and the database is a recorder, so these
//! tests reach no real docker and no hub. The one exception is
//! `a_backup_restores_with_equal_probes`, which replaces a real database: it runs only when it
//! is selected by name, and only on the dedicated stack of a rehearsal profile.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use gobby_core::child::{CancelSignal, ProviderEnvironment};
use gobby_core::pid_file::{Role, claim_pid_file};
use gobby_maintenance::hub_backup::integrity::file_digest;
use gobby_maintenance::hub_backup::rehearsal::{PROFILE_ENV, RehearsalProfile};
use gobby_maintenance::postgres_backup::target::container;
use gobby_maintenance::postgres_backup::{
    DUMP_NAME, Database, HubDatabase, Inspection, METADATA_NAME, PostgresBackup, RestoreOptions,
    SUMS_NAME,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use uuid::Uuid;

const PASSWORD: &str = "pg-pass-51c2";
const DUMP: &str = "archive bytes";
const EPOCH: Uuid = Uuid::from_u128(0x5eed);
const DAEMON_RUNS: &str = "Stop the daemon first: gobby stop";
const LIST: &str = "exec -i gobby-postgres-test-1 pg_restore --list";
const RESTORE: &str = "exec -i -e PGOPTIONS=-c event_triggers=off gobby-postgres-test-1 \
                       pg_restore --no-owner -U gobby_test -d gobby_test";
const NO_STACK: &str = "GOBBY_HUB_REHEARSAL_PROFILE must name the dedicated rehearsal stack: \
                        this test drops and recreates its database";

/// A Gobby home whose bootstrap file names the protected test database, and its docker.
struct Machine {
    _root: TempDir,
    /// The root without symbolic links, which `file_digest` refuses.
    at: PathBuf,
    backup: PostgresBackup,
}

impl Machine {
    fn new() -> Self {
        Self::with_steps("cat > /dev/null", "")
    }

    /// `list` and `restore` are shell steps of the two `pg_restore` calls.
    fn with_steps(list: &str, restore: &str) -> Self {
        let root = tempfile::tempdir().expect("root");
        let at = root.path().canonicalize().expect("root");
        let (home, bin) = (at.join("home"), at.join("bin"));
        fs::create_dir(&home).expect("home");
        fs::create_dir(&bin).expect("bin");
        let bootstrap = home.join("bootstrap.yaml");
        fs::write(
            &bootstrap,
            format!(
                "files_home: /srv/files\ndatabase_url: \
                 postgresql://gobby_test:{PASSWORD}@127.0.0.1:60892/gobby_test\n"
            ),
        )
        .expect("bootstrap");
        fs::set_permissions(&bootstrap, fs::Permissions::from_mode(0o600)).expect("mode");
        let docker = bin.join("docker");
        fs::write(
            &docker,
            format!(
                "#!/bin/sh\n\
                 cd '{}'\n\
                 echo \"$@\" >> calls\n\
                 case \"$*\" in\n\
                 *pg_dump*) ls -lnd out out/{DUMP_NAME} > modes; printf '%s' '{DUMP}' ;;\n\
                 *--list*) {list} ;;\n\
                 *) cat > restored; {restore} ;;\n\
                 esac\n",
                at.display()
            ),
        )
        .expect("docker");
        fs::set_permissions(&docker, fs::Permissions::from_mode(0o755)).expect("mode");
        let environment = ProviderEnvironment::from([
            (
                "PATH".into(),
                format!("{}:/usr/bin:/bin", bin.display()).into(),
            ),
            ("GOBBY_TEST_PROTECT".into(), "1".into()),
            ("GOBBY_TEST_ALLOW_DOCKER".into(), "1".into()),
        ]);
        Self {
            backup: PostgresBackup::new(home, environment),
            _root: root,
            at,
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.at.join(name)
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.path(name)).unwrap_or_default()
    }

    fn calls(&self) -> Vec<String> {
        self.read("calls").lines().map(str::to_owned).collect()
    }

    fn pid_file(&self) -> PathBuf {
        self.backup.home.join("gobby.pid")
    }

    /// A sound backup directory, as Python and this crate write it.
    fn sound_backup(&self) -> PathBuf {
        let directory = self.path("backup");
        fs::create_dir(&directory).expect("backup");
        fs::write(directory.join(DUMP_NAME), DUMP).expect("dump");
        write_metadata(&directory, &json!({"dump_sha256": digest(&directory)}));
        fs::write(
            directory.join(SUMS_NAME),
            format!("{}  {DUMP_NAME}\n", digest(&directory)),
        )
        .expect("sums");
        directory
    }

    async fn restore(&self, database: &Recorder, source: &Path) -> Result<bool, String> {
        let options = RestoreOptions {
            clean: true,
            allow_unverified: false,
        };
        self.backup
            .restore(database, source, options, &CancelSignal::new())
            .await
            .map(|restored| restored.sha256_verified)
    }
}

fn write_metadata(directory: &Path, metadata: &Value) {
    fs::write(directory.join(METADATA_NAME), metadata.to_string()).expect("metadata");
}

fn digest(directory: &Path) -> String {
    file_digest(&directory.join(DUMP_NAME)).expect("digest").0
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).expect("metadata").permissions().mode() & 0o7777
}

/// Records each database step, and whether a daemon could have started during it.
struct Recorder {
    pid_file: PathBuf,
    events: Mutex<Vec<&'static str>>,
}

impl Recorder {
    fn new(machine: &Machine) -> Self {
        Self {
            pid_file: machine.pid_file(),
            events: Mutex::default(),
        }
    }

    fn record(&self, step: &'static str) {
        let mut events = self.events.lock().expect("events");
        events.push(step);
        if a_daemon_can_start(&self.pid_file) {
            events.push("a daemon can start");
        }
    }

    fn events(&self) -> Vec<&'static str> {
        self.events.lock().expect("events").clone()
    }
}

fn a_daemon_can_start(pid_file: &Path) -> bool {
    claim_pid_file(pid_file, Role::Daemon)
        .expect("the daemon's lock")
        .is_some()
}

impl Database for Recorder {
    async fn inspect(&self, database_url: &str) -> Result<Inspection, String> {
        assert!(database_url.contains(PASSWORD), "the whole address");
        self.record("inspect");
        Ok(Inspection {
            server_version: "18.1".into(),
            pg_search: true,
            pgaudit: true,
            pgcrypto: true,
        })
    }

    async fn reset(&self, _database_url: &str) -> Result<(), String> {
        self.record("reset");
        Ok(())
    }

    async fn release_restored_epoch(&self, _database_url: &str) -> Result<Option<Uuid>, String> {
        self.record("release");
        Ok(Some(EPOCH))
    }
}

#[test]
fn only_named_targets_resolve() {
    // Text only: nothing connects to any of these addresses.
    let url = |user: &str, host: &str, port: &str, database: &str| {
        format!("postgresql://{user}:{PASSWORD}@{host}:{port}/{database}")
    };
    for host in ["localhost", "127.0.0.1", "[::1]"] {
        assert_eq!(
            container(&url("gobby", host, "60891", "gobby"), None, false).as_deref(),
            Ok("gobby-postgres"),
            "{host}"
        );
        assert_eq!(
            container(&url("gobby_test", host, "60892", "gobby_test"), None, true).as_deref(),
            Ok("gobby-postgres-test-1"),
            "{host}"
        );
    }
    assert_eq!(
        container(
            &url("gobby_test", "127.0.0.1", "60892", "gobby_test"),
            None,
            false
        ),
        Err("The managed gobby_test PostgreSQL target requires GOBBY_TEST_PROTECT=1".into())
    );

    let service = |digit: &str, role: &str, port: u16| {
        json!({
            "name": format!("gobby-rehearsal-{role}"), "container_id": digit.repeat(64),
            "port": port, "volume": format!("gobby-rehearsal-{role}-data"),
        })
    };
    let rehearsal: RehearsalProfile = serde_json::from_value(json!({
        "version": 1, "run_id": "ecb7b773-3c92-4ecb-8d88-ac557347a989", "owner_uid": 501,
        "gobby_home": "/srv/rehearsal", "postgres_system_identifier": "987654321",
        "qdrant_url": "http://127.0.0.1:6339", "falkordb_url": "redis://127.0.0.1:16390",
        "services": {
            "postgres": service("1", "postgres", 60901),
            "qdrant": service("2", "qdrant", 6339),
            "falkordb": service("3", "falkordb", 16390),
        },
    }))
    .expect("profile");
    // The loader has checked the profile against its database, so its container answers.
    assert_eq!(
        container(
            &url("gobby_test", "127.0.0.1", "60901", "gobby_test"),
            Some(&rehearsal),
            true
        ),
        Ok("1".repeat(64))
    );

    let refused = [
        url("gobby", "127.0.0.1", "60891", "gobby_test"),
        url("gobby_test", "127.0.0.1", "60891", "gobby"),
        url("gobby", "127.0.0.1", "60892", "gobby_test"),
        url("gobby_test", "127.0.0.1", "60892", "gobby"),
        url("gobby_test", "127.0.0.1", "60893", "gobby_test"),
        url("gobby_test", "127.0.0.1", "60901", "gobby_test"),
        url("gobby", "db.example.com", "60891", "gobby"),
        url("gobby", "127.0.0.1", "99999", "gobby"),
        format!("postgresql://gobby:{PASSWORD}@127.0.0.1/gobby"),
        // A second host, or an address in the query, would lead the driver elsewhere.
        format!("postgresql://gobby:{PASSWORD}@127.0.0.1:60891,db.example.com:60891/gobby"),
        format!(
            "{}?hostaddr=192.0.2.1",
            url("gobby", "127.0.0.1", "60891", "gobby")
        ),
        format!(
            "{}?host=db.example.com",
            url("gobby", "127.0.0.1", "60891", "gobby")
        ),
        format!(
            "{}?dbname=other",
            url("gobby", "127.0.0.1", "60891", "gobby")
        ),
        format!("not a url {PASSWORD}"),
        String::new(),
    ];
    for address in refused {
        let refusal = container(&address, None, true).expect_err("an unnamed target");
        assert!(
            refusal.starts_with(
                "PostgreSQL backup and restore require the Gobby-managed production database or \
                 protected gobby_test database; got host="
            ),
            "{refusal}"
        );
        assert!(!refusal.contains(PASSWORD), "{refusal}");
    }

    // The whole text, from Python's recording.
    for name in [
        "cli_v1a_postgres_backup_refused",
        "cli_v1a_postgres_restore_unverified",
    ] {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/contracts/v3")
            .join(format!("{name}.json"));
        let golden: Value =
            serde_json::from_slice(&fs::read(path).expect("golden")).expect("golden");
        let expected = golden["response"]["stderr"]
            .as_str()
            .expect("stderr")
            .replace("@run:hub_user@", "gobby_test")
            .replace("@run:database@", "gobby_run_7");
        let refusal = container(
            &url("gobby_test", "127.0.0.1", "60892", "gobby_run_7"),
            None,
            true,
        )
        .expect_err("a run's own database");
        assert_eq!(format!("Error: {refusal}\n"), expected, "{name}");
    }
}

#[tokio::test]
async fn a_changed_dump_resets_nothing() {
    type Change = fn(&Path);
    let changes: [(&str, Change); 5] = [
        ("PostgreSQL dump checksum mismatch: expected ", |backup| {
            fs::write(backup.join(DUMP_NAME), "other bytes").expect("dump");
        }),
        (
            "PostgreSQL backup metadata and SHA256SUMS disagree",
            |backup| write_metadata(backup, &json!({"dump_sha256": "0".repeat(64)})),
        ),
        ("Invalid PostgreSQL backup metadata: ", |backup| {
            write_metadata(backup, &json!(["dump_sha256"]));
        }),
        (
            "PostgreSQL dump is missing trusted checksum sidecar metadata. ",
            |backup| {
                fs::remove_file(backup.join(METADATA_NAME)).expect("metadata");
                fs::remove_file(backup.join(SUMS_NAME)).expect("sums");
            },
        ),
        ("PostgreSQL dump not found: ", |backup| {
            fs::remove_file(backup.join(DUMP_NAME)).expect("dump");
        }),
    ];
    for (expected, change) in changes {
        let machine = Machine::new();
        let database = Recorder::new(&machine);
        let backup = machine.sound_backup();
        change(&backup);
        let refusal = machine
            .restore(&database, &backup)
            .await
            .expect_err(expected);
        assert!(refusal.starts_with(expected), "{refusal}");
        assert!(database.events().is_empty(), "{expected}");
        assert!(machine.calls().is_empty(), "{expected}");
    }

    // An archive that pg_restore cannot read is refused before the reset too.
    let machine = Machine::with_steps("cat > /dev/null; echo 'not an archive' >&2; exit 1", "");
    let database = Recorder::new(&machine);
    let refusal = machine
        .restore(&database, &machine.sound_backup())
        .await
        .expect_err("an unreadable archive");
    assert_eq!(refusal, "Docker pg_restore --list failed: not an archive");
    assert!(database.events().is_empty());
    assert_eq!(machine.calls(), [LIST]);

    // The bytes that were checked are the bytes that are restored, whatever happens to the path.
    let machine = Machine::with_steps(
        "cat > /dev/null; echo swapped > other; mv other backup/gobby.dump",
        "",
    );
    let database = Recorder::new(&machine);
    let backup = machine.sound_backup();
    assert_eq!(machine.restore(&database, &backup).await, Ok(true));
    assert_eq!(machine.read("restored"), DUMP);
    assert_eq!(machine.calls(), [LIST, RESTORE]);
    assert_eq!(database.events(), ["reset", "release", "inspect"]);
}

#[tokio::test]
async fn an_unverified_dump_needs_the_option() {
    let machine = Machine::new();
    let database = Recorder::new(&machine);
    let backup = machine.sound_backup();
    fs::remove_file(backup.join(METADATA_NAME)).expect("metadata");
    fs::remove_file(backup.join(SUMS_NAME)).expect("sums");
    let options = RestoreOptions {
        clean: false,
        allow_unverified: true,
    };
    let restored = machine
        .backup
        .restore(
            &database,
            &backup.join(DUMP_NAME),
            options,
            &CancelSignal::new(),
        )
        .await
        .expect("restore");
    assert!(!restored.sha256_verified);
    assert_eq!(restored.dump_sha256, digest(&backup));
    assert_eq!(restored.released_epoch, Some(EPOCH));
    // Without `clean` the database stays.
    assert_eq!(database.events(), ["release", "inspect"]);
    assert_eq!(machine.calls(), [LIST, RESTORE]);
}

#[tokio::test]
async fn no_daemon_starts_during_a_restore() {
    // pg_restore waits until the test has tried to start a daemon beside it.
    let machine = Machine::with_steps(
        "cat > /dev/null",
        ": > started; while [ ! -e go ]; do sleep 0.02; done",
    );
    let database = Recorder::new(&machine);
    let backup = machine.sound_backup();
    let beside = async {
        let limit = Instant::now() + Duration::from_secs(10);
        while !machine.path("started").exists() && Instant::now() < limit {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let started = machine.path("started").exists();
        let can_start = a_daemon_can_start(&machine.pid_file());
        fs::write(machine.path("go"), "").expect("go");
        (started, can_start)
    };
    let (restored, (started, can_start)) =
        tokio::join!(machine.restore(&database, &backup), beside);
    assert_eq!(restored, Ok(true));
    assert!(started, "pg_restore ran");
    assert!(!can_start, "a daemon could start during pg_restore");
    // The recorder adds an entry when a daemon could start during a step. The release is the
    // last write.
    assert_eq!(database.events()[..2], ["reset", "release"]);
    assert!(
        a_daemon_can_start(&machine.pid_file()),
        "the claim outlived the restore"
    );

    // And while a daemon runs, neither command begins.
    let machine = Machine::new();
    let database = Recorder::new(&machine);
    let backup = machine.sound_backup();
    let daemon = claim_pid_file(&machine.pid_file(), Role::Daemon)
        .expect("claim")
        .expect("no other daemon");
    assert_eq!(
        machine.restore(&database, &backup).await,
        Err(DAEMON_RUNS.into())
    );
    let output = machine.path("out");
    let refused = machine
        .backup
        .backup(&database, Some(&output), &CancelSignal::new())
        .await;
    assert_eq!(refused.expect_err("a daemon runs"), DAEMON_RUNS);
    drop(daemon);
    assert!(!output.exists());
    assert!(machine.calls().is_empty());
    assert!(database.events().is_empty());
}

#[tokio::test]
async fn dumps_are_created_private() {
    let machine = Machine::new();
    let database = Recorder::new(&machine);
    let output = machine.path("out");
    // Nothing but the code itself keeps the files private.
    let before = rustix::process::umask(rustix::fs::Mode::empty());
    let result = machine
        .backup
        .backup(&database, Some(&output), &CancelSignal::new())
        .await;
    rustix::process::umask(before);
    result.expect("backup");

    // As pg_dump saw them, before it wrote its first byte.
    let modes = machine.read("modes");
    let modes: Vec<&str> = modes.lines().filter_map(|line| line.get(..10)).collect();
    assert_eq!(modes, ["drwx------", "-rw-------"]);
    assert_eq!(mode(&output), 0o700);
    for name in [DUMP_NAME, METADATA_NAME, SUMS_NAME] {
        assert_eq!(mode(&output.join(name)), 0o600, "{name}");
    }
}

#[tokio::test]
async fn the_backup_files_match_python() {
    let machine = Machine::new();
    let database = Recorder::new(&machine);
    let output = machine.path("out");
    let cancel = CancelSignal::new();
    let backup = machine
        .backup
        .backup(&database, Some(&output), &cancel)
        .await
        .expect("backup");
    assert_eq!(backup.directory, output);
    assert_eq!(backup.dump_sha256, digest(&output));
    assert_eq!(machine.read("out/gobby.dump"), DUMP);
    assert_eq!(
        machine.calls(),
        [
            "exec gobby-postgres-test-1 pg_dump -U gobby_test -d gobby_test -Fc --no-owner",
            LIST
        ]
    );

    let text = machine.read("out/metadata.json");
    let metadata: Value = serde_json::from_str(&text).expect("metadata");
    let keys: Vec<&String> = metadata.as_object().expect("an object").keys().collect();
    assert_eq!(
        keys,
        [
            "created_at",
            "database_name",
            "dump_file",
            "dump_format",
            "dump_sha256",
            "format_version",
            "gobby_version",
            "pg_search_present",
            "pgaudit_present",
            "pgcrypto_present",
            "source_dsn_redacted",
            "source_postgres_version",
        ]
    );
    assert!(text.starts_with("{\n  \"created_at\": ") && text.ends_with("\n}\n"));
    assert_eq!(metadata["dump_sha256"], backup.dump_sha256);
    assert_eq!(metadata["database_name"], "gobby_test");
    assert_eq!(metadata["format_version"], 1);
    assert_eq!(metadata["source_postgres_version"], "18.1");
    assert!(!text.contains(PASSWORD));
    let (metadata_digest, _) = file_digest(&output.join(METADATA_NAME)).expect("digest");
    assert_eq!(
        machine.read("out/SHA256SUMS"),
        format!(
            "{}  {DUMP_NAME}\n{metadata_digest}  {METADATA_NAME}\n",
            backup.dump_sha256
        )
    );

    // A directory with anything in it is left alone.
    let again = machine
        .backup
        .backup(&database, Some(&output), &cancel)
        .await;
    assert_eq!(
        again.expect_err("a directory in use"),
        format!("Backup directory is not empty: {}", output.display())
    );
    assert_eq!(machine.calls().len(), 2);
}

async fn connect(database_url: &str) -> tokio_postgres::Client {
    let (client, connection) = tokio_postgres::connect(database_url, tokio_postgres::NoTls)
        .await
        .expect("the rehearsal database");
    tokio::spawn(connection);
    client
}

/// The number of relations, and the rows of the fixture table.
async fn contents(database_url: &str) -> (i64, Vec<(i32, String)>) {
    let client = connect(database_url).await;
    let relations = client
        .query_one(
            "SELECT count(*) FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname NOT LIKE 'pg\\_%' AND n.nspname <> 'information_schema'",
            &[],
        )
        .await
        .expect("relations")
        .get(0);
    let rows = client
        .query("SELECT id, note FROM backup_fixture ORDER BY id", &[])
        .await
        .expect("rows")
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
    (relations, rows)
}

#[tokio::test]
#[ignore = "drops and recreates a database: select it by name, on the dedicated rehearsal stack"]
async fn a_backup_restores_with_equal_probes() {
    let path = std::env::var_os(PROFILE_ENV)
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .expect(NO_STACK);
    let profile: RehearsalProfile =
        serde_json::from_slice(&fs::read(&path).expect(NO_STACK)).expect(NO_STACK);
    let home = path.parent().expect(NO_STACK).to_path_buf();
    let backup = PostgresBackup::new(home, std::env::vars_os().collect());

    // Before any change: the product's own check has proved the containers, their volumes and
    // the system identifier of this address, and the address is the profile's.
    let target = backup.target().await.expect("the rehearsal target");
    let postgres = &profile.services["postgres"];
    assert_eq!(target.container, postgres.container_id, "{NO_STACK}");
    let config: tokio_postgres::Config = target.database_url.parse().expect("an address");
    assert_eq!(config.get_ports(), [postgres.port], "{NO_STACK}");
    assert_eq!(config.get_dbname(), Some("gobby_test"), "{NO_STACK}");

    connect(&target.database_url)
        .await
        .batch_execute(
            "DROP TABLE IF EXISTS added_later, backup_fixture; \
             CREATE TABLE backup_fixture (id integer PRIMARY KEY, note text NOT NULL); \
             INSERT INTO backup_fixture VALUES (1, 'first'), (2, 'zweite'), (3, '')",
        )
        .await
        .expect("fixture rows");
    let probes = HubDatabase
        .inspect(&target.database_url)
        .await
        .expect("probes");
    let before = contents(&target.database_url).await;
    assert_eq!(before.1.len(), 3);

    let root = tempfile::tempdir().expect("root");
    let output = root.path().canonicalize().expect("root").join("out");
    let cancel = CancelSignal::new();
    let written = backup
        .backup(&HubDatabase, Some(&output), &cancel)
        .await
        .expect("backup");
    connect(&target.database_url)
        .await
        .batch_execute("DELETE FROM backup_fixture WHERE id > 1; CREATE TABLE added_later (id int)")
        .await
        .expect("later changes");
    assert_ne!(contents(&target.database_url).await, before);

    let options = RestoreOptions {
        clean: true,
        allow_unverified: false,
    };
    let restored = backup
        .restore(&HubDatabase, &output, options, &cancel)
        .await
        .expect("restore");
    assert!(restored.sha256_verified);
    assert_eq!(restored.dump_sha256, written.dump_sha256);
    assert_eq!(restored.inspection, probes);
    assert_eq!(contents(&target.database_url).await, before);
}
