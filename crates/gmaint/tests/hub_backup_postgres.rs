//! The hub backup's PostgreSQL capture.
//!
//! `docker` is a script in the test's own directory, so no test reaches a container. Tests that
//! read a database use their own one on the isolated test hub, and fail without it.
#![cfg(unix)]

use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use gobby_core::child::{CancelSignal, ProviderEnvironment};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_maintenance::hub_backup::globals::replay;
use gobby_maintenance::hub_backup::integrity::{create_staging_directory, file_digest};
use gobby_maintenance::hub_backup::manifest::ArtifactRecord;
use gobby_maintenance::hub_backup::postgres::{
    Captured, DUMP_PATH, GLOBALS_PATH, archive_allow_audit_logs, capture,
    drain_restored_principals, inventory,
};
use gobby_maintenance::postgres_backup::PostgresBackup;
use gobby_maintenance::postgres_backup::target::Target;
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio_postgres::{Client, Config, NoTls};
use uuid::Uuid;

const CONTAINER: &str = "gobby-postgres-test-1";
const DUMP: &str = "archive bytes";
const PRINT_DUMP: &str = "printf 'archive bytes'";
const PRINT_GLOBALS: &str = "echo 'CREATE ROLE gobby;'";
const LIST: &str = "cat > listed";
const AUDIT_LOG: &str = "rule-allow-audit.jsonl";
/// Part of every password in a globals script here.
const VERIFIER: &str = "c3RvcmVkLXZlcmlmaWVy";

/// A Gobby home, a staging directory and the only `docker` that the capture can find.
struct Machine {
    _root: TempDir,
    at: PathBuf,
    staging: PathBuf,
    runner: PostgresBackup,
}

impl Machine {
    /// Each argument is the shell code of one client.
    fn new(dump: &str, globals: &str, list: &str, psql: &str) -> Self {
        let root = tempfile::tempdir().expect("root");
        let at = root.path().canonicalize().expect("root");
        let (home, bin) = (at.join("home"), at.join("bin"));
        fs::create_dir(&home).expect("home");
        fs::create_dir(&bin).expect("bin");
        let docker = bin.join("docker");
        fs::write(
            &docker,
            format!(
                "#!/bin/sh\n\
                 cd '{}'\n\
                 echo \"$@\" >> calls\n\
                 case \"$*\" in\n\
                 *' pg_dumpall '*) {globals} ;;\n\
                 *' pg_dump '*) {dump} ;;\n\
                 *' pg_restore '*) {list} ;;\n\
                 *' psql '*) cat > replayed; {psql} ;;\n\
                 *) exit 64 ;;\n\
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
            staging: create_staging_directory(&at.join("backup")).expect("staging"),
            runner: PostgresBackup::new(home, environment),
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

    async fn capture(&self, database_url: &str) -> Result<Captured, String> {
        capture(
            &self.runner,
            &target(database_url),
            &self.staging,
            &CancelSignal::new(),
        )
        .await
    }

    /// Waits until a client has made the file `started`.
    async fn started(&self) -> bool {
        let limit = Instant::now() + Duration::from_secs(10);
        while !self.path("started").exists() && Instant::now() < limit {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        self.path("started").exists()
    }
}

fn target(database_url: &str) -> Target {
    Target {
        database_url: database_url.into(),
        container: CONTAINER.into(),
    }
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).expect("metadata").permissions().mode() & 0o7777
}

fn record(name: &str, root: &Path, path: &str) -> ArtifactRecord {
    let (sha256, size_bytes) = file_digest(&root.join(path)).expect("digest");
    ArtifactRecord {
        name: name.into(),
        path: path.into(),
        sha256,
        size_bytes,
    }
}

/// A migrated database of this test on the isolated hub.
/// Always `Some`: a missing or refused hub panics.
async fn run_database() -> Option<RunDatabase> {
    // The migration uses the blocking client, which cannot run on the test's runtime.
    tokio::task::spawn_blocking(|| {
        let url = database_url_for_tests().unwrap_or_else(|error| panic!("{error}"));
        let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
            .expect("DATABASE_URL names the isolated test hub");
        let schema = schema_identity();
        let database = start_migrated_run_database(
            &guard,
            schema.runner_protocol_version,
            &schema.root_hash,
            |url| {
                let mut client = connect_readwrite_without_grant(url)?;
                SchemaRunner::new(&mut client, "public")?.apply()?;
                Ok(())
            },
        );
        Some(database.expect("run database"))
    })
    .await
    .expect("run database")
}

async fn connect(config: &Config) -> Result<Client, tokio_postgres::Error> {
    let (client, connection) = config.connect(NoTls).await?;
    tokio::spawn(connection);
    Ok(client)
}

async fn admin(database: &RunDatabase) -> Client {
    let config = database.url().parse().expect("run database URL");
    connect(&config).await.expect("run database")
}

/// Runs Python's own functions; `stores` is the module that holds them.
async fn python(code: &str, file: &Path, database_url: &str) -> Vec<u8> {
    let code = format!(
        "import json, os, sys\n\
         from pathlib import Path\n\
         from gobby.cli.hub_backup import _stores as stores\n\
         {code}"
    );
    let output = tokio::process::Command::new("uv")
        .args(["run", "--no-sync", "--offline", "python", "-I", "-c", &code])
        .arg(file)
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
        .env("GOBBY_TEST_PROTECT", "1")
        .env("CAPTURE_DATABASE_URL", database_url)
        .env_remove("DATABASE_URL")
        .env_remove("GOBBY_SCHEMA_TEST_DATABASE_URL")
        .env_remove("GOBBY_HUB_REHEARSAL_PROFILE")
        .output()
        .await
        .expect("uv");
    assert!(
        output.status.success(),
        "Python failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

/// An agent run with a login of its own.
struct Seat {
    run: Uuid,
    role: String,
    password: String,
}

impl Seat {
    async fn issue(client: &Client) -> Self {
        let [owner, machine, project, session, run] = [(); 5].map(|()| Uuid::new_v4());
        let password = Uuid::new_v4().to_string();
        for (statement, values) in [
            (
                "INSERT INTO users (id, email, name, password_hash) \
                 VALUES ($1, $1::uuid::text || '@capture.test', 'capture', 'unused')",
                vec![owner],
            ),
            (
                "INSERT INTO machines (id, owner_user_id) VALUES ($1, $2)",
                vec![machine, owner],
            ),
            (
                "INSERT INTO projects (id, name) VALUES ($1, $1::uuid::text)",
                vec![project],
            ),
            (
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id) \
                 VALUES ($1, $1::uuid::text, $2, 'capture-test', $3)",
                vec![session, machine, project],
            ),
            (
                "INSERT INTO agent_runs (id, parent_session_id, machine_id, provider, prompt) \
                 VALUES ($1, $2, $3, 'capture-test', 'capture test')",
                vec![run, session, machine],
            ),
            (
                "UPDATE sessions SET agent_run_id = $1 WHERE id = $2",
                vec![run, session],
            ),
        ] {
            let values: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> =
                values.iter().map(|value| value as _).collect();
            client.execute(statement, &values).await.expect(statement);
        }
        let issued = client
            .query_one(
                "SELECT role_name::text FROM gobby_agent_auth.issue_principal( \
                     $1, 'agent_run', $2, $3, $4, \
                     clock_timestamp() + INTERVAL '10 minutes', $5)",
                &[&run, &session, &run, &machine, &password],
            )
            .await
            .expect("issue a principal");
        Self {
            run,
            role: issued.get(0),
            password,
        }
    }

    async fn end(&self, client: &Client, status: &str) {
        client
            .execute(
                "UPDATE agent_runs SET status = $2, completed_at = now() WHERE id = $1",
                &[&self.run, &status],
            )
            .await
            .expect("end the run");
    }

    async fn can_log_in(&self, database: &RunDatabase) -> bool {
        let mut config: Config = database.url().parse().expect("run database URL");
        config.user(&self.role).password(&self.password);
        connect(&config).await.is_ok()
    }
}

async fn role_exists(client: &Client, role: &str) -> bool {
    client
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = $1::text)",
            &[&role],
        )
        .await
        .expect("roles")
        .get(0)
}

#[tokio::test]
async fn capture_matches_the_seeded_hub() {
    let Some(database) = run_database().await else {
        return;
    };
    let client = admin(&database).await;
    let marker = Uuid::new_v4().simple().to_string();
    let (stable, managed) = (format!("stable_{marker}"), format!("gobby_mnt_{marker}_1"));
    client
        .batch_execute(&format!(
            "CREATE TABLE \"Odd \"\"name\"\"; table\" (id integer PRIMARY KEY);\n\
             INSERT INTO \"Odd \"\"name\"\"; table\" SELECT generate_series(1, 3);\n\
             CREATE VIEW odd_view AS SELECT id FROM \"Odd \"\"name\"\"; table\";\n\
             CREATE ROLE {stable} NOLOGIN;\n\
             CREATE ROLE {managed} NOLOGIN;"
        ))
        .await
        .expect("seed");

    let machine = Machine::new(PRINT_DUMP, PRINT_GLOBALS, LIST, "");
    let read = inventory(database.url()).await;
    let expected = python(
        "url = os.environ['CAPTURE_DATABASE_URL']\n\
         identity, head = stores.collect_postgres_identity(url)\n\
         names = ('pg_system_identifier', 'database_name', 'database_oid')\n\
         print(json.dumps({\n\
         'identity': {name: getattr(identity, name) for name in names},\n\
         'schema_head': head,\n\
         'row_counts': stores.collect_row_count_probes(url),\n\
         'object_counts': stores.collect_schema_object_counts(url),\n\
         'roles': stores.collect_source_roles(url),\n\
         'version': stores._server_version(url),\n\
         }))",
        &machine.at,
        database.url(),
    )
    .await;
    // Roles belong to the whole cluster, so they are dropped before the assertions.
    client
        .batch_execute(&format!("DROP ROLE {stable}; DROP ROLE {managed};"))
        .await
        .expect("drop the roles");

    let mut expected: Value = serde_json::from_slice(&expected).expect("Python's inventory");
    let version = expected["version"].take();
    let read = read.expect("inventory");
    assert_eq!(read.row_counts.get("Odd \"name\"; table"), Some(&3));
    let mut read = serde_json::to_value(read).expect("inventory");
    // Other tests on this hub can add and drop roles between the two reads.
    for side in [&mut expected, &mut read] {
        let roles = side["roles"].as_array_mut().expect("roles");
        roles.retain(|role| role.to_string().contains(&marker));
    }
    assert_eq!(
        read["roles"],
        json!([{"rolname": stable, "rolsuper": false, "rolcanlogin": false}])
    );
    for part in [
        "identity",
        "schema_head",
        "row_counts",
        "object_counts",
        "roles",
    ] {
        assert_eq!(read[part], expected[part], "{part}");
    }

    let captured = machine.capture(database.url()).await.expect("capture");
    assert_eq!(
        captured.artifacts,
        [
            record("postgres-dump", &machine.staging, DUMP_PATH),
            record("postgres-globals", &machine.staging, GLOBALS_PATH),
        ]
    );
    assert_eq!(
        Value::Object(captured.details),
        json!({"postgres_version": version, "archive_list_checked": true})
    );
    let dump = fs::read_to_string(machine.staging.join(DUMP_PATH)).expect("dump");
    assert_eq!(dump, DUMP);
    assert_eq!(machine.read("listed"), DUMP, "the archive that was checked");
    let name = database.name().expect("run database name");
    assert_eq!(
        machine.calls(),
        [
            format!("exec {CONTAINER} pg_dump -U gobby_test -d {name} -Fc"),
            format!("exec {CONTAINER} pg_dumpall -U gobby_test --globals-only --no-role-passwords"),
            format!("exec -i {CONTAINER} pg_restore --list"),
        ]
    );

    client
        .batch_execute("DELETE FROM schema_migrations")
        .await
        .expect("forget the migrations");
    assert_eq!(
        inventory(database.url()).await.expect_err("no version"),
        "schema_migrations has no applied version; refusing to back up an unmigrated database"
    );
}

#[tokio::test]
async fn globals_carry_no_credential() {
    let Some(database) = run_database().await else {
        return;
    };
    let role = "gobby_agent_0123456789abcdef0123456789abcdef_1";
    // What a pg_dumpall that ignores --no-role-passwords would print.
    let script = format!(
        "SET standard_conforming_strings = on;\n\
         CREATE ROLE gobby;\n\
         ALTER ROLE gobby WITH SUPERUSER LOGIN PASSWORD 'SCRAM-SHA-256$4096:{VERIFIER}';\n\
         CREATE ROLE {role};\n\
         ALTER ROLE {role} WITH LOGIN PASSWORD 'SCRAM-SHA-256$4096:{VERIFIER}';\n\
         COMMENT ON ROLE {role} IS 'first;\nsecond';\n\
         GRANT gobby_gcode_capability TO {role} GRANTED BY gobby_agent_issuer;\n\
         CREATE ROLE gobby_ix_abcd1234_12345678_12345678_1;\n\
         CREATE ROLE \"gobby_mnt_0123456789abcdef0123456789abcdef_2\";\n\
         -- {role}; in a comment\n\
         /* {role};\non two lines */\n\
         COMMENT ON ROLE gobby IS '{role} remains live';\n\
         COMMENT ON ROLE gobby IS E'it\\'s {role};';\n\
         CREATE ROLE \"{role}\"\"\";\n\
         ALTER ROLE \"Ops PASSWORD 'x'\" WITH LOGIN PASSWORD 'it''s; {VERIFIER}' \
         VALID UNTIL '2099-01-01 00:00:00+00';\n\
         GRANT stable_capability TO gobby;\n"
    );
    // `named` lists the globals files that exist while the unfiltered script is written.
    let machine = Machine::new(
        PRINT_DUMP,
        "find . -name '*globals*' > named; cat script.sql",
        LIST,
        "",
    );
    let source = machine.path("script.sql");
    fs::write(&source, &script).expect("script");
    let expected = python(
        "script = Path(sys.argv[1]).read_bytes()\n\
         filtered = stores._without_role_passwords(stores._without_managed_roles(script))\n\
         sys.stdout.buffer.write(filtered)",
        &source,
        "",
    )
    .await;
    let expected = String::from_utf8(expected).expect("Python's script");
    assert!(expected.contains("GRANT stable_capability TO gobby;"));

    machine.capture(database.url()).await.expect("capture");
    let globals = fs::read_to_string(machine.staging.join(GLOBALS_PATH)).expect("globals");
    assert_eq!(globals, expected);
    assert!(!globals.contains(VERIFIER));
    assert!(!globals.contains(&format!("CREATE ROLE {role};")));

    assert_eq!(machine.read("named"), "", "an unfiltered script had a name");
    let files: BTreeSet<_> = fs::read_dir(machine.staging.join("postgres"))
        .expect("postgres")
        .map(|entry| entry.expect("entry").file_name())
        .collect();
    assert_eq!(
        files,
        BTreeSet::from(["globals.sql".into(), "gobby.dump".into()])
    );
}

#[tokio::test]
async fn run_credentials_are_not_archived() {
    let Some(database) = run_database().await else {
        return;
    };
    let client = admin(&database).await;
    let live = Seat::issue(&client).await;
    let mut ended = Vec::new();
    for status in ["success", "error", "timeout", "cancelled"] {
        let seat = Seat::issue(&client).await;
        assert!(seat.can_log_in(&database).await, "{status}: before");
        seat.end(&client, status).await;
        ended.push(seat);
    }

    // pg_dump reports that it runs, then waits for the test to look around.
    let machine = Machine::new(
        "n=0; : > started; \
         while [ ! -e go ] && [ $n -lt 500 ]; do n=$((n+1)); sleep 0.02; done; \
         printf 'archive bytes'",
        PRINT_GLOBALS,
        LIST,
        "",
    );
    let look = async {
        if !machine.started().await {
            return None;
        }
        let mut left = Vec::new();
        for seat in &ended {
            if role_exists(&client, &seat.role).await {
                left.push(&seat.role);
            }
        }
        let live_works = live.can_log_in(&database).await;
        fs::write(machine.path("go"), "").expect("go");
        Some((left, live_works))
    };
    let (captured, seen) = tokio::join!(machine.capture(database.url()), look);
    captured.expect("capture");
    let (left, live_works) = seen.expect("pg_dump ran");
    assert!(left.is_empty(), "ended logins during the dump: {left:?}");
    assert!(live_works, "the live seat lost its login");
    assert!(live.can_log_in(&database).await, "after the capture");

    // A login that cannot be revoked stops the capture before any client runs. The function is
    // replaced in this test's own database.
    let stuck = Seat::issue(&client).await;
    stuck.end(&client, "cancelled").await;
    for (answer, refusal) in [
        ("-1", "Ended managed-role drain is incomplete"),
        (
            "0",
            "Hub backup aborted: an ephemeral PostgreSQL login remains after agent-role drain",
        ),
    ] {
        client
            .batch_execute(&format!(
                "CREATE OR REPLACE FUNCTION gobby_agent_auth.revoke_principal( \
                     requested_execution_id uuid, requested_generation integer DEFAULT NULL) \
                 RETURNS integer LANGUAGE sql AS 'SELECT {answer}'"
            ))
            .await
            .expect("replace revoke_principal");
        let machine = Machine::new(PRINT_DUMP, PRINT_GLOBALS, LIST, "");
        let result = machine.capture(database.url()).await;
        assert_eq!(result.expect_err(answer), refusal);
        assert!(machine.calls().is_empty(), "{answer}: a client ran");
        assert!(!machine.staging.join("postgres").exists(), "{answer}");
    }
}

#[tokio::test]
async fn no_restored_login_survives() {
    let Some(database) = run_database().await else {
        return;
    };
    let client = admin(&database).await;
    let seat = Seat::issue(&client).await;
    // No hub owns this login, so the database's own drain leaves it.
    let unowned = format!("gobby_mnt_{}_1", Uuid::new_v4().simple());
    client
        .batch_execute(&format!("CREATE ROLE {unowned} LOGIN"))
        .await
        .expect("an unowned login");

    let result = drain_restored_principals(database.url()).await;
    let seat_left = role_exists(&client, &seat.role).await;
    client
        .batch_execute(&format!("DROP ROLE {unowned}"))
        .await
        .expect("the unowned login is left for its operator");
    assert_eq!(
        result.expect_err("a login remains"),
        "Hub backup aborted: an ephemeral PostgreSQL login remains after agent-role drain"
    );
    assert!(!seat_left, "a restored seat kept its login");
}

#[tokio::test]
async fn artifacts_are_created_private() {
    let Some(database) = run_database().await else {
        return;
    };
    // As pg_dump sees them, before it writes its first byte.
    let machine = Machine::new(
        "ls -lnd .backup.*.tmp/postgres .backup.*.tmp/postgres/gobby.dump > modes; \
         printf 'archive bytes'",
        PRINT_GLOBALS,
        LIST,
        "",
    );
    // Nothing but the code itself keeps the files private. The umask belongs to the whole process,
    // so this test counts only under nextest, which gives every test its own.
    let before = rustix::process::umask(rustix::fs::Mode::empty());
    let result = machine.capture(database.url()).await;
    rustix::process::umask(before);
    result.expect("capture");

    let modes = machine.read("modes");
    let modes: Vec<&str> = modes.lines().filter_map(|line| line.get(..10)).collect();
    assert_eq!(modes, ["drwx------", "-rw-------"]);
    assert_eq!(mode(&machine.staging.join("postgres")), 0o700);
    for path in [DUMP_PATH, GLOBALS_PATH] {
        assert_eq!(mode(&machine.staging.join(path)), 0o600, "{path}");
    }

    // A second capture never writes over the files of the first.
    let calls = machine.calls().len();
    machine
        .capture(database.url())
        .await
        .expect_err("the artifacts exist");
    assert_eq!(machine.calls().len(), calls, "a client ran again");
    let dump = fs::read_to_string(machine.staging.join(DUMP_PATH)).expect("dump");
    assert_eq!(dump, DUMP);
}

#[tokio::test]
async fn a_failed_client_fails_the_capture() {
    let Some(database) = run_database().await else {
        return;
    };
    let fails = "echo 'no such role' >&2; exit 3";
    let hangs = "echo $$ > pid; : > started; exec sleep 30";
    for (dump, globals, list, action, cause, clients) in [
        (
            fails,
            PRINT_GLOBALS,
            LIST,
            "Docker pg_dump ",
            "no such role",
            1,
        ),
        (
            PRINT_DUMP,
            fails,
            LIST,
            "Docker pg_dumpall ",
            "no such role",
            2,
        ),
        (
            PRINT_DUMP,
            PRINT_GLOBALS,
            fails,
            "Docker pg_restore --list ",
            "no such role",
            3,
        ),
        (
            hangs,
            PRINT_GLOBALS,
            LIST,
            "Docker pg_dump ",
            "interrupted",
            1,
        ),
        (
            PRINT_DUMP,
            hangs,
            LIST,
            "Docker pg_dumpall ",
            "interrupted",
            2,
        ),
    ] {
        let machine = Machine::new(dump, globals, list, "");
        let cancel = CancelSignal::new();
        let target = target(database.url());
        let capture = capture(&machine.runner, &target, &machine.staging, &cancel);
        let result = if cause == "interrupted" {
            let stop = async {
                let started = machine.started().await;
                cancel.cancel();
                started
            };
            let (result, started) = tokio::join!(capture, stop);
            assert!(started, "{action}: never ran: {result:?}");
            let pid = machine.read("pid").trim().parse().expect("pid");
            let pid = rustix::process::Pid::from_raw(pid).expect("pid");
            assert_eq!(
                rustix::process::test_kill_process(pid),
                Err(rustix::io::Errno::SRCH),
                "{action}: the client is still there"
            );
            result
        } else {
            capture.await
        };
        let refusal = result.expect_err(action);
        assert!(refusal.starts_with(action), "{action}: {refusal}");
        assert!(refusal.ends_with(cause), "{action}: {refusal}");
        assert_eq!(machine.calls().len(), clients, "{action}");
        assert_eq!(
            machine.staging.join(GLOBALS_PATH).exists(),
            clients == 3,
            "{action}: only a finished pg_dumpall leaves a script"
        );
    }
}

#[tokio::test]
async fn capture_failures_redact_database_urls() {
    let database = run_database().await.expect("isolated capture database");
    let database_url = database.url();
    let failure = "cat diagnostic >&2; exit 3";
    let mut unredacted = Vec::new();
    for (dump, globals, action, clients) in [
        (failure, PRINT_GLOBALS, "Docker pg_dump failed:", 1),
        (PRINT_DUMP, failure, "Docker pg_dumpall ", 2),
    ] {
        let machine = Machine::new(dump, globals, LIST, "");
        fs::write(
            machine.path("diagnostic"),
            format!("could not read {database_url}: permission denied\n"),
        )
        .expect("fake Docker diagnostic");
        let refusal = machine
            .capture(database_url)
            .await
            .expect_err("capture client must fail");
        assert_eq!(machine.calls().len(), clients, "{action}");
        assert!(refusal.starts_with(action), "{action}");
        assert!(refusal.ends_with(": permission denied"), "{action}");
        if refusal.contains(database_url) || !refusal.contains("<redacted database url>") {
            unredacted.push(action);
        }
    }
    assert!(
        unredacted.is_empty(),
        "database URL visible for {unredacted:?}"
    );
}

#[tokio::test]
async fn an_untrusted_globals_script_is_refused() {
    let Some(database) = run_database().await else {
        return;
    };
    let open = "PostgreSQL globals end inside a quoted string or a comment";
    let password = "PostgreSQL globals still set a role password";
    for (script, refusal) in [
        ("CREATE ROLE gobby;\nCOMMENT ON ROLE gobby IS 'cut;\n", open),
        (
            "CREATE ROLE gobby;\nCOMMENT ON ROLE gobby IS E'cut\\';\n",
            open,
        ),
        ("CREATE ROLE gobby;\nCREATE ROLE \"cut;\n", open),
        ("CREATE ROLE gobby;\n/* cut;\n", open),
        // Not the form that pg_dumpall writes, so the filter does not find it.
        ("CREATE ROLE gobby password 'cut';\n", password),
    ] {
        let machine = Machine::new(PRINT_DUMP, "cat script.sql", LIST, "");
        let source = machine.path("script.sql");
        fs::write(&source, script).expect("script");
        let result = machine.capture(database.url()).await;
        assert_eq!(result.expect_err(script), refusal, "{script}");
        assert!(!machine.staging.join(GLOBALS_PATH).exists(), "{script}");

        // A restore refuses the same script before psql runs.
        let (digest, _) = file_digest(&source).expect("digest");
        let target = target(database.url());
        let calls = machine.calls().len();
        let result = replay(
            &machine.runner,
            &target,
            &source,
            &digest,
            &CancelSignal::new(),
        )
        .await;
        assert_eq!(result.expect_err(script), refusal, "{script}");
        assert_eq!(machine.calls().len(), calls, "{script}: psql ran");
    }
}

#[tokio::test]
async fn a_database_error_names_only_the_step() {
    let Some(database) = run_database().await else {
        return;
    };
    let config: Config = database.url().parse().expect("run database URL");
    let port = config.get_ports()[0];
    let closed = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("port");
        listener.local_addr().expect("port").port()
    };
    let name = database.name().expect("run database name");
    for (port, cause) in [
        (port, "SQLSTATE 28P01"),
        (closed, "the database did not answer"),
    ] {
        let url = format!("postgresql://gobby_test:{VERIFIER}@127.0.0.1:{port}/{name}");
        let machine = Machine::new(PRINT_DUMP, PRINT_GLOBALS, LIST, "");
        // The whole text is compared, so no address, user or password is in it.
        assert_eq!(
            inventory(&url).await.expect_err(cause),
            format!("Unable to read PostgreSQL source identity: {cause}")
        );
        let drain = format!("Unable to drain scoped PostgreSQL roles: {cause}");
        assert_eq!(
            drain_restored_principals(&url).await.expect_err(cause),
            drain
        );
        assert_eq!(machine.capture(&url).await.expect_err(cause), drain);
        assert!(machine.calls().is_empty(), "{cause}: a client ran");
    }
}

#[tokio::test]
async fn a_globals_restore_keeps_the_destination_credentials() {
    let script = format!(
        "SET standard_conforming_strings = on;\n\
         CREATE ROLE gobby;\n\
         ALTER ROLE gobby WITH SUPERUSER INHERIT LOGIN PASSWORD 'SCRAM-SHA-256$4096:{VERIFIER}';\n\
         CREATE ROLE \"Ops PASSWORD 'x'\";\n\
         ALTER ROLE \"Ops PASSWORD 'x'\" WITH LOGIN CONNECTION LIMIT 3 \
         PASSWORD 'it''s; VALID UNTIL {VERIFIER}' VALID UNTIL '2099-01-01 00:00:00+00';\n\
         ALTER ROLE gobby_runtime WITH NOLOGIN PASSWORD NULL;\n\
         ALTER ROLE legacy WITH LOGIN PASSWORD E'{VERIFIER}\\\\slash''q';\n\
         COMMENT ON ROLE gobby_runtime IS 'rotate with PASSWORD ''x'' $gobby_role_0$';\n\
         ALTER ROLE gobby SET search_path TO 'PASSWORD ''kept''';\n\
         GRANT gobby_runtime TO gobby WITH INHERIT TRUE GRANTED BY \"Ops PASSWORD 'x'\";\n\
         GRANT gobby_runtime TO legacy GRANTED BY gobby;\n"
    );
    let machine = Machine::new("exit 64", "exit 64", "exit 64", "");
    let globals = machine.path("globals.sql");
    fs::write(&globals, &script).expect("globals");
    let (digest, _) = file_digest(&globals).expect("digest");
    let expected = python(
        "script = Path(sys.argv[1]).read_bytes()\n\
         replay = stores._idempotent_global_role_creates(stores._without_role_passwords(script))\n\
         sys.stdout.buffer.write(replay)",
        &globals,
        "",
    )
    .await;
    let target = target("postgresql://gobby_test:gobby_test@127.0.0.1:60892/gobby_test");
    let cancel = CancelSignal::new();

    replay(&machine.runner, &target, &globals, &digest, &cancel)
        .await
        .expect("replay");
    let replayed = machine.read("replayed");
    let expected = String::from_utf8(expected).expect("Python's script");
    assert_eq!(replayed, expected);
    assert!(!replayed.contains(VERIFIER));
    assert!(replayed.contains("PASSWORD ''kept''"));
    assert_eq!(
        machine.calls(),
        [format!(
            "exec -i {CONTAINER} psql -U gobby_test -d postgres -v ON_ERROR_STOP=1"
        )]
    );

    // Neither a changed script nor a link reaches psql.
    let machine = Machine::new("exit 64", "exit 64", "exit 64", "");
    let changed = "0".repeat(64);
    let refusal = replay(&machine.runner, &target, &globals, &changed, &cancel)
        .await
        .expect_err("another script");
    assert_eq!(
        refusal,
        format!("PostgreSQL globals checksum mismatch: expected {changed}, got {digest}")
    );
    let link = machine.path("link.sql");
    symlink(&globals, &link).expect("link");
    replay(&machine.runner, &target, &link, &digest, &cancel)
        .await
        .expect_err("a link");
    assert!(machine.calls().is_empty());

    let machine = Machine::new(
        "exit 64",
        "exit 64",
        "exit 64",
        "echo 'no such role' >&2; exit 3",
    );
    assert_eq!(
        replay(&machine.runner, &target, &globals, &digest, &cancel)
            .await
            .expect_err("psql failed"),
        "Docker psql globals restore failed: no such role"
    );
}

#[test]
fn audit_logs_are_copied() {
    let root = tempfile::tempdir().expect("root");
    let at = root.path().canonicalize().expect("root");
    let logs = at.join("logs");
    let staging = create_staging_directory(&at.join("backup")).expect("staging");
    let none = archive_allow_audit_logs(&logs, &staging).expect("no logs directory");
    assert!(none.is_empty());

    fs::create_dir(&logs).expect("logs");
    let kept = [
        AUDIT_LOG.to_owned(),
        format!("{AUDIT_LOG}.1"),
        format!("{AUDIT_LOG}.12"),
    ];
    for name in &kept {
        fs::write(logs.join(name), format!("entry of {name}\n")).expect("log");
    }
    for name in [".old", ".", ".1.gz", "2"] {
        fs::write(logs.join(format!("{AUDIT_LOG}{name}")), "other").expect("other");
    }
    fs::write(logs.join("gobby.log"), "other").expect("other");
    let artifacts = archive_allow_audit_logs(&logs, &staging).expect("logs");
    let expected = kept.clone().map(|name| {
        record(
            &format!("rule_allow_audit:{name}"),
            &staging,
            &format!("logs/{name}"),
        )
    });
    assert_eq!(artifacts, expected);
    for name in &kept {
        let copy = staging.join("logs").join(name);
        assert_eq!(
            fs::read_to_string(&copy).expect("copy"),
            format!("entry of {name}\n")
        );
        assert_eq!(mode(&copy), 0o600, "{name}");
    }
    assert_eq!(
        fs::read_dir(staging.join("logs")).expect("copies").count(),
        kept.len()
    );

    // A link could lead anywhere, as one of the logs or as their directory.
    let elsewhere = at.join("elsewhere");
    fs::write(&elsewhere, "private").expect("elsewhere");
    let link = logs.join(format!("{AUDIT_LOG}.2"));
    symlink(&elsewhere, &link).expect("link");
    let staging = create_staging_directory(&at.join("linked-log")).expect("staging");
    archive_allow_audit_logs(&logs, &staging).expect_err("a linked log");
    assert!(!staging.join(format!("logs/{AUDIT_LOG}.2")).exists());

    fs::remove_file(&link).expect("unlink");
    let linked = at.join("linked");
    symlink(&logs, &linked).expect("link");
    let staging = create_staging_directory(&at.join("linked-logs")).expect("staging");
    archive_allow_audit_logs(&linked, &staging).expect_err("a linked directory");
    assert!(!staging.join("logs").exists());
}
