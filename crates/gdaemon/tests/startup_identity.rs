//! The gobby-core identity steps against the isolated test hub: each test applies the schema to
//! its own run database, seeds the rows it needs and reads the result back through SQL.

use std::path::Path;

use anyhow::Result;
use gobby_core::bootstrap::{DatastoreMode, FilesHomeView};
use gobby_core::hub_identity::{
    IdentityError, ensure_personal_project, ensure_system_session, require_sole_user,
    upsert_machine_seen,
};
use gobby_core::postgres::connect_readwrite;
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
    let mut client = connect_readwrite(run.url())?;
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

    let inserted = ensure_personal_project(&mut client, &remote_view());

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
    let restored = ensure_personal_project(&mut client, &remote_view());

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

    let written = ensure_personal_project(&mut client, &local);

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
    let skipped = ensure_personal_project(&mut client, &remote);

    assert!(skipped.is_ok(), "{skipped:?}");
    assert!(
        !marker_path(&remote_home).exists(),
        "remote mode writes no marker"
    );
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

    assert!(created.is_ok(), "{created:?}");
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

    assert!(again.is_ok(), "{again:?}");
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
