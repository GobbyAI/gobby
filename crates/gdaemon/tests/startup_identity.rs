//! The gobby-core identity steps against the isolated test hub: each test applies the schema to
//! its own run database, seeds the rows it needs and reads the result back through SQL.

use std::path::Path;

use anyhow::Result;
use gobby_core::bootstrap::{DatastoreMode, FilesHomeView};
use gobby_core::hub_identity::{
    IdentityError, IdentityNotice, NoticeLevel, ensure_personal_project, ensure_system_session,
    require_sole_user, upsert_machine_seen,
};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::project::PERSONAL_PROJECT_ID;
use gobby_core::schema::SchemaRunner;
use gobby_test_support::database::{RunDatabase, start_run_database};
use gobby_test_support::hub_guard::{DbUrlError, check_test_hub, database_url_for_tests};
use uuid::Uuid;

const MACHINE: &str = "21000000-0000-4000-8000-000000000002";
const OTHER_MACHINE: &str = "21000000-0000-4000-8000-000000000003";
/// Python's `system_session_id` for `MACHINE`, printed once by the checkout's interpreter.
const SYSTEM_SESSION: &str = "1b2e3c51-949f-577a-9ae7-b7e8e8bce4e2";
const SYSTEM_EXTERNAL_ID: &str = "system:21000000-0000-4000-8000-000000000002";
const USER_ONE: &str = "31000000-0000-4000-8000-000000000001";
const USER_TWO: &str = "31000000-0000-4000-8000-000000000002";
const OLD_SEEN: &str = "2026-01-02 03:04:05+00";

/// A fresh run database on the test hub, or `None` after printing a skip line.
fn run_database() -> Option<RunDatabase> {
    let url = match database_url_for_tests() {
        Ok(url) => url,
        Err(DbUrlError::Unset) => {
            eprintln!("skipped: DATABASE_URL is not set");
            return None;
        }
        Err(error) => panic!("{error}"),
    };
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
        .expect("DATABASE_URL names the isolated test hub");
    Some(start_run_database(&guard).expect("start a run database"))
}

/// A client on the run database with the schema applied to the embedded head.
fn applied_client(run: &RunDatabase) -> Result<postgres::Client> {
    let mut client = connect_readwrite_without_grant(run.url())?;
    SchemaRunner::new(&mut client, "public")?.apply()?;
    Ok(client)
}

fn id(text: &str) -> Uuid {
    Uuid::parse_str(text).expect("a fixture id parses")
}

fn personal_id() -> Uuid {
    id(PERSONAL_PROJECT_ID)
}

fn remote_view() -> FilesHomeView {
    FilesHomeView {
        datastore_mode: DatastoreMode::Remote,
        files_home: None,
        hub_daemon_url: None,
    }
}

fn insert_user(client: &mut postgres::Client, user: &str) -> Result<()> {
    client.execute(
        "INSERT INTO users (id, email, name, password_hash) VALUES ($1, $2, 'Fixture', 'fixture')",
        &[&id(user), &format!("{user}@example.test")],
    )?;
    Ok(())
}

fn insert_machine(client: &mut postgres::Client, machine: &str, owner: &str) -> Result<()> {
    client.execute(
        "INSERT INTO machines (id, hostname, os, owner_user_id, first_seen, last_seen, ref) \
         VALUES ($1, 'fixture-host', 'Fixture', $2, $3::text::timestamptz, \
         $3::text::timestamptz, 0)",
        &[&id(machine), &id(owner), &OLD_SEEN],
    )?;
    Ok(())
}

/// The `_personal` row's name and whether it is live, if the row exists.
fn personal_row(client: &mut postgres::Client) -> Result<Option<(String, bool)>> {
    Ok(client
        .query_opt(
            "SELECT name, deleted_at IS NULL FROM projects WHERE id = $1",
            &[&personal_id()],
        )?
        .map(|row| (row.get(0), row.get(1))))
}

/// A machine row's owner, node ref, os, hostname and last_seen as text.
type MachineRow = (Uuid, Option<i32>, Option<String>, Option<String>, String);

fn machine_row(client: &mut postgres::Client, machine: &str) -> Result<Option<MachineRow>> {
    Ok(client
        .query_opt(
            "SELECT owner_user_id, ref, os, hostname, last_seen::text FROM machines WHERE id = $1",
            &[&id(machine)],
        )?
        .map(|row| (row.get(0), row.get(1), row.get(2), row.get(3), row.get(4))))
}

/// A session row's id, external id, machine, source, project, status, depth and created_at.
type SessionRow = (
    Uuid,
    String,
    Uuid,
    String,
    Uuid,
    Option<String>,
    Option<i32>,
    String,
);

fn session_row(client: &mut postgres::Client) -> Result<Option<SessionRow>> {
    Ok(client
        .query_opt(
            "SELECT id, external_id, machine_id, source, project_id, status, agent_depth, \
             created_at::text FROM sessions WHERE id = $1",
            &[&id(SYSTEM_SESSION)],
        )?
        .map(|row| {
            (
                row.get(0),
                row.get(1),
                row.get(2),
                row.get(3),
                row.get(4),
                row.get(5),
                row.get(6),
                row.get(7),
            )
        }))
}

fn system_session_count(client: &mut postgres::Client) -> Result<i64> {
    Ok(client
        .query_one("SELECT count(*) FROM sessions WHERE source = 'system'", &[])?
        .get(0))
}

/// Python's `platform.system()` on this host, written out per target.
fn python_os_name() -> &'static str {
    if cfg!(target_os = "macos") {
        "Darwin"
    } else if cfg!(target_os = "windows") {
        "Windows"
    } else {
        "Linux"
    }
}

fn marker_path(files_home: &Path) -> std::path::PathBuf {
    files_home
        .join("_personal")
        .join(".gobby")
        .join("project.json")
}

#[test]
fn personal_project_is_upserted_and_undeleted() -> Result<()> {
    let Some(run) = run_database() else {
        return Ok(());
    };
    let mut client = applied_client(&run)?;
    client.execute("DELETE FROM projects WHERE id = $1", &[&personal_id()])?;
    assert_eq!(personal_row(&mut client)?, None, "the row starts absent");

    let inserted = ensure_personal_project(&mut client, &remote_view(), &mut Vec::new());

    assert!(inserted.is_ok(), "{inserted:?}");
    assert_eq!(
        personal_row(&mut client)?,
        Some(("_personal".to_owned(), true)),
        "an absent row is inserted"
    );

    client.execute(
        "UPDATE projects SET name = 'renamed-personal', deleted_at = NOW() WHERE id = $1",
        &[&personal_id()],
    )?;
    let restored = ensure_personal_project(&mut client, &remote_view(), &mut Vec::new());

    assert!(restored.is_ok(), "{restored:?}");
    assert_eq!(
        personal_row(&mut client)?,
        Some(("_personal".to_owned(), true)),
        "a soft-deleted row is restored"
    );
    Ok(())
}

#[test]
fn personal_marker_written_only_in_local_mode_with_files_home() -> Result<()> {
    let Some(run) = run_database() else {
        return Ok(());
    };
    let mut client = applied_client(&run)?;
    let temp = tempfile::tempdir()?;
    let local_home = temp.path().join("local-files");
    let remote_home = temp.path().join("remote-files");
    std::fs::create_dir(&local_home)?;
    std::fs::create_dir(&remote_home)?;
    assert!(
        local_home.starts_with(temp.path()),
        "files_home is under the temp root"
    );
    assert!(
        remote_home.starts_with(temp.path()),
        "files_home is under the temp root"
    );
    let local = FilesHomeView {
        datastore_mode: DatastoreMode::Local,
        files_home: Some(local_home.clone()),
        hub_daemon_url: None,
    };

    let written = ensure_personal_project(&mut client, &local, &mut Vec::new());

    assert!(written.is_ok(), "{written:?}");
    let marker = marker_path(&local_home);
    assert!(
        marker.starts_with(temp.path()),
        "the marker is under the temp root"
    );
    assert!(
        marker.is_file(),
        "the local marker is written at {}",
        marker.display()
    );
    let payload: serde_json::Value = serde_json::from_slice(&std::fs::read(&marker)?)?;
    assert_eq!(payload["id"], PERSONAL_PROJECT_ID);
    assert_eq!(payload["name"], "_personal");
    assert!(payload["created_at"].is_string(), "{payload}");

    let remote = FilesHomeView {
        datastore_mode: DatastoreMode::Remote,
        files_home: Some(remote_home.clone()),
        hub_daemon_url: None,
    };
    let skipped = ensure_personal_project(&mut client, &remote, &mut Vec::new());

    assert!(skipped.is_ok(), "{skipped:?}");
    assert!(
        !marker_path(&remote_home).exists(),
        "remote mode writes no marker"
    );
    Ok(())
}

/// The marker bytes Python's `json.dumps(payload, indent=2) + "\n"` writes for `created_at`.
fn python_marker_bytes(created_at: &str) -> Vec<u8> {
    format!(
        "{{\n  \"id\": \"{PERSONAL_PROJECT_ID}\",\n  \"name\": \"_personal\",\n  \
         \"created_at\": \"{created_at}\"\n}}\n"
    )
    .into_bytes()
}

#[test]
fn personal_marker_created_at_is_pythons_isoformat() -> Result<()> {
    let Some(run) = run_database() else {
        return Ok(());
    };
    let mut client = applied_client(&run)?;
    let upserted = ensure_personal_project(&mut client, &remote_view(), &mut Vec::new());
    assert!(upserted.is_ok(), "{upserted:?}");
    let temp = tempfile::tempdir()?;
    // isoformat() writes six fractional digits when the microsecond is not 0, and none when it is.
    let cases = [
        (
            "micros",
            "2026-01-02 03:04:05.000123+00",
            "2026-01-02T03:04:05.000123+00:00",
        ),
        (
            "whole",
            "2026-01-02 03:04:05+00",
            "2026-01-02T03:04:05+00:00",
        ),
    ];
    for (label, stored, shown) in cases {
        client.execute(
            "UPDATE projects SET created_at = $1::text::timestamptz WHERE id = $2",
            &[&stored, &personal_id()],
        )?;
        let home = temp.path().join(label);
        std::fs::create_dir(&home)?;
        let local = FilesHomeView {
            datastore_mode: DatastoreMode::Local,
            files_home: Some(home.clone()),
            hub_daemon_url: None,
        };

        let written = ensure_personal_project(&mut client, &local, &mut Vec::new());

        assert!(written.is_ok(), "{label}: {written:?}");
        let marker = std::fs::read(marker_path(&home))?;
        assert_eq!(
            String::from_utf8_lossy(&marker),
            String::from_utf8_lossy(&python_marker_bytes(shown)),
            "{label}: the marker is Python's bytes for created_at {stored}"
        );
    }
    Ok(())
}

#[test]
fn no_user_and_two_users_refuse_with_pythons_message() -> Result<()> {
    let Some(run) = run_database() else {
        return Ok(());
    };
    let mut client = applied_client(&run)?;

    let none = require_sole_user(&mut client);

    assert!(
        matches!(none, Err(IdentityError::NoSoleUser(0))),
        "{none:?}"
    );
    assert_eq!(
        none.map_err(|error| error.to_string()),
        Err(
            "Expected exactly one installed user, found 0; run gobby install to repair identity"
                .to_owned()
        )
    );

    insert_user(&mut client, USER_ONE)?;
    insert_user(&mut client, USER_TWO)?;
    let two = require_sole_user(&mut client);

    assert!(matches!(two, Err(IdentityError::NoSoleUser(2))), "{two:?}");
    assert_eq!(
        two.map_err(|error| error.to_string()),
        Err(
            "Expected exactly one installed user, found 2; run gobby install to repair identity"
                .to_owned()
        )
    );
    Ok(())
}

#[test]
fn machine_upsert_inserts_with_node_ref_then_refreshes_in_place() -> Result<()> {
    let Some(run) = run_database() else {
        return Ok(());
    };
    let mut client = applied_client(&run)?;
    insert_user(&mut client, USER_ONE)?;

    let first = upsert_machine_seen(&mut client, id(MACHINE), id(USER_ONE));

    assert_eq!(first.map_err(|error| error.to_string()), Ok(id(MACHINE)));
    let inserted = machine_row(&mut client, MACHINE)?;
    let Some((owner, node_ref, os, hostname, last_seen)) = inserted.clone() else {
        panic!("the first call inserts the machine row");
    };
    assert_eq!(owner, id(USER_ONE));
    assert_eq!(node_ref, Some(0), "the owner's lowest free ref");
    assert_eq!(os.as_deref(), Some(python_os_name()));
    assert!(hostname.is_some_and(|name| !name.is_empty()));

    let second = upsert_machine_seen(&mut client, id(MACHINE), id(USER_ONE));

    assert_eq!(second.map_err(|error| error.to_string()), Ok(id(MACHINE)));
    let refreshed = machine_row(&mut client, MACHINE)?;
    assert_eq!(
        refreshed.as_ref().map(|row| (row.1, row.4.clone())),
        Some((node_ref, last_seen)),
        "a call within 5 minutes keeps ref and last_seen"
    );
    Ok(())
}

#[test]
fn machine_owned_by_another_user_is_an_error_not_a_refusal() -> Result<()> {
    let Some(run) = run_database() else {
        return Ok(());
    };
    let mut client = applied_client(&run)?;
    insert_user(&mut client, USER_ONE)?;
    insert_machine(&mut client, MACHINE, USER_ONE)?;
    let before = machine_row(&mut client, MACHINE)?;

    let conflict = upsert_machine_seen(&mut client, id(MACHINE), id(USER_TWO));

    assert!(
        matches!(conflict, Err(IdentityError::Other(_))),
        "{conflict:?}"
    );
    assert_eq!(
        conflict.map_err(|error| error.to_string()),
        Err(format!(
            "Machine {MACHINE} is owned by user {USER_ONE}; user {USER_TWO} cannot claim it"
        ))
    );
    assert_eq!(
        machine_row(&mut client, MACHINE)?,
        before,
        "owner, ref and last_seen are unchanged"
    );
    assert_eq!(
        require_sole_user(&mut client).map_err(|error| error.to_string()),
        Ok(id(USER_ONE))
    );
    Ok(())
}

#[test]
fn system_session_created_once_and_left_in_place() -> Result<()> {
    let Some(run) = run_database() else {
        return Ok(());
    };
    let mut client = applied_client(&run)?;
    insert_user(&mut client, USER_ONE)?;
    insert_machine(&mut client, MACHINE, USER_ONE)?;

    let created = ensure_system_session(&mut client, id(MACHINE));

    assert_eq!(
        created.map_err(|error| error.to_string()),
        Ok(Some(IdentityNotice {
            level: NoticeLevel::Info,
            text: format!("Created system session {SYSTEM_SESSION}"),
        })),
        "the first session returns Python's info line for the caller to log"
    );
    let row = session_row(&mut client)?;
    let Some(first) = row else {
        panic!("the first call creates the system session");
    };
    assert_eq!(
        (
            first.0,
            first.1.as_str(),
            first.2,
            first.3.as_str(),
            first.4,
            first.5.as_deref(),
            first.6
        ),
        (
            id(SYSTEM_SESSION),
            SYSTEM_EXTERNAL_ID,
            id(MACHINE),
            "system",
            personal_id(),
            Some("active"),
            Some(0)
        )
    );
    assert_eq!(system_session_count(&mut client)?, 1);

    let again = ensure_system_session(&mut client, id(MACHINE));

    assert_eq!(
        again.map_err(|error| error.to_string()),
        Ok(None),
        "an existing session returns no line"
    );
    assert_eq!(
        session_row(&mut client)?,
        Some(first),
        "the row is left in place"
    );
    assert_eq!(system_session_count(&mut client)?, 1);
    Ok(())
}

#[test]
fn system_session_owned_by_another_machine_errors() -> Result<()> {
    let Some(run) = run_database() else {
        return Ok(());
    };
    let mut client = applied_client(&run)?;
    insert_user(&mut client, USER_ONE)?;
    insert_machine(&mut client, MACHINE, USER_ONE)?;
    client.execute(
        "INSERT INTO machines (id, owner_user_id, ref) VALUES ($1, $2, 1)",
        &[&id(OTHER_MACHINE), &id(USER_ONE)],
    )?;
    client.execute(
        "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, \
         agent_depth) VALUES ($1, $2, $3, 'system', $4, 'active', 0)",
        &[
            &id(SYSTEM_SESSION),
            &SYSTEM_EXTERNAL_ID,
            &id(OTHER_MACHINE),
            &personal_id(),
        ],
    )?;
    let before = session_row(&mut client)?;

    let mismatch = ensure_system_session(&mut client, id(MACHINE));

    assert_eq!(
        mismatch.map_err(|error| error.to_string()),
        Err(format!(
            "System session {SYSTEM_SESSION} belongs to machine {OTHER_MACHINE}, \
             not current machine {MACHINE}"
        ))
    );
    assert_eq!(session_row(&mut client)?, before, "the row is unchanged");
    Ok(())
}

#[test]
fn system_session_without_personal_project_errors() -> Result<()> {
    let Some(run) = run_database() else {
        return Ok(());
    };
    let mut client = applied_client(&run)?;
    insert_user(&mut client, USER_ONE)?;
    insert_machine(&mut client, MACHINE, USER_ONE)?;
    client.execute("DELETE FROM projects WHERE id = $1", &[&personal_id()])?;
    assert_eq!(
        personal_row(&mut client)?,
        None,
        "the _personal row is absent"
    );

    let missing = ensure_system_session(&mut client, id(MACHINE));

    assert_eq!(
        missing.map_err(|error| error.to_string()),
        Err(format!(
            "Missing required _personal project for system session bootstrap \
             ({PERSONAL_PROJECT_ID})"
        ))
    );
    assert_eq!(session_row(&mut client)?, None, "no session is written");
    Ok(())
}

/// Local API key adoption on a run database, over a bootstrap in a temp dir, never the real home.
/// The bootstraps are seeded as JSON, which is YAML; Python children read and write them with the
/// checkout's interpreter under `env_clear()`.
#[cfg(unix)]
mod adoption {
    use std::fs;
    use std::io::{BufRead as _, BufReader};
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output, Stdio};
    use std::time::{SystemTime, UNIX_EPOCH};

    use gobby_core::api_key_format::{hash, hint, parse};
    use gobby_core::bootstrap::read_hub_database_bootstrap_file;
    use gobby_core::local_api_key::{
        AdoptionError, AdoptionOutcome, LOCAL_DAEMON_KEY_LABEL, adopt_local_api_key,
    };
    use gobby_test_support::database::RunDatabase;
    use gobby_test_support::full_daemon::checkout_python;
    use serde_json::{Value, json};
    use uuid::Uuid;

    use super::{MACHINE, USER_ONE, applied_client, id, insert_machine, insert_user, run_database};

    const REPO_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
    /// A well-formed key: the first shared vector of api_key_format, and its hint.
    const VECTOR_KEY: &str = "gobby_00000000000000000000000000000000000000000002CZclj";
    const VECTOR_HINT: &str = "0000";
    const SEEDED_KEY_ID: &str = "41000000-0000-4000-8000-000000000001";
    const FIXTURE_DATABASE_URL: &str = "postgresql://fixture@127.0.0.1:60892/fixture";

    const READ_SCRIPT: &str = "import json, sys
from pathlib import Path
from gobby.config.bootstrap_io import read_bootstrap_yaml
print(json.dumps(read_bootstrap_yaml(Path(sys.argv[1]))))
";
    const WRITE_SCRIPT: &str = "import json, sys
from pathlib import Path
from gobby.config.bootstrap_io import read_bootstrap_yaml, write_bootstrap_yaml
path = Path(sys.argv[1])
write_bootstrap_yaml(path, json.loads(sys.argv[2]))
print(json.dumps(read_bootstrap_yaml(path)))
";
    const LOCK_SCRIPT: &str = "import sys, time
from pathlib import Path
from gobby.utils.durable_file import exclusive_file_lock
with exclusive_file_lock(Path(sys.argv[1])):
    print('held', flush=True)
    time.sleep(1.0)
    print(f'releasing {time.time():.6f}', flush=True)
";

    /// An `api_keys` row: id, key_hash, machine_id, label, key_hint and whether it is revoked.
    type KeyRow = (Uuid, String, Uuid, String, String, bool);

    /// The run database with the sole user and this machine, and a temp home for the bootstrap.
    struct Adoption {
        client: postgres::Client,
        temp: tempfile::TempDir,
        _run: RunDatabase,
    }

    fn adoption() -> Option<Adoption> {
        let run = run_database()?;
        let mut client = applied_client(&run).expect("apply the schema");
        insert_user(&mut client, USER_ONE).expect("insert the sole user");
        insert_machine(&mut client, MACHINE, USER_ONE).expect("insert this machine");
        let temp = tempfile::tempdir().expect("temp home");
        fs::create_dir(temp.path().join("files")).expect("create files_home");
        Some(Adoption {
            client,
            temp,
            _run: run,
        })
    }

    /// The temp dir made read-only for the guard's lifetime; dropping it restores 0755.
    struct ReadOnlyDir(PathBuf);

    impl Drop for ReadOnlyDir {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
        }
    }

    impl Adoption {
        fn home(&self) -> &Path {
            self.temp.path()
        }

        fn bootstrap(&self) -> PathBuf {
            let path = self.home().join("bootstrap.yaml");
            assert!(
                path.starts_with(self.home()),
                "the bootstrap is under the temp dir"
            );
            path
        }

        /// A local bootstrap with the keys adoption must keep.
        fn seeded(&self) -> Value {
            json!({
                "datastore_mode": "local",
                "files_home": self.home().join("files").display().to_string(),
                "database_url": FIXTURE_DATABASE_URL,
                "bind_host": "127.0.0.1",
                "daemon_port": 61234,
                "fixture_note": "kept by adoption",
            })
        }

        fn write(&self, value: &Value) -> Vec<u8> {
            let bytes = serde_json::to_vec_pretty(value).expect("serialize the fixture");
            let path = self.bootstrap();
            fs::write(&path, &bytes).expect("write the fixture bootstrap");
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).expect("chmod 0600");
            bytes
        }

        /// Adoption on the canonical bootstrap, which never takes the legacy skip.
        fn adopt(&mut self) -> Result<(), AdoptionError> {
            let path = self.bootstrap();
            adopt_local_api_key(&mut self.client, MACHINE, &path).map(|outcome| {
                assert_eq!(
                    outcome,
                    AdoptionOutcome::Settled,
                    "the canonical path is adopted"
                );
            })
        }

        fn insert_key(&mut self, key_id: &str, key: &str, revoked: bool) {
            self.client
                .execute(
                    "INSERT INTO api_keys \
                     (id, user_id, machine_id, key_hash, key_hint, label, revoked_at) \
                     VALUES ($1, $2, $3, $4, $5, $6, CASE WHEN $7 THEN now() END)",
                    &[
                        &id(key_id),
                        &id(USER_ONE),
                        &id(MACHINE),
                        &hash(key),
                        &VECTOR_HINT,
                        &LOCAL_DAEMON_KEY_LABEL,
                        &revoked,
                    ],
                )
                .expect("insert the fixture key");
        }

        fn rows(&mut self) -> Vec<KeyRow> {
            self.client
                .query(
                    "SELECT id, key_hash, machine_id, label, key_hint, revoked_at IS NOT NULL \
                     FROM api_keys ORDER BY created_at, id",
                    &[],
                )
                .expect("read api_keys")
                .iter()
                .map(|row| {
                    (
                        row.get(0),
                        row.get(1),
                        row.get(2),
                        row.get(3),
                        row.get(4),
                        row.get(5),
                    )
                })
                .collect()
        }

        /// The bootstrap's `api_key`, read through gobby-core's parser.
        fn file_key(&self) -> Option<String> {
            read_hub_database_bootstrap_file(&self.bootstrap())
                .ok()
                .flatten()
                .and_then(|bootstrap| bootstrap.api_key)
        }

        /// Whether the bootstrap's `api_key_id` line names `key_id`, quoted or not.
        fn file_names_id(&self, key_id: Uuid) -> bool {
            let text = fs::read_to_string(self.bootstrap()).unwrap_or_default();
            text.lines().any(|line| {
                line.strip_prefix("api_key_id:")
                    .map(|value| value.trim().trim_matches(['"', '\'']))
                    == Some(key_id.to_string().as_str())
            })
        }

        /// Makes the temp dir read-only after creating the lock file the publish will reopen.
        fn read_only(&self) -> ReadOnlyDir {
            let lock = self.home().join(".bootstrap.yaml.lock");
            fs::write(&lock, b"").expect("create the lock file");
            fs::set_permissions(&lock, fs::Permissions::from_mode(0o600)).expect("chmod 0600");
            fs::set_permissions(self.home(), fs::Permissions::from_mode(0o555))
                .expect("chmod 0555");
            ReadOnlyDir(self.home().to_owned())
        }

        /// The checkout's interpreter running `script` with only the allowlisted environment.
        fn python(&self, script: &str) -> Command {
            let python = checkout_python(Path::new(REPO_ROOT));
            assert!(
                python.is_file(),
                "run uv sync first: {} is missing",
                python.display()
            );
            let mut command = Command::new(python);
            command
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("HOME", self.home())
                .env("GOBBY_HOME", self.home())
                .env("GOBBY_TEST_PROTECT", "1")
                .current_dir(self.home())
                .arg("-I")
                .arg("-c")
                .arg(script);
            command
        }

        /// The bootstrap as Python's `read_bootstrap_yaml` loads it.
        fn python_read(&self) -> Value {
            let output = self
                .python(READ_SCRIPT)
                .arg(self.bootstrap())
                .output()
                .expect("run the Python reader");
            json_stdout(&output)
        }
    }

    fn json_stdout(output: &Output) -> Value {
        assert!(
            output.status.success(),
            "the Python child exits 0: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).expect("the Python child prints JSON")
    }

    #[test]
    fn live_key_is_kept() {
        let Some(mut fixture) = adoption() else {
            return;
        };
        fixture.insert_key(SEEDED_KEY_ID, VECTOR_KEY, false);
        let mut seeded = fixture.seeded();
        seeded["api_key"] = json!(VECTOR_KEY);
        seeded["api_key_id"] = json!(SEEDED_KEY_ID);
        let original = fixture.write(&seeded);

        let result = fixture.adopt();

        assert!(result.is_ok(), "{result:?}");
        assert_eq!(
            fs::read(fixture.bootstrap()).ok(),
            Some(original),
            "the file is unchanged"
        );
        assert_eq!(
            fixture.rows().len(),
            1,
            "the api_keys row count is unchanged"
        );
    }

    #[test]
    fn missing_key_is_minted_bound_to_machine() {
        let Some(mut fixture) = adoption() else {
            return;
        };
        fixture.write(&fixture.seeded());

        let result = fixture.adopt();

        assert!(result.is_ok(), "{result:?}");
        let rows = fixture.rows();
        assert_eq!(rows.len(), 1, "one new api_keys row: {rows:?}");
        let (key_id, key_hash, machine_id, label, key_hint, revoked) = rows[0].clone();
        let key = fixture.file_key().unwrap_or_default();
        assert!(parse(&key).is_some(), "the bootstrap names a key");
        assert_eq!(key_hash, hash(&key));
        assert_eq!(machine_id, id(MACHINE));
        assert_eq!(label, LOCAL_DAEMON_KEY_LABEL);
        assert_eq!(key_hint, hint(&key));
        assert!(!revoked, "the minted key is live");
        assert!(
            fixture.file_names_id(key_id),
            "the bootstrap's api_key_id names the row"
        );
    }

    #[test]
    fn revoked_key_is_replaced() {
        let Some(mut fixture) = adoption() else {
            return;
        };
        fixture.insert_key(SEEDED_KEY_ID, VECTOR_KEY, true);
        let mut seeded = fixture.seeded();
        seeded["api_key"] = json!(VECTOR_KEY);
        seeded["api_key_id"] = json!(SEEDED_KEY_ID);
        fixture.write(&seeded);

        let result = fixture.adopt();

        assert!(result.is_ok(), "{result:?}");
        let rows = fixture.rows();
        assert_eq!(
            rows.len(),
            2,
            "a new key is minted beside the revoked one: {rows:?}"
        );
        let old = rows.iter().find(|row| row.0 == id(SEEDED_KEY_ID));
        assert_eq!(
            old.map(|row| row.5),
            Some(true),
            "the old row stays revoked"
        );
        let new = rows.iter().find(|row| row.0 != id(SEEDED_KEY_ID));
        assert_eq!(new.map(|row| row.5), Some(false), "the new row is live");
        let key = fixture.file_key().unwrap_or_default();
        assert!(
            parse(&key).is_some() && key != VECTOR_KEY,
            "the bootstrap names a new key"
        );
        assert!(new.is_some_and(|row| fixture.file_names_id(row.0)));
    }

    #[test]
    fn failed_publish_revokes_unless_committed() {
        let Some(mut fixture) = adoption() else {
            return;
        };
        fixture.insert_key(SEEDED_KEY_ID, VECTOR_KEY, true);
        let mut seeded = fixture.seeded();
        seeded["api_key"] = json!(VECTOR_KEY);
        seeded["api_key_id"] = json!(SEEDED_KEY_ID);
        let original = fixture.write(&seeded);
        let read_only = fixture.read_only();

        let result = fixture.adopt();

        drop(read_only);
        assert!(
            result.is_err(),
            "a publish into a read-only dir fails: {result:?}"
        );
        let rows = fixture.rows();
        let minted: Vec<&KeyRow> = rows
            .iter()
            .filter(|row| row.0 != id(SEEDED_KEY_ID))
            .collect();
        assert_eq!(minted.len(), 1, "one key was minted: {rows:?}");
        assert!(minted[0].5, "the minted row has revoked_at set");
        assert_eq!(fs::read(fixture.bootstrap()).ok(), Some(original));
    }

    #[test]
    fn failed_publish_with_no_committed_id_revokes_the_minted_key() {
        let Some(mut fixture) = adoption() else {
            return;
        };
        let original = fixture.write(&fixture.seeded());
        let read_only = fixture.read_only();

        let result = fixture.adopt();

        drop(read_only);
        assert!(
            result.is_err(),
            "a publish into a read-only dir fails: {result:?}"
        );
        let rows = fixture.rows();
        assert_eq!(rows.len(), 1, "one key was minted: {rows:?}");
        assert!(rows[0].5, "the minted row has revoked_at set");
        assert_eq!(
            fs::read(fixture.bootstrap()).ok(),
            Some(original),
            "the readback names no id"
        );
    }

    #[test]
    fn second_boot_mints_nothing() {
        let Some(mut fixture) = adoption() else {
            return;
        };
        fixture.write(&fixture.seeded());

        let first = fixture.adopt();
        let second = fixture.adopt();

        assert!(first.is_ok() && second.is_ok(), "{first:?} {second:?}");
        let rows = fixture.rows();
        assert_eq!(
            rows.len(),
            1,
            "two adoptions leave one api_keys row: {rows:?}"
        );
        assert!(fixture.file_names_id(rows[0].0), "the bootstrap names it");
    }

    #[test]
    fn rust_published_bootstrap_reads_back_equal_in_python() {
        let Some(mut fixture) = adoption() else {
            return;
        };
        let seeded = fixture.seeded();
        fixture.write(&seeded);
        let result = fixture.adopt();
        assert!(result.is_ok(), "{result:?}");

        let read = fixture.python_read();

        let mut expected = seeded;
        expected["api_key"] = fixture.file_key().map_or(Value::Null, Value::String);
        expected["api_key_id"] = fixture
            .rows()
            .first()
            .map_or(Value::Null, |row| Value::String(row.0.to_string()));
        assert_eq!(
            read, expected,
            "Python reads Rust's bootstrap as the expected mapping"
        );
    }

    #[test]
    fn python_published_bootstrap_parses_in_rust() {
        let Some(mut fixture) = adoption() else {
            return;
        };
        let output = fixture
            .python(WRITE_SCRIPT)
            .arg(fixture.bootstrap())
            .arg(fixture.seeded().to_string())
            .output()
            .expect("run the Python writer");
        let written = json_stdout(&output);

        let result = fixture.adopt();

        assert!(result.is_ok(), "{result:?}");
        let key = fixture.file_key().unwrap_or_default();
        assert!(
            parse(&key).is_some(),
            "the adopted bootstrap holds a new parseable api_key"
        );
        let mut adopted = fixture.python_read();
        if let Some(mapping) = adopted.as_object_mut() {
            mapping.remove("api_key");
            mapping.remove("api_key_id");
        }
        assert_eq!(adopted, written, "every other key of Python's file is kept");
    }

    #[test]
    fn adoption_waits_for_a_python_held_lock() {
        let Some(mut fixture) = adoption() else {
            return;
        };
        fixture.write(&fixture.seeded());
        let mut child = fixture
            .python(LOCK_SCRIPT)
            .arg(fixture.bootstrap())
            .stdout(Stdio::piped())
            .spawn()
            .expect("start the Python lock holder");
        let mut lines = BufReader::new(child.stdout.take().expect("piped stdout")).lines();
        let held = lines.next().and_then(Result::ok);
        assert_eq!(
            held.as_deref(),
            Some("held"),
            "the Python child holds the lock"
        );

        let result = fixture.adopt();
        let finished = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("the clock is after the epoch")
            .as_secs_f64();

        let released: f64 = lines
            .next()
            .and_then(Result::ok)
            .and_then(|line| line.strip_prefix("releasing ")?.parse().ok())
            .expect("the Python child prints its release time");
        assert!(child.wait().expect("wait for the child").success());
        assert!(result.is_ok(), "{result:?}");
        assert!(
            finished >= released,
            "adoption finished at {finished}, before the Python lock was released at {released}"
        );
    }
}
