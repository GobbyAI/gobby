//! The daemon's composition of the Sessions read owners, driven through the read router.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use gobby_chat::resume_read::ChatResumeObservations;
use gobby_chat::ws_heartbeat::{ChatRuntime, LiveConversation};
use gobby_core::admission::{Admission, Caller, Confinement};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_daemon::front_door::sessions::read_services_with_chat;
use gobby_sessions::http::read_router;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::Value;
use tower_service::Service;
use uuid::Uuid;

use super::fixture_database::migrated_database;

const HOME: Uuid = Uuid::from_u128(0x61000000_0000_4000_8000_000000000001);
const AWAY: Uuid = Uuid::from_u128(0x61000000_0000_4000_8000_000000000002);
const SESSION: Uuid = Uuid::from_u128(0x62000000_0000_4000_8000_000000000001);
const OTHER: Uuid = Uuid::from_u128(0x62000000_0000_4000_8000_000000000002);
const HOME_TASK: Uuid = Uuid::from_u128(0x63000000_0000_4000_8000_000000000001);
const AWAY_TASK: Uuid = Uuid::from_u128(0x63000000_0000_4000_8000_000000000002);
const CLAIMED_TASK: Uuid = Uuid::from_u128(0x63000000_0000_4000_8000_000000000003);
const USER: Uuid = Uuid::from_u128(0x64000000_0000_4000_8000_000000000001);
const MACHINE: Uuid = Uuid::from_u128(0x65000000_0000_4000_8000_000000000001);

/// One composed value serves the detail route: the stored override reaches the window,
/// its last good read survives a later bad row, and the closed count is Python's
/// (`lifecycle.py:47-56`): the session's `closed` links from any project, even for a
/// caller confined to the session's own project.
#[test]
fn sessions_read_services_compose_the_detail_owners() -> anyhow::Result<()> {
    let url = database_url_for_tests().expect("DATABASE_URL names the isolated hub");
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let database = migrated_database(&guard)?;
    let mut client = connect_readwrite_without_grant(database.url())?;
    client.batch_execute(&format!(
        r"
INSERT INTO users (id, email, name, password_hash) VALUES ('{USER}', 'sessions-compose@example.test', 'Synthetic', 'synthetic');
INSERT INTO machines (id, hostname, owner_user_id) VALUES ('{MACHINE}', 'sessions-compose', '{USER}');
INSERT INTO projects (id, name) VALUES ('{HOME}', 'compose-home'), ('{AWAY}', 'compose-away');
INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, model, session_type) VALUES
    ('{SESSION}', 'compose-session', '{MACHINE}', 'codex', '{HOME}', 1, 'synthetic-composed-model-v1', 'web_chat'),
    ('{OTHER}', 'compose-other', '{MACHINE}', 'codex', '{HOME}', 2, NULL, 'terminal');
INSERT INTO tasks (id, project_id, title, seq_num) VALUES
    ('{HOME_TASK}', '{HOME}', 'Synthetic home task', 1),
    ('{AWAY_TASK}', '{AWAY}', 'Synthetic away task', 1),
    ('{CLAIMED_TASK}', '{HOME}', 'Synthetic claimed task', 2);
INSERT INTO session_tasks (session_id, task_id, action) VALUES
    ('{SESSION}', '{HOME_TASK}', 'closed'),
    ('{SESSION}', '{AWAY_TASK}', 'closed'),
    ('{SESSION}', '{CLAIMED_TASK}', 'claimed'),
    ('{OTHER}', '{HOME_TASK}', 'closed');
INSERT INTO config_store (key, value) VALUES ('context_window_overrides.synthetic-composed', '4321');
"
    ))?;
    let pool = Arc::new(Pool::build(
        database.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-sessions-compose".into(),
            acquire_timeout: Duration::from_secs(1),
        },
    )?);
    let chat = Arc::new(ChatRuntime::default());
    chat.register_conversation(
        "compose-session".into(),
        LiveConversation {
            project_id: HOME.to_string(),
            session_id: SESSION.to_string(),
            last_activity: chrono::DateTime::UNIX_EPOCH,
        },
    );
    let services = read_services_with_chat(
        &pool,
        MACHINE,
        chat,
        Arc::new(|| "current".into()),
        Arc::new(|_| ChatResumeObservations::default()),
    );
    assert!(Arc::ptr_eq(&services.pool, &pool), "the serve pool itself");
    assert_eq!(
        services.serving_machine, MACHINE,
        "the machine it was given"
    );
    let router = read_router(Arc::new(services));

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let uri = format!("/api/sessions/{SESSION}");
    let (status, first) = runtime.block_on(get(&router, &uri));
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(
        first["session"]["context_window"], 4321,
        "the stored override"
    );

    client.batch_execute(
        "INSERT INTO config_store (key, value) VALUES ('context_window_overrides.x.y', '1')",
    )?;
    let (status, second) = runtime.block_on(get(&router, &uri));
    assert_eq!(status, StatusCode::OK, "{second}");
    assert_eq!(
        second["session"]["context_window"], 4321,
        "a bad row keeps the last good read of the one composed reader"
    );
    assert_eq!(
        second["session"]["tasks_closed"], 2,
        "closed links from both projects; not the claim, not another session's"
    );

    let (status, list) = runtime.block_on(get(&router, "/api/sessions?include_resumability=true"));
    assert_eq!(status, StatusCode::OK, "{list}");
    let ids: Vec<_> = list["sessions"]
        .as_array()
        .expect("resume rows")
        .iter()
        .map(|row| row["id"].as_str().expect("session id"))
        .collect();
    assert_eq!(
        ids,
        [OTHER.to_string()],
        "the runtime-held session is excluded"
    );

    drop(router);
    drop(pool);
    drop(client);
    database.teardown()?;
    Ok(())
}

#[test]
fn sessions_resumability_filters_active_pipeline_executions() -> anyhow::Result<()> {
    let url = database_url_for_tests().expect("DATABASE_URL names the isolated hub");
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let database = migrated_database(&guard)?;
    let idle = Uuid::new_v4();
    let terminal = Uuid::new_v4();
    let pending = Uuid::new_v4();
    let running = Uuid::new_v4();
    let approval = Uuid::new_v4();
    let foreign = Uuid::new_v4();
    let foreign_idle = Uuid::new_v4();
    {
        let mut client = connect_readwrite_without_grant(database.url())?;
        client.batch_execute(&format!(
            r"
INSERT INTO users (id, email, name, password_hash)
VALUES ('{USER}', 'sessions-resumability@example.test', 'Synthetic', 'synthetic');
INSERT INTO machines (id, hostname, owner_user_id)
VALUES ('{MACHINE}', 'sessions-resumability', '{USER}');
INSERT INTO projects (id, name) VALUES ('{HOME}', 'home'), ('{AWAY}', 'away');
INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num)
SELECT id::uuid, id, '{MACHINE}', 'codex', project_id::uuid, seq
FROM (VALUES ('{idle}', '{HOME}', 1), ('{terminal}', '{HOME}', 2),
             ('{pending}', '{HOME}', 3), ('{running}', '{HOME}', 4),
             ('{approval}', '{HOME}', 5), ('{foreign}', '{AWAY}', 1),
             ('{foreign_idle}', '{AWAY}', 2)) AS rows(id, project_id, seq);
INSERT INTO pipeline_executions (id, pipeline_name, project_id, status, session_id)
SELECT gen_random_uuid(), 'synthetic-flow', project_id::uuid, status, session_id::uuid
FROM (VALUES ('{HOME}', 'completed', '{terminal}'), ('{HOME}', 'pending', '{pending}'),
             ('{HOME}', 'running', '{running}'), ('{HOME}', 'running', '{running}'),
             ('{HOME}', 'completed', '{running}'), ('{HOME}', 'waiting_approval', '{approval}'),
             ('{AWAY}', 'running', '{foreign}')) AS rows(project_id, status, session_id);
"
        ))?;
    }

    let pool = Arc::new(Pool::build(
        database.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-sessions-resumability".into(),
            acquire_timeout: Duration::from_secs(1),
        },
    )?);
    let router = read_router(Arc::new(read_services_with_chat(
        &pool,
        MACHINE,
        Arc::new(ChatRuntime::default()),
        Arc::new(|| "current".into()),
        Arc::new(|_| ChatResumeObservations::default()),
    )));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let (status, list) = runtime.block_on(get(&router, "/api/sessions?include_resumability=true"));
    assert_eq!(status, StatusCode::OK, "{list}");
    let mut ids: Vec<_> = list["sessions"]
        .as_array()
        .expect("resume rows")
        .iter()
        .map(|row| row["id"].as_str().expect("session id"))
        .collect();
    ids.sort_unstable();
    let mut expected = [idle.to_string(), terminal.to_string()];
    expected.sort_unstable();
    assert_eq!(ids, expected, "only resumable home sessions");

    drop(router);
    drop(pool);
    database.teardown()?;
    Ok(())
}

async fn get(router: &Router, uri: &str) -> (StatusCode, Value) {
    let caller = Caller::BrowserConfined(Confinement {
        user_id: USER.to_string(),
        project_id: HOME.to_string(),
        session_id: None,
        run_id: None,
        expires_at: i64::MAX,
    });
    let request = Request::builder()
        .uri(uri)
        .extension(Admission::Admitted(caller))
        .body(Body::empty())
        .expect("compose request");
    let (head, body) = router
        .clone()
        .call(request)
        .await
        .expect("compose router")
        .into_parts();
    let bytes = to_bytes(body, usize::MAX)
        .await
        .expect("compose response bytes");
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).expect("compose response JSON")
    };
    (head.status, body)
}
