//! Verify native purge through the production front door and an isolated hub.

use std::path::Path;
use std::process::Command;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_test_support::full_daemon::{FullDaemon, SeedContext, test_hub_url_or_skip};
use gobby_test_support::http_sender::{agent, post_json};
use serde_json::{Value, json};

use super::full_daemon::python_seed;

const PROJECT: &str = "21000000-0000-4000-8000-000000000430";
const SIBLING: &str = "21000000-0000-4000-8000-000000000431";
const UNKNOWN: &str = "21000000-0000-4000-8000-000000000432";
const PERSONAL: &str = "00000000-0000-0000-0000-000000060887";
const REFUSED: &str = "21000000-0000-4000-8000-000000000433";
const REFUSED_MEMORY: &str = "21000000-0000-4000-8000-000000000434";
const NATIVE_PROJECTS: &str = r#"
import sys
from pathlib import Path

from gobby.config.bootstrap_io import update_bootstrap_yaml

def route(data):
    data.setdefault("front_door", {}).setdefault("routes", {})["projects"] = "native"

update_bootstrap_yaml(Path(sys.argv[1]) / "bootstrap.yaml", route)
"#;

fn seed_purge(context: &SeedContext<'_>) -> Result<String, String> {
    let operator_key = python_seed(context)?;
    let mut database = connect_readwrite_without_grant(context.database_url)
        .map_err(|error| format!("connect to isolated purge fixture: {error}"))?;
    database
        .execute(
            "INSERT INTO projects (id, name) VALUES
             ($1::text::uuid, 'Purge target'), ($2::text::uuid, 'Purge sibling')",
            &[&PROJECT, &SIBLING],
        )
        .map_err(|error| format!("seed the purge and sibling projects: {error}"))?;
    database
        .batch_execute(&format!(
            "INSERT INTO projects (id, name) VALUES ('{REFUSED}', 'Purge refused');
             INSERT INTO memories (id, project_id, content)
             VALUES ('{REFUSED_MEMORY}', '{REFUSED}', 'Purge refusal witness');"
        ))
        .map_err(|error| format!("seed the refused project: {error:?}"))?;
    // The shared seed disables code indexing (tests/e2e/conftest.py `_seed_e2e_runtime_state`),
    // which pins the Python fallback's documented class (record.md, PROJ-2 purge debt): without a
    // maintenance launch its purge answers 500 after the soft delete. Refuse to run without it.
    let code_index = database
        .query_opt(
            "SELECT value FROM config_store WHERE key = 'code_index.enabled'",
            &[],
        )
        .map_err(|error| format!("read the isolated code-index setting: {error:?}"))?
        .map(|row| row.get::<_, String>(0));
    if code_index.as_deref() != Some("false") {
        return Err(format!(
            "the isolated run must disable code indexing, found {code_index:?}"
        ));
    }
    let status = Command::new(context.python)
        .arg("-c")
        .arg(NATIVE_PROJECTS)
        .arg(context.home)
        .current_dir(context.repo_root)
        .env_clear()
        .env("HOME", context.home)
        .env("GOBBY_HOME", context.home)
        .env("GOBBY_TEST_PROTECT", "1")
        .env("PYTHONPATH", context.repo_root.join("src"))
        .status()
        .map_err(|error| format!("write isolated native route selection: {error}"))?;
    if !status.success() {
        return Err(format!(
            "isolated native route selection exited with {status}"
        ));
    }
    Ok(operator_key)
}

/// Readiness can pass while the worker's public admission is still pending, and a relayed
/// request then answers 503. Wait until health reports admission open, as the gw2 stdio
/// fixture does, so every purge meets a running backend.
fn wait_for_open_admission(front_door: &str) {
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let open = agent()
            .get(&format!("{front_door}/api/health"))
            .call()
            .ok()
            .and_then(|response| response.into_string().ok())
            .and_then(|body| serde_json::from_str::<Value>(&body).ok())
            .is_some_and(|body| body["gdaemon"]["admission"]["state"] == "open");
        if open {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the worker's admission did not open"
        );
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Start the isolated front door with Projects routed native, and connect to its run database
/// once the worker's admission is open.
fn start() -> (FullDaemon, postgres::Client) {
    test_hub_url_or_skip(&|name| std::env::var(name).ok()).expect("isolated test hub required");
    let database_url = Arc::new(OnceLock::<String>::new());
    let seeded_url = Arc::clone(&database_url);
    let daemon = FullDaemon::builder(
        Path::new(env!("CARGO_BIN_EXE_gdaemon")),
        Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../..")),
    )
    .seed(move |context| {
        let _ = seeded_url.set(context.database_url.to_owned());
        seed_purge(context)
    })
    .start()
    .expect("start the isolated production front door");
    let database_url = database_url
        .get()
        .expect("the seed records the run database");
    let database =
        connect_readwrite_without_grant(database_url).expect("connect to isolated run database");
    wait_for_open_admission(&daemon.front_door());
    wait_for_published_configuration(&daemon);
    (daemon, database)
}

/// Admission can open before the native configuration poller has read Python's first published
/// state, and native purge answers 503 until it has. Purging an unknown id changes nothing, so
/// poll with it until the answer is not-found. This proves publication only: an unknown id
/// answers not-found before any grant is evaluated, so each case proves admission itself.
fn wait_for_published_configuration(daemon: &FullDaemon) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let (status, response) = post_json(
            &format!("{}/api/projects/{UNKNOWN}/purge", daemon.front_door()),
            Some(daemon.operator_key()),
            &json!(null),
        )
        .expect("purge request returns JSON");
        if status != 503 {
            assert_eq!(status, 404, "a published hub answers not-found: {response}");
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the native configuration was never published: {response}"
        );
        std::thread::sleep(Duration::from_millis(500));
    }
}

fn deleted(database: &mut postgres::Client, project: &str) -> Option<bool> {
    database
        .query_opt(
            "SELECT deleted_at IS NOT NULL FROM projects WHERE id = $1::text::uuid",
            &[&project],
        )
        .expect("read the project row")
        .map(|row| row.get(0))
}

/// A project whose memory lives in the vector store is refused before the soft delete. Python
/// soft-deletes first and then fails its cleanup (src/gobby/projects/purge.py `_purge_project`),
/// so a live row after the refusal shows the native route answered. A hub-only project purged
/// first in the same run shows the published configuration admits, so the refusal comes from
/// the memory row and not from configuration.
#[test]
fn purge_with_external_data_refuses_before_soft_delete() {
    let (daemon, mut database) = start();
    let (status, response) = post_json(
        &format!("{}/api/projects/{PROJECT}/purge", daemon.front_door()),
        Some(daemon.operator_key()),
        &json!(null),
    )
    .expect("purge request returns JSON");
    assert_eq!(
        status, 200,
        "the hub-only control must be admitted: {response}"
    );
    assert_eq!(deleted(&mut database, PROJECT), None);

    let (status, response) = post_json(
        &format!("{}/api/projects/{REFUSED}/purge", daemon.front_door()),
        Some(daemon.operator_key()),
        &json!(null),
    )
    .expect("purge request returns JSON");
    assert_eq!(status, 500, "{response}");
    assert_eq!(
        response,
        json!({"detail": {
            "project_id": REFUSED,
            "status": "failed",
            "message": "Project purge maintenance authority is unavailable",
        }})
    );
    assert_eq!(deleted(&mut database, REFUSED), Some(false));
    assert_eq!(
        database
            .query_one(
                "SELECT count(*) FROM memories WHERE project_id = $1::text::uuid",
                &[&REFUSED],
            )
            .unwrap()
            .get::<_, i64>(0),
        1,
        "the refused project's memory is kept"
    );
}

#[test]
fn admitted_purge_uses_production_adapter() {
    let (daemon, mut database) = start();
    let purge = |id, bearer| {
        post_json(
            &format!("{}/api/projects/{id}/purge", daemon.front_door()),
            bearer,
            &json!(null),
        )
        .expect("purge request returns JSON")
    };

    let (status, response) = purge(PROJECT, None);
    assert_eq!(status, 401);
    assert_eq!(response["code"], "missing_auth");
    assert!(
        !database
            .query_one(
                "SELECT deleted_at IS NOT NULL FROM projects WHERE id = $1::text::uuid",
                &[&PROJECT],
            )
            .unwrap()
            .get::<_, bool>(0),
        "admission refusal leaves the target live"
    );

    let (status, response) = purge(PROJECT, Some(daemon.operator_key()));
    assert_eq!(status, 200, "admitted purge returned {response}");
    assert_eq!(
        response,
        json!({
            "project_id": PROJECT,
            "status": "purged",
            "message": "Project purge completed",
        })
    );
    assert!(
        database
            .query_opt(
                "SELECT id FROM projects WHERE id = $1::text::uuid",
                &[&PROJECT]
            )
            .unwrap()
            .is_none(),
        "the production adapter removes the purged project"
    );
    assert_eq!(
        database
            .query_one(
                "SELECT name FROM projects WHERE id = $1::text::uuid",
                &[&SIBLING]
            )
            .unwrap()
            .get::<_, String>(0),
        "Purge sibling"
    );

    for (id, status, outcome) in [(PERSONAL, 403, "protected"), (UNKNOWN, 404, "not_found")] {
        let (actual, response) = purge(id, Some(daemon.operator_key()));
        assert_eq!(actual, status, "{response}");
        assert_eq!(response["detail"]["status"], outcome);
    }
}
