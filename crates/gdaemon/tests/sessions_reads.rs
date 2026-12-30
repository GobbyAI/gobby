use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use gobby_chat::ws_heartbeat::{ChatRuntime, LiveConversation};
use gobby_core::admission::{Admission, Caller, Confinement};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::domain_error::DomainError;
use gobby_core::family::{ConfigEpoch, config_channel};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::{BoxFut, RouteFamily};
use gobby_daemon::front_door::FrontDoorState;
use gobby_daemon::front_door::sessions::{current_chat_policy, native_read_mount};
use gobby_sessions::SESSIONS;
use gobby_sessions::git_views::{CheckoutMode, CheckoutRead, CheckoutSession, Workspace};
use gobby_sessions::http::{ReadServices, read_router};
use gobby_sessions::model::{SessionRow, TaskRefs};
use gobby_sessions::owner::{CommitCountRead, ContextOverridesRead};
use gobby_sessions::ports::{
    AgentsRead, MemoryRead, PipelinesRead, ProjectScope, SessionVariablesRead, SkillsRead,
    TaskRead, VariableDefaultsRead, WebChatRead, WebChatResume, Worktree,
};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::{Map, Value, json};
use tower_service::Service;
use uuid::Uuid;

use super::fixture_database::migrated_database;

const PROJECT: Uuid = Uuid::from_u128(0x51000000_0000_4000_8000_000000000001);
const FOREIGN: Uuid = Uuid::from_u128(0x51000000_0000_4000_8000_000000000002);
const SESSION: Uuid = Uuid::from_u128(0x52000000_0000_4000_8000_000000000001);
const FOREIGN_SESSION: Uuid = Uuid::from_u128(0x52000000_0000_4000_8000_000000000002);
const CHILD: Uuid = Uuid::from_u128(0x52000000_0000_4000_8000_000000000003);
const PARENT: Uuid = Uuid::from_u128(0x52000000_0000_4000_8000_000000000004);
const USER: Uuid = Uuid::from_u128(0x53000000_0000_4000_8000_000000000001);
const MACHINE: Uuid = Uuid::from_u128(0x54000000_0000_4000_8000_000000000001);
const LOCAL_WORKTREE: Uuid = Uuid::from_u128(0x55000000_0000_4000_8000_000000000001);
const FOREIGN_WORKTREE: Uuid = Uuid::from_u128(0x55000000_0000_4000_8000_000000000002);

type Read<'a, T> = BoxFut<'a, Result<T, DomainError>>;

struct ReadFixture {
    pool: Arc<Pool>,
    local_checkout: PathBuf,
    foreign_checkout: PathBuf,
    foreign_reads: AtomicUsize,
    checkout_reads: AtomicUsize,
}

impl ReadFixture {
    fn note_scope(&self, ids: &[Uuid], scope: ProjectScope) {
        if ids.contains(&FOREIGN_SESSION) || scope != ProjectScope::Confined(PROJECT) {
            self.foreign_reads.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn checkouts(&self) -> usize {
        self.checkout_reads.load(Ordering::Relaxed)
    }

    fn assert_no_foreign_reads(&self) {
        assert_eq!(
            self.foreign_reads.load(Ordering::Relaxed),
            0,
            "foreign owner read"
        );
    }
}

impl TaskRead for ReadFixture {
    fn task_refs_by_session<'a>(
        &'a self,
        ids: &'a [Uuid],
        scope: ProjectScope,
    ) -> Read<'a, BTreeMap<Uuid, TaskRefs>> {
        Box::pin(async move {
            self.note_scope(ids, scope);
            Ok(ids
                .iter()
                .map(|id| {
                    let mut refs = if *id == PARENT { Vec::new() } else { vec![7] };
                    if *id == SESSION && scope != ProjectScope::Confined(PROJECT) {
                        refs.push(99);
                    }
                    (
                        *id,
                        TaskRefs {
                            claimed_task_refs: Some(Some(refs)),
                            created_task_refs: Some(Some(Vec::new())),
                            closed_task_refs: Some(Some(Vec::new())),
                        },
                    )
                })
                .collect())
        })
    }

    fn closed_task_count(&self, id: Uuid, scope: ProjectScope) -> Read<'_, i64> {
        Box::pin(async move {
            self.note_scope(&[id], scope);
            Ok(if scope == ProjectScope::Confined(PROJECT) {
                2
            } else {
                9
            })
        })
    }
}

impl AgentsRead for ReadFixture {
    fn active_run_sessions<'a>(&'a self, ids: &'a [Uuid]) -> Read<'a, Vec<Uuid>> {
        Box::pin(async move {
            self.note_scope(ids, ProjectScope::Confined(PROJECT));
            Ok(Vec::new())
        })
    }

    fn session_worktrees<'a>(
        &'a self,
        ids: &'a [Uuid],
        scope: ProjectScope,
    ) -> Read<'a, BTreeMap<Uuid, Worktree>> {
        Box::pin(async move {
            self.note_scope(ids, scope);
            Ok(ids
                .iter()
                .filter_map(|id| {
                    let (tree, project_id, path) = match *id {
                        CHILD => (LOCAL_WORKTREE, PROJECT, self.local_checkout.clone()),
                        SESSION => (FOREIGN_WORKTREE, FOREIGN, self.foreign_checkout.clone()),
                        _ => return None,
                    };
                    Some((
                        *id,
                        Worktree {
                            id: tree,
                            project_id,
                            machine_id: MACHINE,
                            path,
                        },
                    ))
                })
                .collect())
        })
    }
}

impl PipelinesRead for ReadFixture {
    fn active_execution_sessions<'a>(&'a self, ids: &'a [Uuid]) -> Read<'a, Vec<Uuid>> {
        Box::pin(async move {
            self.note_scope(ids, ProjectScope::Confined(PROJECT));
            Ok(Vec::new())
        })
    }
}

impl WebChatRead for ReadFixture {
    fn resume_candidates<'a>(
        &'a self,
        _: &'a [SessionRow],
    ) -> Read<'a, BTreeMap<Uuid, WebChatResume>> {
        Box::pin(async { Ok(BTreeMap::new()) })
    }
}

impl MemoryRead for ReadFixture {
    fn memories_created(&self, id: Uuid, scope: ProjectScope) -> Read<'_, i64> {
        Box::pin(async move {
            self.note_scope(&[id], scope);
            Ok(if scope == ProjectScope::Confined(PROJECT) {
                3
            } else {
                9
            })
        })
    }
}

impl SkillsRead for ReadFixture {
    fn skills_used(&self, id: Uuid, scope: ProjectScope) -> Read<'_, i64> {
        Box::pin(async move {
            self.note_scope(&[id], scope);
            Ok(if scope == ProjectScope::Confined(PROJECT) {
                2
            } else {
                9
            })
        })
    }
}

impl VariableDefaultsRead for ReadFixture {
    fn defaults<'a>(&'a self, row: &'a SessionRow) -> Read<'a, Map<String, Value>> {
        Box::pin(async move {
            self.note_scope(&[row.id], ProjectScope::Confined(PROJECT));
            Ok(Map::new())
        })
    }
}

impl SessionVariablesRead for ReadFixture {
    fn stored_variables(&self, id: Uuid) -> Read<'_, Map<String, Value>> {
        Box::pin(async move {
            self.note_scope(&[id], ProjectScope::Confined(PROJECT));
            Ok(Map::new())
        })
    }
}

impl CommitCountRead for ReadFixture {
    fn commit_count<'a>(&'a self, row: &'a SessionRow, scope: ProjectScope) -> Read<'a, i64> {
        Box::pin(async move {
            self.note_scope(&[row.id], scope);
            Ok(0)
        })
    }
}

impl ContextOverridesRead for ReadFixture {
    fn context_window_overrides(&self) -> Read<'_, Vec<(String, i32)>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

impl CheckoutRead for ReadFixture {
    fn isolated_workspace(
        &self,
        session: CheckoutSession,
        scope: ProjectScope,
    ) -> Read<'_, Vec<Workspace>> {
        Box::pin(async move {
            self.note_scope(&[session.id], scope);
            Ok((session.id == SESSION)
                .then(|| Workspace {
                    directory: self.foreign_checkout.clone(),
                    project_id: FOREIGN,
                    base_ref: "HEAD".into(),
                    mode: CheckoutMode::Worktree,
                    base_branch: None,
                    base_tip: None,
                })
                .into_iter()
                .collect())
        })
    }

    fn primary_checkout(&self, project: Uuid, _: Uuid) -> Read<'_, Option<PathBuf>> {
        Box::pin(async move {
            self.checkout_reads.fetch_add(1, Ordering::Relaxed);
            if project == FOREIGN {
                self.foreign_reads.fetch_add(1, Ordering::Relaxed);
            }
            Ok((project == PROJECT).then(|| self.local_checkout.clone()))
        })
    }
}

fn with_fixture(test: impl AsyncFnOnce(Arc<ReadFixture>)) {
    let url = database_url_for_tests().expect("DATABASE_URL names the isolated hub");
    let guard =
        check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None).expect("isolated hub");
    let database = migrated_database(&guard).expect("migrated reads fixture");
    connect_readwrite_without_grant(database.url()).expect("reads fixture connection").batch_execute(&format!(r"
INSERT INTO users (id, email, name, password_hash) VALUES ('{USER}', 'sessions-reads@example.test', 'Synthetic', 'synthetic');
INSERT INTO machines (id, hostname, owner_user_id) VALUES ('{MACHINE}', 'sessions-reads', '{USER}');
INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'read-home'), ('{FOREIGN}', 'read-away');
INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, updated_at) VALUES
    ('{SESSION}', 'home-linked-to-foreign', '{MACHINE}', 'codex', '{PROJECT}', 7, '2026-11-01T12:00:00Z'),
    ('{CHILD}', 'home-child', '{MACHINE}', 'codex', '{PROJECT}', 8, '2026-11-01T13:00:00Z'),
    ('{PARENT}', 'home-parent', '{MACHINE}', 'codex', '{PROJECT}', 9, '2026-11-01T11:00:00Z'),
    ('{FOREIGN_SESSION}', 'foreign', '{MACHINE}', 'codex', '{FOREIGN}', 7, '2026-11-01T14:00:00Z');
UPDATE sessions SET parent_session_id = '{PARENT}' WHERE id = '{CHILD}';
UPDATE sessions SET parent_session_id = '{FOREIGN_SESSION}' WHERE id = '{SESSION}';
")).expect("seed sessions across two projects and cross-project lineage");
    let local = tempfile::tempdir().expect("local checkout fixture");
    let foreign = tempfile::tempdir().expect("foreign checkout fixture");
    for directory in [local.path(), foreign.path()] {
        for args in [
            &["init", "-q"][..],
            &["commit", "--allow-empty", "-qm", "base"][..],
        ] {
            let mut git = Command::new("git");
            git.env_clear()
                .current_dir(directory)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "")
                .args([
                    "-c",
                    "user.name=Session Fixture",
                    "-c",
                    "user.email=session@example.test",
                    "-c",
                    "commit.gpgSign=false",
                ])
                .args(args);
            for name in ["PATH", "SystemRoot"] {
                if let Some(value) = std::env::var_os(name) {
                    git.env(name, value);
                }
            }
            let output = git.output().expect("disposable checkout command");
            assert!(
                output.status.success(),
                "disposable checkout setup: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
    std::fs::write(local.path().join("local.txt"), "local fixture content\n").expect("local file");
    std::fs::write(
        foreign.path().join("foreign.txt"),
        "foreign fixture content\n",
    )
    .expect("foreign file");
    let pool = Pool::build(
        database.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-sessions-reads".into(),
            acquire_timeout: Duration::from_secs(1),
        },
    )
    .expect("reads fixture pool");
    let fixture = Arc::new(ReadFixture {
        pool: Arc::new(pool),
        local_checkout: local.path().into(),
        foreign_checkout: foreign.path().into(),
        foreign_reads: AtomicUsize::new(0),
        checkout_reads: AtomicUsize::new(0),
    });
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("reads runtime")
        .block_on(test(fixture));
    database.teardown().expect("drop reads fixture database");
}

/// The read routes the family does not mount yet, over the fixture as every owner.
fn native_router(fixture: Arc<ReadFixture>) -> Router {
    read_router(Arc::new(ReadServices {
        pool: Arc::clone(&fixture.pool),
        serving_machine: MACHINE,
        agents: fixture.clone(),
        tasks: fixture.clone(),
        pipelines: fixture.clone(),
        web_chat: fixture.clone(),
        memory: fixture.clone(),
        skills: fixture.clone(),
        variable_defaults: fixture.clone(),
        variables: fixture.clone(),
        commits: fixture.clone(),
        overrides: fixture.clone(),
        checkouts: fixture,
    }))
}

async fn get(router: &Router, uri: &str) -> (StatusCode, Value) {
    let caller = Caller::BrowserConfined(Confinement {
        user_id: USER.to_string(),
        project_id: PROJECT.to_string(),
        session_id: None,
        run_id: None,
        expires_at: i64::MAX,
    });
    get_as(router, uri, caller).await
}

async fn get_as(router: &Router, uri: &str, caller: Caller) -> (StatusCode, Value) {
    let request = Request::builder()
        .uri(uri)
        .extension(Admission::Admitted(caller))
        .body(Body::empty())
        .expect("reads request");
    let (head, body) = router
        .clone()
        .call(request)
        .await
        .expect("reads router")
        .into_parts();
    let bytes = to_bytes(body, usize::MAX)
        .await
        .expect("reads response bytes");
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).expect("reads response JSON")
    };
    (head.status, body)
}

#[test]
fn native_read_mount_serves_detail_and_tracks_live_chat_inputs() {
    assert_eq!(
        <_ as RouteFamily<FrontDoorState>>::default_backend(&SESSIONS),
        RouteBackend::Proxy
    );
    with_fixture(async |fixture| {
        let (publisher, config) = config_channel(ConfigEpoch::unpublished());
        let policy = current_chat_policy(config.clone());
        assert!(policy().is_empty(), "no sandbox policy has been published");
        publisher
            .reload(|| async {
                Ok::<_, std::convert::Infallible>(ConfigEpoch {
                    revision: 1,
                    active_values: Arc::default(),
                })
            })
            .await
            .expect("publish the default sandbox policy");
        // Python web_chat_sandbox_policy_hash for the default and reloaded policies.
        const DEFAULT: &str = "7b6190a4ce41a95f7bd3aa3b39d8abb6ebbea23ebeaf2af87e472b9c7f5b57b3";
        const RELOADED: &str = "15583f7525eeb725217d44466ef8c9c1e7ac12de63a6ce057f4353816119fa98";
        assert_eq!(policy().as_ref(), DEFAULT);
        let chat = Arc::new(ChatRuntime::default());
        let router = native_read_mount(&fixture.pool, MACHINE, Arc::clone(&chat), config);
        let (status, body) = get(&router, &format!("/api/sessions/{CHILD}")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], "success");
        assert_eq!(body["session"]["id"], json!(CHILD));
        assert_eq!(body["session"]["project_id"], json!(PROJECT));
        assert_eq!(body["session"]["external_id"], "home-child");
        assert_eq!(body["session"]["tasks_closed"], 0);

        fixture
            .pool
            .transaction(None, async |tx| {
                tx.execute(
                    "UPDATE sessions SET session_type = 'web_chat', source = 'grok', \
                     sandbox_policy_hash = $1 WHERE id = $2",
                    &[&DEFAULT, &CHILD],
                )
                .await?;
                Ok::<_, gobby_core::postgres_pool::TransactionError>(())
            })
            .await
            .expect("seed a resumable chat");
        let uri = "/api/sessions?include_resumability=true&source=grok";
        let (status, body) = get(&router, uri).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["sessions"][0]["id"], json!(CHILD));
        assert_eq!(body["sessions"][0]["acp"]["capabilities"]["resume"], false);
        let values = json!({
            "web_chat_sandbox.allow_network": true,
            "web_chat_sandbox.extra_read_paths": ["/fixture/雪"],
        });
        publisher
            .reload(|| async {
                Ok::<_, std::convert::Infallible>(ConfigEpoch {
                    revision: 2,
                    active_values: Arc::new(values.as_object().expect("policy values").clone()),
                })
            })
            .await
            .expect("publish the new sandbox policy");
        assert_eq!(policy().as_ref(), RELOADED);
        let (status, body) = get(&router, uri).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["sessions"], json!([]), "the stored policy is stale");

        fixture
            .pool
            .transaction(None, async |tx| {
                tx.execute(
                    "UPDATE sessions SET sandbox_policy_hash = $1 WHERE id = $2",
                    &[&RELOADED, &CHILD],
                )
                .await?;
                Ok::<_, gobby_core::postgres_pool::TransactionError>(())
            })
            .await
            .expect("match the active policy");
        let (status, body) = get(&router, uri).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["sessions"][0]["id"], json!(CHILD));
        chat.register_conversation(
            "fixture-chat".into(),
            LiveConversation {
                project_id: PROJECT.to_string(),
                session_id: CHILD.to_string(),
                last_activity: chrono::DateTime::UNIX_EPOCH,
            },
        );
        let (status, body) = get(&router, uri).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body["sessions"],
            json!([]),
            "the shared runtime holds the chat"
        );
    });
}

#[test]
fn native_read_mount_hides_foreign_detail() {
    with_fixture(async |fixture| {
        let (_, config) = config_channel(ConfigEpoch::unpublished());
        let router = native_read_mount(&fixture.pool, MACHINE, Arc::default(), config);
        let (status, body) = get(&router, &format!("/api/sessions/{FOREIGN_SESSION}")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, json!({"detail": "Session not found"}));
    });
}

#[test]
fn operator_list_includes_stored_parent_separately_from_live_ancestor() {
    with_fixture(async |fixture| {
        fixture
            .pool
            .transaction(None, async |tx| {
                tx.execute(
                    "UPDATE sessions SET status = 'expired', parent_session_id = $2 WHERE id = $1",
                    &[&PARENT, &FOREIGN_SESSION],
                )
                .await?;
                Ok::<_, gobby_core::postgres_pool::TransactionError>(())
            })
            .await
            .expect("seed an expired direct parent with a live ancestor");
        let router = native_router(fixture);
        let caller = Caller::ApiKey {
            user_id: USER.to_string(),
            machine_id: MACHINE.to_string(),
            key_id: "synthetic-operator".to_owned(),
        };
        let (status, body) = get_as(&router, "/api/sessions", caller).await;
        assert_eq!(status, StatusCode::OK, "operator list: {body}");
        let rows = body["sessions"].as_array().expect("operator rows");
        let child = rows
            .iter()
            .find(|row| row["id"] == json!(CHILD))
            .expect("child row");
        assert_eq!(child["parent_session_id"], json!(FOREIGN_SESSION));
        assert_eq!(child.get("stored_parent_session_id"), Some(&json!(PARENT)));
        let root = rows
            .iter()
            .find(|row| row["id"] == json!(FOREIGN_SESSION))
            .expect("root row");
        assert_eq!(root.get("stored_parent_session_id"), Some(&Value::Null));
    });
}

#[test]
fn browser_list_omits_stored_cross_project_parent() {
    with_fixture(async |fixture| {
        let router = native_router(fixture);
        let (status, confined) = get(&router, "/api/sessions").await;
        assert_eq!(status, StatusCode::OK, "confined list: {confined}");
        let row = |body: &Value| {
            body["sessions"]
                .as_array()
                .expect("browser rows")
                .iter()
                .find(|row| row["id"] == json!(SESSION))
                .expect("cross-project child")
                .clone()
        };
        let confined_row = row(&confined);
        assert_eq!(confined_row["parent_session_id"], Value::Null);
        assert!(confined_row.get("stored_parent_session_id").is_none());

        let caller = Caller::Browser {
            user_id: USER.to_string(),
        };
        let (status, unconfined) = get_as(&router, "/api/sessions", caller).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "unconfined browser list: {unconfined}"
        );
        let browser_row = row(&unconfined);
        assert_eq!(browser_row["parent_session_id"], json!(FOREIGN_SESSION));
        assert!(browser_row.get("stored_parent_session_id").is_none());
    });
}

#[test]
fn confined_reads_hide_foreign_object_and_checkout() {
    with_fixture(async |fixture| {
        let router = native_router(Arc::clone(&fixture));
        for id in [FOREIGN_SESSION, SESSION] {
            let (status, body) = get(&router, &format!("/api/sessions/{id}/changes")).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "foreign checkout: {body}");
            assert_eq!(fixture.checkouts(), 0);
        }
        fixture.assert_no_foreign_reads();
        let (status, body) = get(&router, &format!("/api/sessions/{CHILD}/changes")).await;
        assert_eq!(status, StatusCode::OK, "local checkout: {body}");
        assert_eq!(body["checkout_mode"], json!("none"));
        assert_eq!(body["files"], json!([{"path":"local.txt","status":"W"}]));
        fixture.assert_no_foreign_reads();
    });
}

#[test]
fn confined_list_preserves_local_rows_only() {
    with_fixture(async |fixture| {
        let router = native_router(Arc::clone(&fixture));
        let (status, body) = get(&router, "/api/sessions?limit=2").await;
        assert_eq!(status, StatusCode::OK, "local project list: {body}");
        assert_eq!(body["count"], json!(2));
        assert_eq!(body["sessions"][0]["id"], json!(CHILD));
        assert_eq!(body["sessions"][1]["id"], json!(SESSION));
        for row in body["sessions"].as_array().expect("local rows") {
            assert_eq!(row["project_id"], json!(PROJECT));
            assert_eq!(row["ref"], json!(format!("read-home#{}", row["seq_num"])));
            assert!(row.get("project_name").is_none(), "project name key: {row}");
        }
        assert_eq!(
            body["next_cursor"],
            json!({"id":SESSION,"updated_at":"2026-11-01T12:00:00+00:00"})
        );
        let before = fixture.pool.status().size;
        let (status, _) = get(&router, &format!("/api/sessions?project_id={FOREIGN}")).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(fixture.pool.status().size, before);
        fixture.assert_no_foreign_reads();
    });
}

#[test]
fn confined_enrichment_omits_foreign_refs_counts_and_worktree() {
    with_fixture(async |fixture| {
        let router = native_router(Arc::clone(&fixture));
        let (status, body) = get(&router, "/api/sessions?limit=2").await;
        assert_eq!(status, StatusCode::OK, "local project list: {body}");
        let rows = body["sessions"].as_array().expect("session rows");
        assert_eq!(rows[0]["id"], json!(CHILD));
        assert_eq!(rows[0]["parent_session_id"], json!(PARENT));
        assert_eq!(rows[0]["worktree_id"], json!(LOCAL_WORKTREE));
        assert_eq!(rows[1]["id"], json!(SESSION));
        assert!(rows[1]["parent_session_id"].is_null());
        assert!(rows[1]["worktree_id"].is_null());
        assert_eq!(rows[1]["claimed_task_refs"], json!([7]));

        let (status, body) = get(&router, &format!("/api/sessions/{SESSION}")).await;
        assert_eq!(status, StatusCode::OK, "visible session detail: {body}");
        let session = &body["session"];
        assert_eq!(session["id"], json!(SESSION));
        assert_eq!(session["claimed_task_refs"], json!([7]));
        assert_eq!(session["tasks_closed"], json!(2));
        assert_eq!(session["memories_created"], json!(3));
        assert_eq!(session["skills_used"], json!(2));
        assert!(session["worktree_id"].is_null());
        assert!(session["parent_session_id"].is_null());
        fixture.assert_no_foreign_reads();
        assert_eq!(fixture.checkouts(), 0);
    });
}
