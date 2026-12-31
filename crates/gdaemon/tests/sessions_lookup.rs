//! Native Sessions lookup contracts over synthetic callers and isolated hub rows.

use std::io::Read;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use chrono::{DateTime, Utc};
use gobby_core::admission::{Admission, AgentClaims, Caller, Confinement};
use gobby_core::family::Extensions;
use gobby_core::json::{Json, RAW_CANONICAL, dumps};
use gobby_core::mcp::{ToolContext, ToolRegistry};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_daemon::front_door::cors::CorsPolicy;
use gobby_daemon::hook_rule_queries::{
    HookRuleSessionQueries, HookRuleTaskQueries, bind_hook_transcript_evidence,
};
use gobby_daemon::mcp::registry_hook::{ServeDeps, production_registry};
use gobby_sessions::model::SessionRow;
use gobby_sessions::ports::ProjectScope;
use gobby_sessions::stop;
use gobby_sessions::store::{RowLock, SessionSelector, session_rows};
use gobby_sessions::transcripts::raw_read::TranscriptRoots;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use gobby_workflows::condition::HelperError;
use gobby_workflows::condition::rule_queries::{
    SessionQueries, SessionRecord, SessionRole, TaskQueries, TaskRecord,
};
use gobby_workflows::evidence::{ReverseRequest, SuffixRequest, TranscriptEvidenceReads};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower_service::Service;

use super::fixture_database::migrated_database;

#[path = "sessions_lookup/rule_reads.rs"]
mod rule_reads;
#[path = "sessions_lookup/task_pass.rs"]
mod task_pass;

const PROJECT: &str = "51000000-0000-4000-8000-000000000001";
const AWAY: &str = "51000000-0000-4000-8000-000000000002";
const SESSION: &str = "52000000-0000-4000-8000-000000000001";
const AWAY_SESSION: &str = "52000000-0000-4000-8000-000000000002";
const HOME_PARENT: &str = "52000000-0000-4000-8000-000000000004";
const HOME_CHILD: &str = "52000000-0000-4000-8000-000000000005";
const USER: &str = "53000000-0000-4000-8000-000000000001";
const MACHINE: &str = "54000000-0000-4000-8000-000000000001";
const CURRENT: &str = "/api/sessions/find_current";
const TERMINAL: &str = "/api/sessions/find_by_terminal_context";
const ORIGIN: &str = "http://localhost:5173";
const MCP_SERVER: &str = "gobby-sessions";
const RECORDINGS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/contracts/v3/");

fn test_registry(pool: Arc<Pool>) -> ToolRegistry {
    production_registry(&mut ServeDeps {
        composer_release: None,
        pool,
        services: &mut Extensions::new(),
        #[cfg(unix)]
        worker_ops: gobby_daemon::lifecycle::worker_ops::WorkerOps::new(
            tokio::sync::watch::channel(None).1,
        ),
    })
    .expect("production MCP registry")
}

fn recording(name: &str) -> Value {
    let bytes = std::fs::read(format!("{RECORDINGS}{name}.json")).expect("Sessions recording");
    serde_json::from_slice(&bytes).expect("valid Session recording")
}

fn key() -> Caller {
    Caller::ApiKey {
        user_id: USER.into(),
        machine_id: MACHINE.into(),
        key_id: "synthetic".into(),
    }
}

fn confined() -> Caller {
    Caller::BrowserConfined(Confinement {
        user_id: USER.into(),
        project_id: PROJECT.into(),
        session_id: None,
        run_id: None,
        expires_at: i64::MAX,
    })
}

fn agent() -> Caller {
    Caller::Agent(AgentClaims {
        kind: "session".into(),
        session_id: SESSION.into(),
        project_id: PROJECT.into(),
        machine_id: MACHINE.into(),
        agent_run_id: None,
        managed_execution_id: None,
        iat: 0,
        exp: i64::MAX,
    })
}

fn fixture(duplicate: bool, test: impl AsyncFnOnce(Arc<Pool>)) {
    let seed = if duplicate {
        format!(
            "DROP INDEX idx_sessions_unique;
            INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num)
            VALUES ('52000000-0000-4000-8000-000000000003', 'lookup-twin', '{MACHINE}', 'claude', '{PROJECT}', 2);"
        )
    } else {
        String::new()
    };
    seeded(&seed, test);
}

#[test]
fn hook_rule_session_queries_resolve_within_admitted_project() {
    fixture(false, async |pool| {
        let mut queries = HookRuleSessionQueries::new(
            &pool,
            ProjectScope::Confined(PROJECT.parse().expect("fixture project UUID")),
        );
        let expected = SessionRecord {
            id: SESSION.to_owned(),
            project_id: Some(PROJECT.to_owned()),
            source: Some("claude".to_owned()),
            parent_id: None,
            agent_run_id: None,
            agent_depth: 0,
        };
        assert_eq!(
            queries.session("#1", None).await,
            Ok(Some(expected.clone()))
        );
        assert_eq!(
            queries.session("lookup-twin", Some(PROJECT)).await,
            Ok(Some(expected))
        );
        assert_eq!(queries.session(AWAY_SESSION, None).await, Ok(None));
        assert_eq!(queries.session("lookup-away#1", None).await, Ok(None));
        assert_eq!(queries.session("#1", Some(AWAY)).await, Ok(None));
    });
}

#[test]
fn hook_rule_session_queries_separate_misses_from_unavailable_reads() {
    fixture(false, async |pool| {
        let mut queries = HookRuleSessionQueries::new(&pool, ProjectScope::Unconfined);
        assert_eq!(
            queries.session("missing-fixture", Some(PROJECT)).await,
            Ok(None)
        );
        assert_eq!(
            queries.session("#1", Some("invalid-project")).await,
            Err(HelperError::Exception)
        );
        assert_eq!(
            queries.live_terminal(SESSION).await,
            Err(HelperError::UnavailableReader)
        );
    });
}

#[test]
fn hook_rule_stop_signal_reads_pending_without_acknowledging() {
    fixture(false, async |pool| {
        let mut queries = HookRuleSessionQueries::new(
            &pool,
            ProjectScope::Confined(PROJECT.parse().expect("fixture project UUID")),
        );
        let requested_at = DateTime::<Utc>::from_timestamp(1_700_000_000, 0).unwrap();
        let acknowledged_at = DateTime::<Utc>::from_timestamp(1_700_000_001, 0).unwrap();
        let pending = stop::signal_stop(&pool, SESSION, "fixture", None, requested_at)
            .await
            .unwrap();

        assert_eq!(queries.has_pending_stop_signal(SESSION).await, Ok(true));
        assert_eq!(
            stop::get_signal(&pool, SESSION).await.unwrap(),
            Some(pending)
        );

        assert!(
            stop::acknowledge(&pool, SESSION, acknowledged_at)
                .await
                .unwrap()
        );
        assert_eq!(queries.has_pending_stop_signal(SESSION).await, Ok(false));

        assert!(stop::clear(&pool, SESSION).await.unwrap());
        assert_eq!(queries.has_pending_stop_signal(SESSION).await, Ok(false));
    });
}

#[test]
fn hook_rule_stop_signal_respects_the_admitted_project() {
    fixture(false, async |pool| {
        let requested_at = DateTime::<Utc>::from_timestamp(1_700_000_000, 0).unwrap();
        let pending = stop::signal_stop(&pool, AWAY_SESSION, "fixture", None, requested_at)
            .await
            .unwrap();
        let mut confined = HookRuleSessionQueries::new(
            &pool,
            ProjectScope::Confined(PROJECT.parse().expect("fixture project UUID")),
        );
        let mut unconfined = HookRuleSessionQueries::new(&pool, ProjectScope::Unconfined);

        assert_eq!(
            confined.has_pending_stop_signal(AWAY_SESSION).await,
            Ok(false)
        );
        assert_eq!(
            unconfined.has_pending_stop_signal(AWAY_SESSION).await,
            Ok(true)
        );
        assert_eq!(
            stop::get_signal(&pool, AWAY_SESSION).await.unwrap(),
            Some(pending)
        );
        assert_eq!(
            unconfined
                .has_pending_stop_signal("not-a-session-uuid")
                .await,
            Err(HelperError::Seam),
        );
    });
}

#[test]
fn hook_rule_stop_signal_uses_project_at_read_time() {
    let seed = format!(
        "UPDATE sessions SET external_id = 'lookup-away-only' WHERE id = '{AWAY_SESSION}';"
    );
    seeded(&seed, async |pool| {
        let requested_at = DateTime::<Utc>::from_timestamp(1_700_000_000, 0).unwrap();
        let pending = stop::signal_stop(&pool, SESSION, "fixture", None, requested_at)
            .await
            .unwrap();
        let mut confined = HookRuleSessionQueries::new(
            &pool,
            ProjectScope::Confined(PROJECT.parse().expect("fixture project UUID")),
        );
        let before_move = confined.session(SESSION, None).await.unwrap().unwrap();
        assert_eq!(before_move.project_id.as_deref(), Some(PROJECT));

        let moved = pool
            .get()
            .await
            .unwrap()
            .execute(
                "UPDATE sessions SET project_id = $1::text::uuid, seq_num = 2
                 WHERE id = $2::text::uuid",
                &[&AWAY, &SESSION],
            )
            .await
            .unwrap();
        assert_eq!(moved, 1);

        assert_eq!(confined.has_pending_stop_signal(SESSION).await, Ok(false));
        assert_eq!(
            stop::get_signal(&pool, SESSION).await.unwrap(),
            Some(pending)
        );
    });
}

#[test]
fn hook_rule_session_role_reads_stored_json_within_scope() {
    let seed = format!(
        "INSERT INTO session_variables (session_id, variables) VALUES
         ('{SESSION}', jsonb_build_object('_agent_type', 'fixture-role'::text)),
         ('{AWAY_SESSION}', jsonb_build_object('_agent_type', 7));
         INSERT INTO session_variable_defaults (id, project_id, name, default_value, source)
         VALUES ('55000000-0000-4000-8000-000000000001', '{PROJECT}',
                 '_agent_type', to_jsonb('fixture-default'::text), 'project');"
    );
    seeded(&seed, async |pool| {
        let mut confined = HookRuleSessionQueries::new(
            &pool,
            ProjectScope::Confined(PROJECT.parse().expect("fixture project UUID")),
        );
        let mut unconfined = HookRuleSessionQueries::new(&pool, ProjectScope::Unconfined);

        assert_eq!(
            confined.role(SESSION).await,
            Ok(SessionRole::Admitted(Some(json!("fixture-role"))))
        );
        assert_eq!(
            confined.role(AWAY_SESSION).await,
            Ok(SessionRole::Unavailable)
        );
        assert_eq!(
            unconfined.role(AWAY_SESSION).await,
            Ok(SessionRole::Admitted(Some(json!(7))))
        );
    });
}

#[test]
fn hook_rule_session_role_is_unavailable_for_an_unknown_session() {
    fixture(false, async |pool| {
        let mut unconfined = HookRuleSessionQueries::new(&pool, ProjectScope::Unconfined);

        assert_eq!(
            unconfined
                .role("52000000-0000-4000-8000-0000000000ff")
                .await,
            Ok(SessionRole::Unavailable)
        );
    });
}

#[test]
fn hook_rule_session_role_uses_project_at_read_time() {
    let seed = format!(
        "UPDATE sessions SET external_id = 'lookup-away-only' WHERE id = '{AWAY_SESSION}';
         INSERT INTO session_variables (session_id, variables) VALUES
         ('{SESSION}', jsonb_build_object('_agent_type', 'fixture-role'::text));"
    );
    seeded(&seed, async |pool| {
        let mut confined = HookRuleSessionQueries::new(
            &pool,
            ProjectScope::Confined(PROJECT.parse().expect("fixture project UUID")),
        );
        let mut unconfined = HookRuleSessionQueries::new(&pool, ProjectScope::Unconfined);
        let before_move = confined.session(SESSION, None).await.unwrap().unwrap();
        assert_eq!(before_move.project_id.as_deref(), Some(PROJECT));

        let moved = pool
            .get()
            .await
            .unwrap()
            .execute(
                "UPDATE sessions SET project_id = $1::text::uuid, seq_num = 2
                 WHERE id = $2::text::uuid",
                &[&AWAY, &SESSION],
            )
            .await
            .unwrap();
        assert_eq!(moved, 1);

        assert_eq!(
            unconfined.role(SESSION).await,
            Ok(SessionRole::Admitted(Some(json!("fixture-role"))))
        );
        assert_eq!(confined.role(SESSION).await, Ok(SessionRole::Unavailable));
    });
}

#[test]
fn hook_rule_session_role_uses_project_default_until_explicitly_unset() {
    let seed = format!(
        "INSERT INTO session_variable_defaults (id, project_id, name, default_value, source)
         VALUES ('55000000-0000-4000-8000-000000000001', '{PROJECT}',
                 '_agent_type', to_jsonb('fixture-default'::text), 'project');"
    );
    seeded(&seed, async |pool| {
        let mut unconfined = HookRuleSessionQueries::new(&pool, ProjectScope::Unconfined);
        let mut confined = HookRuleSessionQueries::new(
            &pool,
            ProjectScope::Confined(PROJECT.parse().expect("fixture project UUID")),
        );
        let roles = (unconfined.role(SESSION).await, confined.role(SESSION).await);
        let expected = SessionRole::Admitted(Some(json!("fixture-default")));
        assert_eq!(roles, (Ok(expected.clone()), Ok(expected)));
        assert_eq!(
            unconfined.role(AWAY_SESSION).await,
            Ok(SessionRole::Admitted(None))
        );

        pool.get()
            .await
            .unwrap()
            .execute(
                "INSERT INTO session_variables (session_id, variables)
                 VALUES ($1::text::uuid, jsonb_build_object('_agent_type', NULL::text))",
                &[&SESSION],
            )
            .await
            .unwrap();
        let roles = (unconfined.role(SESSION).await, confined.role(SESSION).await);
        let expected = SessionRole::Admitted(None);
        assert_eq!(roles, (Ok(expected.clone()), Ok(expected)));
    });
}

#[test]
fn hook_rule_session_role_is_absent_without_stored_value_or_default() {
    fixture(false, async |pool| {
        let mut unconfined = HookRuleSessionQueries::new(&pool, ProjectScope::Unconfined);
        let mut confined = HookRuleSessionQueries::new(
            &pool,
            ProjectScope::Confined(PROJECT.parse().expect("fixture project UUID")),
        );
        let roles = (unconfined.role(SESSION).await, confined.role(SESSION).await);
        let expected = SessionRole::Admitted(None);
        assert_eq!(roles, (Ok(expected.clone()), Ok(expected)));
    });
}

async fn transcript_session_row(pool: &Pool, session: &str) -> SessionRow {
    let id = session.parse().expect("fixture session UUID");
    pool.transaction(None, async |txn| {
        session_rows(txn, SessionSelector::SessionIds(&[id]), RowLock::None).await
    })
    .await
    .expect("read fixture session")
    .pop()
    .expect("fixture session exists")
}

#[test]
fn hook_rule_transcript_evidence_opens_only_the_bound_scope() {
    fixture(false, async |pool| {
        let root = tempfile::tempdir().expect("transcript root");
        let path = root.path().join("session.jsonl");
        let other = root.path().join("other.jsonl");
        let bytes = b"{\"type\":\"user\"}\n";
        std::fs::write(&path, bytes).expect("write transcript");
        std::fs::write(&other, b"{}\n").expect("write alternate transcript");
        let roots = TranscriptRoots {
            transcript_roots: &[root.path().to_path_buf()],
            archive_dir: root.path(),
        };
        let mut row = transcript_session_row(&pool, SESSION).await;
        let path_text = path.to_str().expect("fixture path is UTF-8");
        row.transcript_path = Some(path_text.to_owned());
        let bound = bind_hook_transcript_evidence(
            ProjectScope::Confined(row.project_id),
            &row,
            row.machine_id,
            &roots,
        );
        assert!(bound.is_ok(), "admitted local transcript must bind");
        let (scope, mut reader) = bound.expect("bind real transcript");
        assert_eq!(scope.session, SESSION);
        assert_eq!(scope.transcript, path_text);
        assert_eq!(scope.provider, row.source);

        let mut reverse_bytes = Vec::new();
        reader
            .open_reverse(&ReverseRequest {
                scope: &scope,
                needle: "user",
                chunk_bytes: 64,
            })
            .expect("open reverse evidence")
            .read_to_end(&mut reverse_bytes)
            .expect("read reverse evidence handle");
        assert_eq!(reverse_bytes, bytes);

        let mut suffix_bytes = Vec::new();
        reader
            .open_suffix(&SuffixRequest {
                scope: &scope,
                tail_start: 0,
                tail_len: 0,
                suffix_start: 0,
            })
            .expect("open suffix evidence")
            .read_to_end(&mut suffix_bytes)
            .expect("read suffix evidence handle");
        assert_eq!(suffix_bytes, bytes);

        let mut wrong_session = scope.clone();
        wrong_session.session = AWAY_SESSION.to_owned();
        let mut wrong_transcript = scope.clone();
        wrong_transcript.transcript = other.to_str().expect("fixture path is UTF-8").to_owned();
        let mut wrong_provider = scope;
        wrong_provider.provider = "codex".to_owned();
        for scope in [&wrong_session, &wrong_transcript, &wrong_provider] {
            assert!(
                reader
                    .open_reverse(&ReverseRequest {
                        scope,
                        needle: "user",
                        chunk_bytes: 64
                    })
                    .is_err()
            );
            assert!(
                reader
                    .open_suffix(&SuffixRequest {
                        scope,
                        tail_start: 0,
                        tail_len: 0,
                        suffix_start: 0
                    })
                    .is_err()
            );
        }
    });
}

#[test]
fn hook_rule_transcript_evidence_refuses_foreign_and_outside_rows_born_passing() {
    fixture(false, async |pool| {
        let root = tempfile::tempdir().expect("transcript root");
        let outside = tempfile::tempdir().expect("outside root");
        let inside_path = root.path().join("session.jsonl");
        let outside_path = outside.path().join("session.jsonl");
        std::fs::write(&inside_path, b"{}\n").expect("write local transcript");
        std::fs::write(&outside_path, b"{}\n").expect("write outside transcript");
        let roots = TranscriptRoots {
            transcript_roots: &[root.path().to_path_buf()],
            archive_dir: root.path(),
        };
        let mut row = transcript_session_row(&pool, SESSION).await;
        let local_machine_id = row.machine_id;

        assert!(
            bind_hook_transcript_evidence(ProjectScope::Unconfined, &row, local_machine_id, &roots)
                .is_err()
        );
        row.transcript_path = Some(
            outside_path
                .to_str()
                .expect("fixture path is UTF-8")
                .to_owned(),
        );
        assert!(
            bind_hook_transcript_evidence(ProjectScope::Unconfined, &row, local_machine_id, &roots)
                .is_err()
        );

        row.transcript_path = Some(
            inside_path
                .to_str()
                .expect("fixture path is UTF-8")
                .to_owned(),
        );
        let away = ProjectScope::Confined(AWAY.parse().expect("fixture project UUID"));
        assert!(bind_hook_transcript_evidence(away, &row, local_machine_id, &roots).is_err());
        row.machine_id = "54000000-0000-4000-8000-000000000002"
            .parse()
            .expect("fixture machine UUID");
        assert!(
            bind_hook_transcript_evidence(ProjectScope::Unconfined, &row, local_machine_id, &roots)
                .is_err()
        );
    });
}

const HOME_TASK: &str = "55000000-0000-4000-8000-000000000001";
const AWAY_TASK: &str = "55000000-0000-4000-8000-000000000002";

#[test]
fn hook_rule_task_queries_read_the_projected_record() {
    let seed = format!(
        r#"INSERT INTO tasks
            (id, project_id, title, seq_num, task_type, labels, commits, blocked_by_merge)
           VALUES ('{HOME_TASK}', '{PROJECT}', 'Home', 9, 'bug',
                   '["urgent","fixture"]', '["0123456789abcdef"]', true),
                  ('{AWAY_TASK}', '{AWAY}', 'Away', 4, NULL, NULL, NULL, false);"#
    );
    seeded(&seed, async |pool| {
        let scope = ProjectScope::Confined(PROJECT.parse().expect("fixture project UUID"));
        let mut confined = HookRuleTaskQueries::new(&pool, scope);
        let mut unconfined = HookRuleTaskQueries::new(&pool, ProjectScope::Unconfined);
        let home = TaskRecord {
            has_linked_commits: true,
            projected_state: "blocked".into(),
            task_type: Some("bug".into()),
            labels: vec!["urgent".into(), "fixture".into()],
        };
        let away = TaskRecord {
            has_linked_commits: false,
            projected_state: "open".into(),
            task_type: None,
            labels: Vec::new(),
        };
        let actual = [
            confined.task("#9").await,
            confined.task(HOME_TASK).await,
            unconfined.task("4").await,
        ];
        assert_eq!(
            actual,
            [Ok(Some(home.clone())), Ok(Some(home)), Ok(Some(away))]
        );
    });
}

#[test]
fn hook_rule_task_queries_refuse_ambiguous_and_out_of_scope_refs() {
    let seed = format!(
        "INSERT INTO tasks (id, project_id, title, seq_num, claimed_by_session_id)
         VALUES ('{HOME_TASK}', '{PROJECT}', 'Home', 9, '{SESSION}'),
                ('{AWAY_TASK}', '{AWAY}', 'Away', 9, '{AWAY_SESSION}'),
                ('55000000-0000-4000-8000-000000000003', '{AWAY}', 'Other', 4, NULL);"
    );
    seeded(&seed, async |pool| {
        let scope = ProjectScope::Confined(PROJECT.parse().expect("fixture project UUID"));
        let mut confined = HookRuleTaskQueries::new(&pool, scope);
        let mut unconfined = HookRuleTaskQueries::new(&pool, ProjectScope::Unconfined);
        let records = [
            confined.task("#9").await,
            unconfined.task("9").await,
            confined.task(AWAY_TASK).await,
            confined.task("#4").await,
            unconfined.task("#99").await,
        ];
        assert_eq!(records, [Ok(None), Ok(None), Ok(None), Ok(None), Ok(None)]);
    });
}

#[test]
fn hook_rule_task_id_resolves_only_in_the_admitted_project() {
    let seed = format!(
        "INSERT INTO tasks (id, project_id, title, seq_num)
         VALUES ('{HOME_TASK}', '{PROJECT}', 'Home', 9),
                ('{AWAY_TASK}', '{AWAY}', 'Away', 9);"
    );
    seeded(&seed, async |pool| {
        let scope = ProjectScope::Confined(PROJECT.parse().expect("fixture project UUID"));
        let mut confined = HookRuleTaskQueries::new(&pool, scope);
        let mut unconfined = HookRuleTaskQueries::new(&pool, ProjectScope::Unconfined);
        let actual = [
            confined.task_id("#9").await,
            confined.task_id("9").await,
            confined.task_id("lookup-home#9").await,
            confined.task_id(HOME_TASK).await,
            confined.task_id("lookup-away#9").await,
            confined.task_id(AWAY_TASK).await,
            confined.task_id("#99").await,
            confined.task_id("not-a-task").await,
            unconfined.task_id("#9").await,
            unconfined.task_id(HOME_TASK).await,
        ];
        let home = Ok(Some(HOME_TASK.to_owned()));
        assert_eq!(
            actual,
            [
                home.clone(),
                home.clone(),
                home.clone(),
                home,
                Ok(None),
                Ok(None),
                Ok(None),
                Ok(None),
                Ok(None),
                Ok(None),
            ]
        );
    });
}

#[test]
fn hook_rule_task_id_reports_an_owner_read_error() {
    seeded(
        "ALTER TABLE tasks RENAME TO lookup_fault_fixture",
        async |pool| {
            let scope = ProjectScope::Confined(PROJECT.parse().expect("fixture project UUID"));
            let mut queries = HookRuleTaskQueries::new(&pool, scope);
            assert_eq!(queries.task_id("#9").await, Err(HelperError::Seam));
        },
    );
}

fn seeded(seed: &str, test: impl AsyncFnOnce(Arc<Pool>)) {
    let url = database_url_for_tests().expect("DATABASE_URL names the isolated hub");
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
        .expect("DATABASE_URL names the isolated hub");
    let database = migrated_database(&guard).expect("migrate the disposable Sessions database");
    {
        let mut client = connect_readwrite_without_grant(database.url()).expect("open fixture");
        client.batch_execute(&format!(r#"
            INSERT INTO users (id, email, name, password_hash)
            VALUES ('{USER}', 'sessions-lookup@example.test', 'Synthetic', 'synthetic');
            INSERT INTO machines (id, hostname, owner_user_id)
            VALUES ('{MACHINE}', 'sessions-lookup', '{USER}');
            INSERT INTO projects (id, name)
            VALUES ('{PROJECT}', 'lookup-home'), ('{AWAY}', 'lookup-away');
            INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status, terminal_context)
            SELECT row_id::uuid, 'lookup-twin', '{MACHINE}', 'claude', project_id::uuid, 1, 'active',
                   '{{"parent_pid":424242,"tmux_pane":"%synthetic"}}'::jsonb
            FROM (VALUES ('{SESSION}', '{PROJECT}'), ('{AWAY_SESSION}', '{AWAY}')) AS rows(row_id, project_id);
        "#)).expect("seed projects sharing external and terminal identities");
        if !seed.is_empty() {
            client
                .batch_execute(seed)
                .expect("apply the case seed in the disposable database");
        }
    }
    let pool = Arc::new(
        Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-sessions-lookup".into(),
                acquire_timeout: Duration::from_secs(1),
            },
        )
        .expect("pool for the isolated Sessions database"),
    );
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("Sessions test runtime")
        .block_on(test(pool));
    database
        .teardown()
        .expect("drop the Sessions test database");
}

fn native_router(pool: &Arc<Pool>) -> Router {
    gobby_sessions::http::lookup_router(Arc::clone(pool))
}

async fn post(router: &Router, path: &str, caller: Admission, body: &Value) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(Method::POST)
        .uri(path)
        .header(header::CONTENT_TYPE, "application/json")
        .extension(caller)
        .body(Body::from(body.to_string()))
        .expect("native lookup request");
    let reply = router
        .clone()
        .call(request)
        .await
        .expect("native lookup router");
    let (parts, body) = reply.into_parts();
    let bytes = to_bytes(body, usize::MAX).await.expect("lookup body");
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).expect("lookup response is JSON")
    };
    (parts.status, body)
}

fn current(project: Option<&str>, external_id: &str) -> Value {
    let mut body = json!({"external_id": external_id, "source": "claude"});
    if let Some(project) = project {
        body["project_id"] = json!(project);
    }
    body
}

fn assert_found((status, body): (StatusCode, Value)) {
    assert_eq!(status, StatusCode::OK, "lookup response: {body}");
    assert_eq!(
        body["session"]["id"], SESSION,
        "lookup returns the exact home row"
    );
}

fn assert_recorded_refusal((status, body): (StatusCode, Value), name: &str) {
    let expected = recording(name);
    assert_eq!(
        json!(status.as_u16()),
        expected["response"]["status"],
        "{name}"
    );
    assert_eq!(body, expected["response"]["body"], "{name}");
}

#[test]
fn find_current_ambiguity_is_internal_error() {
    fixture(true, async |pool| {
        let router = native_router(&pool);
        let caller = Admission::Admitted(key());
        let ambiguous = post(
            &router,
            CURRENT,
            caller.clone(),
            &current(Some(PROJECT), "lookup-twin"),
        )
        .await;
        let missing = post(
            &router,
            CURRENT,
            caller,
            &current(Some(PROJECT), "lookup-missing"),
        )
        .await;
        assert_eq!(
            ambiguous,
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"detail": "Internal server error"})
            )
        );
        assert_eq!(missing, (StatusCode::OK, json!({"session": null})));
    });
}

#[test]
fn sessions_admission_matches_matrix() {
    fixture(false, async |pool| {
        let router = native_router(&pool);
        let home = current(Some(PROJECT), "lookup-twin");
        let missing = post(&router, CURRENT, Admission::Unauthenticated, &home).await;
        let agent_refusal = post(&router, CURRENT, Admission::Admitted(agent()), &home).await;
        let Caller::Agent(claims) = agent() else {
            unreachable!("agent() builds an agent caller")
        };
        let renewal = post(
            &router,
            CURRENT,
            Admission::Admitted(Caller::AgentRenewal(claims)),
            &home,
        )
        .await;
        let foreign = post(
            &router,
            CURRENT,
            Admission::Admitted(confined()),
            &current(Some(AWAY), "lookup-twin"),
        )
        .await;
        assert_eq!(
            pool.status().size,
            0,
            "refused lookups open no hub connection"
        );
        let result = post(&router, CURRENT, Admission::Admitted(key()), &home).await;
        assert_found(result);
        assert_recorded_refusal(
            missing,
            "sessions_http_admission_post_sessions_find_current_none",
        );
        assert_recorded_refusal(
            agent_refusal,
            "sessions_http_admission_post_sessions_find_current_agent_token",
        );
        // A renewal bearer authenticates only the runtime handshake; Sessions refuses it as it
        // refuses the agent token it renews.
        assert_recorded_refusal(
            renewal,
            "sessions_http_admission_post_sessions_find_current_agent_token",
        );
        assert_recorded_refusal(
            foreign,
            "sessions_http_admission_post_sessions_find_current_managed_cookie",
        );
        let cors = CorsPolicy::default();
        let mut headers = HeaderMap::new();
        headers.insert(header::ORIGIN, ORIGIN.parse().expect("fixture origin"));
        headers.insert(
            header::ACCESS_CONTROL_REQUEST_METHOD,
            "POST".parse().expect("fixture method"),
        );
        let ok = cors.preflight(&headers);
        assert_eq!(ok.status(), StatusCode::OK);
        assert_eq!(ok.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], ORIGIN);
        headers.insert(
            header::ORIGIN,
            "https://outside.example.test"
                .parse()
                .expect("fixture origin"),
        );
        let refused = cors.preflight(&headers);
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
        assert!(
            !refused
                .headers()
                .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN)
        );
    });
}

async fn confined_replies(
    pool: &Arc<Pool>,
    path: &str,
    body: Value,
) -> ((StatusCode, Value), (StatusCode, Value)) {
    let router = native_router(pool);
    let admitted = Admission::Admitted(confined());
    let mut foreign_body = body.clone();
    foreign_body["project_id"] = json!(AWAY);
    let foreign = post(&router, path, admitted.clone(), &foreign_body).await;
    assert_eq!(
        pool.status().size,
        0,
        "foreign selectors are refused before hub access"
    );
    let home = post(&router, path, admitted, &body).await;
    (home, foreign)
}

#[test]
fn confined_find_current_uses_verified_project() {
    fixture(false, async |pool| {
        let (home, foreign) = confined_replies(&pool, CURRENT, current(None, "lookup-twin")).await;
        assert_eq!(
            home.0,
            StatusCode::OK,
            "current lookup response: {}",
            home.1
        );
        assert_eq!(home.1["session"]["id"], SESSION);
        assert_recorded_refusal(
            foreign,
            "sessions_http_admission_post_sessions_find_current_managed_cookie",
        );
    });
}

#[test]
fn confined_find_terminal_context_uses_verified_project() {
    fixture(false, async |pool| {
        let mut body =
            recording("sessions_http_find_by_terminal_context")["request"]["body"].clone();
        body.as_object_mut()
            .expect("terminal request object")
            .remove("project_id");
        let (home, foreign) = confined_replies(&pool, TERMINAL, body).await;
        assert_eq!(
            home.0,
            StatusCode::OK,
            "terminal lookup response: {}",
            home.1
        );
        assert_eq!(home.1["session"]["id"], SESSION);
        assert_recorded_refusal(
            foreign,
            "sessions_http_admission_post_sessions_find_by_terminal_context_managed_cookie",
        );
    });
}

/// The home row's parent is a foreign-project session; a second home row has a home parent.
fn parent_seed() -> String {
    format!(
        "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
        VALUES ('{HOME_PARENT}', 'lookup-home-parent', '{MACHINE}', 'claude', '{PROJECT}', 3, 'active');
        INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status, parent_session_id)
        VALUES ('{HOME_CHILD}', 'lookup-home-child', '{MACHINE}', 'claude', '{PROJECT}', 4, 'active', '{HOME_PARENT}');
        UPDATE sessions SET parent_session_id = '{AWAY_SESSION}' WHERE id = '{SESSION}';"
    )
}

#[test]
fn confined_lookup_hides_a_foreign_parent() {
    seeded(&parent_seed(), async |pool| {
        let router = native_router(&pool);
        let confined = Admission::Admitted(confined());
        let mut terminal =
            recording("sessions_http_find_by_terminal_context")["request"]["body"].clone();
        terminal
            .as_object_mut()
            .expect("terminal request object")
            .remove("project_id");
        // A confined reply names no parent outside the caller's project, as detail does.
        for (path, body) in [
            (CURRENT, current(None, "lookup-twin")),
            (TERMINAL, terminal),
        ] {
            let (status, reply) = post(&router, path, confined.clone(), &body).await;
            assert_eq!(status, StatusCode::OK, "{path}: {reply}");
            assert_eq!(reply["session"]["id"], SESSION, "{path}");
            assert_eq!(reply["session"]["parent_session_id"], Value::Null, "{path}");
        }
        // A parent in the caller's project stays.
        let (status, reply) = post(
            &router,
            CURRENT,
            confined,
            &current(None, "lookup-home-child"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{reply}");
        assert_eq!(reply["session"]["parent_session_id"], HOME_PARENT);
        // An unconfined caller keeps Python's stored parent.
        let (status, reply) = post(
            &router,
            CURRENT,
            Admission::Admitted(key()),
            &current(Some(PROJECT), "lookup-twin"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{reply}");
        assert_eq!(reply["session"]["parent_session_id"], AWAY_SESSION);
    });
}

#[test]
fn agent_token_keeps_python_mcp_admission() {
    fixture(false, async |pool| {
        let refusal = post(
            &native_router(&pool),
            CURRENT,
            Admission::Admitted(agent()),
            &current(Some(PROJECT), "lookup-twin"),
        )
        .await;
        let registry = test_registry(pool);
        let expected = recording("sessions_mcp_get_current_session");
        let mut args = expected["invocation"]["arguments"].clone();
        args["external_id"] = json!("lookup-twin");
        let reply = registry
            .call(
                MCP_SERVER,
                "get_current_session",
                ToolContext {
                    session_id: Some(SESSION.into()),
                    project_id: Some(PROJECT.into()),
                    machine_id: Some(MACHINE.into()),
                    ..ToolContext::default()
                },
                args,
            )
            .await
            .expect("the admitted agent lookup reaches a native candidate");
        assert_eq!(reply["found"], expected["response"]["result"]["found"]);
        assert_eq!(reply["session_id"], SESSION);
        assert_eq!(reply["project_id"], PROJECT);
        assert_recorded_refusal(
            refusal,
            "sessions_http_admission_post_sessions_find_current_agent_token",
        );
    });
}

#[test]
fn api_key_keeps_python_unconfined_project_lookup() {
    fixture(false, async |pool| {
        let registry = test_registry(pool);
        let expected = recording("sessions_mcp_get_session");
        let reply = registry
            .call(
                MCP_SERVER,
                "get_session",
                ToolContext {
                    session_id: Some(SESSION.into()),
                    project_id: Some(PROJECT.into()),
                    principal: Some(USER.into()),
                    machine_id: Some(MACHINE.into()),
                    ..ToolContext::default()
                },
                json!({"session_id": AWAY_SESSION}),
            )
            .await
            .expect("the admitted API key lookup reaches a native candidate");
        assert_eq!(reply["found"], expected["response"]["result"]["found"]);
        assert_eq!(reply["id"], AWAY_SESSION);
        assert_eq!(reply["project_id"], AWAY);
    });
}

#[test]
fn get_session_lists_task_refs_by_role() {
    fixture(false, async |pool| {
        pool.get()
            .await
            .expect("fixture connection")
            .batch_execute(&format!(
                "INSERT INTO tasks (id, project_id, title, seq_num, created_in_session_id)
                 VALUES ('55000000-0000-4000-8000-000000000001', '{PROJECT}', 'later', 9, '{SESSION}'),
                        ('55000000-0000-4000-8000-000000000002', '{AWAY}', 'sooner', 4, '{SESSION}'),
                        ('55000000-0000-4000-8000-000000000003', '{PROJECT}', 'unnumbered', NULL, '{SESSION}');"
            ))
            .await
            .expect("seed created tasks");
        let registry = test_registry(pool);
        let reply = registry
            .call(
                MCP_SERVER,
                "get_session",
                ToolContext::default(),
                json!({"session_id": SESSION}),
            )
            .await
            .expect("session with task refs");
        assert_eq!(reply["created_task_refs"], json!([4, 9]));
        assert_eq!(reply["claimed_task_refs"], json!([]));
        assert_eq!(reply["closed_task_refs"], json!([]));
    });
}

#[test]
fn get_session_reads_python_digits_in_bare_and_hashed_sequences() {
    fixture(false, async |pool| {
        let registry = test_registry(pool);
        let get = async |reference: &str| {
            registry
                .call(
                    MCP_SERVER,
                    "get_session",
                    ToolContext {
                        project_id: Some(PROJECT.into()),
                        ..ToolContext::default()
                    },
                    json!({"session_id": reference}),
                )
                .await
                .expect("get_session reply")
        };
        // Python's `isdigit` and `int` read ARABIC-INDIC DIGIT ONE as 1 (session_resolution.py).
        let expected = get("#1").await;
        assert_eq!(expected["id"], SESSION);
        for reference in ["\u{661}", "#\u{661}"] {
            assert_eq!(get(reference).await, expected, "{reference:?}");
        }
        // The qualified form is ASCII `[0-9]+`, and `int` refuses SUPERSCRIPT TWO, which
        // `isdigit` accepts; get_session reports both as not found.
        for reference in ["lookup-home#\u{661}", "#\u{b2}"] {
            assert_eq!(
                get(reference).await,
                json!({"error": format!("Session {reference} not found"), "found": false}),
                "{reference:?}"
            );
        }
    });
}

#[tokio::test]
async fn native_schemas_match_the_recorded_hashes() {
    let pool = Pool::build(
        "postgresql://test@127.0.0.1:1/test",
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-sessions-schema".into(),
            acquire_timeout: Duration::from_secs(1),
        },
    )
    .expect("lazy pool");
    let registry = test_registry(Arc::new(pool));
    let recorded: Value = serde_json::from_slice(
        &std::fs::read(format!("{RECORDINGS}../sessions_mcp_schema_hashes.json"))
            .expect("recorded schema hashes"),
    )
    .expect("valid schema hashes");
    // Python marks the reads read-only, and the SQL query and the writes not.
    for (server, name, read_only) in [
        (MCP_SERVER, "get_session", true),
        (MCP_SERVER, "get_current_session", true),
        (MCP_SERVER, "list_sessions", true),
        (MCP_SERVER, "session_stats", true),
        (MCP_SERVER, "get_usage_breakdown", true),
        (MCP_SERVER, "get_session_commits", true),
        (MCP_SERVER, "query_readonly", false),
        ("gobby-hub", "list_cross_project_sessions", true),
        (MCP_SERVER, "register_session", false),
        (MCP_SERVER, "hold_session_claims", false),
        (MCP_SERVER, "release_session_claims_hold", false),
        (MCP_SERVER, "feedback", false),
        (MCP_SERVER, "get_handoff", false),
        (MCP_SERVER, "set_handoff", false),
        (MCP_SERVER, "get_transcript_status", true),
        (MCP_SERVER, "restore_session_transcript", false),
    ] {
        let tool = registry.tool(server, name).expect("registered tool");
        let definition = json!({
            "name": tool.name(),
            "description": tool.description(),
            "inputSchema": tool.input_schema(),
        });
        let text = dumps(&Json::from(&definition), RAW_CANONICAL).expect("canonical schema");
        let hash = format!("{:x}", Sha256::digest(text.as_bytes()));
        let key = format!("{server}:{name}");
        let expected = recorded
            .as_array()
            .expect("hash list")
            .iter()
            .find(|entry| entry["tool"] == key)
            .expect("recorded tool hash");
        assert_eq!(expected["sha256"], hash, "{name}");
        assert_eq!(tool.read_only(), read_only, "{name}");
    }
    // Python's description gained a sentence after this recording, so only the schema is
    // compared.
    let status_line = registry
        .tool(MCP_SERVER, "set_status_line")
        .expect("registered tool");
    let recorded: Value = serde_json::from_slice(
        &std::fs::read(format!(
            "{RECORDINGS}sessions_mcp_schema_set_status_line.json"
        ))
        .expect("recorded schema"),
    )
    .expect("valid recording");
    assert_eq!(
        status_line.input_schema(),
        &recorded["response"]["result"]["structuredContent"]["tool"]["inputSchema"]
    );
    assert!(!status_line.read_only());
}

#[cfg(unix)]
mod gateway {
    use std::net::SocketAddr;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::http::HeaderValue;
    use bytes::Bytes;
    use gobby_core::admission::InternalCall;
    use gobby_core::family::{BackendStatus, ConfigEpoch, Extensions};
    use gobby_core::mcp::{ToolDefinition, ToolFamily, ToolRegistry, ToolServer};
    use gobby_core::route_family::{BoxFut, RouteFamily};
    use gobby_daemon::front_door::FrontDoorState;
    use gobby_daemon::front_door::health::BackendState;
    use gobby_daemon::front_door::internal_call::InternalCaller;
    use gobby_daemon::mcp::caller_sessions::HubCallerSessions;
    use gobby_daemon::mcp::dispatch::{
        CallContext, CanonicalCall, PolicyError, PolicyOutcome, PreDispatch,
    };
    use gobby_daemon::mcp::intercept::NativeTools;
    use gobby_daemon::mcp::routing::{Backend, BackendTable, ToolKey};
    use gobby_daemon::mcp::runtime::NativeRuntime;
    use gobby_daemon::mcp::session::{OwnerKey, session_not_found};
    use gobby_daemon::mcp::surface::{GatewayMount, GatewaySurface};
    use tokio::net::TcpListener;
    use tokio::sync::watch;

    use crate::mcp_intercept::{FixedKey, auth, stub_body};
    use crate::mcp_runtime::{ContextHandles, no_node_name};

    use super::*;

    const HANDSHAKE: &str = "sessions-lookup-handshake";
    const TOOL: &str = "get_current_session";
    const OTHER_USER: &str = "53000000-0000-4000-8000-000000000002";

    /// One request the recording backend received.
    struct Received {
        method: Method,
        target: String,
        headers: HeaderMap,
        body: Bytes,
    }

    /// Python's stand-in: answers by [`stub_body`] and records each request with its headers.
    async fn recording_backend() -> (SocketAddr, Arc<Mutex<Vec<Received>>>) {
        let received = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&received);
        let app = Router::new().fallback(move |request: Request<Body>| {
            let log = Arc::clone(&log);
            async move {
                let (parts, body) = request.into_parts();
                let body = to_bytes(body, usize::MAX).await.expect("received body");
                let answer = stub_body(&parts.method, &body);
                log.lock().expect("received requests").push(Received {
                    method: parts.method,
                    target: parts.uri.to_string(),
                    headers: parts.headers,
                    body,
                });
                answer
            }
        });
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("recording backend");
        let address = listener.local_addr().expect("recording backend address");
        tokio::spawn(async move { axum::serve(listener, app).await });
        (address, received)
    }

    struct ReadSpy(Arc<AtomicUsize>);

    impl ToolFamily for ReadSpy {
        fn server(&self) -> ToolServer {
            let calls = Arc::clone(&self.0);
            ToolServer::new(
                MCP_SERVER,
                "Synthetic Sessions relay fixture",
                vec![ToolDefinition::new(
                    TOOL,
                    "Count native reads",
                    move |_, _: Value| {
                        calls.fetch_add(1, Ordering::Relaxed);
                        async { Ok(json!({"native": true})) }
                    },
                )],
            )
        }
    }

    struct AllowPolicy;

    impl PreDispatch for AllowPolicy {
        fn deadline(&self) -> Duration {
            Duration::from_secs(1)
        }

        fn before<'a>(
            &'a self,
            _: &'a CallContext,
            _: &'a CanonicalCall,
        ) -> BoxFut<'a, Result<PolicyOutcome, PolicyError>> {
            Box::pin(async { Ok(PolicyOutcome::Allow) })
        }
    }

    #[test]
    fn gateway_relays_mcp_without_outbound_authority() {
        fixture(false, async |pool| {
            let hits = Arc::new(AtomicUsize::new(0));
            let spy = ToolRegistry::new(vec![Box::new(ReadSpy(Arc::clone(&hits)))])
                .expect("spy registry");
            let table = BackendTable::new(
                [(ToolKey::new(MCP_SERVER, TOOL), Backend::Native)],
                Some(Arc::new(AllowPolicy)),
            )
            .expect("native candidate with fixture policy");
            let (backend, relays) = recording_backend().await;
            let mut state = FrontDoorState::new(
                backend,
                BackendState::Down,
                auth(Arc::new(FixedKey("synthetic"))),
            );
            let mut extensions = Extensions::new();
            extensions
                .insert(Arc::new(InternalCaller::new(state.clone())) as Arc<dyn InternalCall>);
            extensions.insert(NativeTools::new(
                spy,
                table,
                Arc::new(HubCallerSessions::new(Arc::clone(&pool))),
            ));
            let (_status, receiver) = watch::channel(BackendStatus::Starting { pid: 100 });
            let context = ContextHandles::new(Some(receiver), ConfigEpoch::unpublished())
                .install(extensions, GatewayMount::Native, no_node_name())
                .await;
            let runtime = context
                .extension::<NativeRuntime>()
                .expect("native gateway mounted");
            let sessions = runtime.sessions().expect("handshake table installed");
            let opener = OwnerKey::ApiKey {
                user_id: USER.into(),
                machine_id: MACHINE.into(),
                key_id: "synthetic".into(),
            };
            sessions
                .admit(HANDSHAKE, opener, &sessions.snapshot())
                .expect("the entry is opened");
            let opened = sessions.entry(HANDSHAKE).expect("the entry is held");

            state.context = Arc::new(context);
            let payload = json!({
                "jsonrpc": "2.0", "id": 17, "method": "tools/call",
                "params": {"name":"call_tool", "arguments": {
                    "server_name": MCP_SERVER, "tool_name": TOOL, "session_id": SESSION,
                    "arguments": {"external_id":"lookup-twin", "source":"claude"}
                }}
            })
            .to_string();
            let expected = stub_body(&Method::POST, payload.as_bytes());
            let peer = "127.0.0.1:4567".parse().expect("fixture peer");
            let other_key = Caller::ApiKey {
                user_id: OTHER_USER.into(),
                machine_id: MACHINE.into(),
                key_id: "other".into(),
            };
            let other_confined = Caller::BrowserConfined(Confinement {
                user_id: OTHER_USER.into(),
                project_id: PROJECT.into(),
                session_id: None,
                run_id: None,
                expires_at: i64::MAX,
            });
            for (name, caller, relayed) in [
                ("the opener's key", Some(key()), true),
                ("a confined caller of the same user", Some(confined()), true),
                ("a key of another user", Some(other_key), false),
                (
                    "a confined caller of another user",
                    Some(other_confined),
                    false,
                ),
                ("break-glass", Some(Caller::BreakGlass), false),
                ("no caller", None, false),
            ] {
                let mut request = Request::builder()
                    .method(Method::POST)
                    .uri("/mcp")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::ACCEPT, "application/json, text/event-stream")
                    .header("mcp-protocol-version", "2025-06-18")
                    .header("mcp-session-id", HANDSHAKE)
                    .body(Body::from(payload.clone()))
                    .expect("whole MCP request");
                if let Some(caller) = caller {
                    request.extensions_mut().insert(Admission::Admitted(caller));
                }
                let sent = request.headers().clone();
                let response = GatewaySurface
                    .serve_claim(&state, peer, request)
                    .await
                    .expect_err("the gateway answers");
                let (parts, body) = response.into_parts();
                let body = to_bytes(body, usize::MAX).await.expect("answer body");
                let mut received = std::mem::take(&mut *relays.lock().expect("received requests"));
                if relayed {
                    assert_eq!(parts.status, StatusCode::OK, "{name}");
                    assert_eq!(body.as_ref(), expected.as_bytes(), "{name}");
                    assert_eq!(received.len(), 1, "{name}: exactly one Python relay");
                    let mut request = received.pop().expect("relayed request");
                    assert_eq!(request.method, Method::POST, "{name}");
                    assert_eq!(request.target, "/mcp", "{name}");
                    assert_eq!(request.body.as_ref(), payload.as_bytes(), "{name}");
                    // The HTTP client adds Host and frames the body as chunked. Every other
                    // header is the caller's own, so the relay carries no credential the
                    // caller did not send.
                    let framing: Vec<_> = request
                        .headers
                        .get_all(header::TRANSFER_ENCODING)
                        .iter()
                        .collect();
                    assert_eq!(framing, ["chunked"], "{name}");
                    assert!(
                        !request.headers.contains_key(header::CONTENT_LENGTH),
                        "{name}: one body framing"
                    );
                    for transport in [header::HOST, header::TRANSFER_ENCODING] {
                        request.headers.remove(transport);
                    }
                    assert_eq!(request.headers, sent, "{name}: no header is added");
                } else {
                    let (mut known, known_body) = session_not_found().into_parts();
                    known
                        .headers
                        .insert(header::SERVER, HeaderValue::from_static("uvicorn"));
                    let known_body = to_bytes(known_body, usize::MAX)
                        .await
                        .expect("not-found body");
                    assert_eq!(parts.status, known.status, "{name}");
                    assert_eq!(parts.headers, known.headers, "{name}");
                    assert_eq!(body, known_body, "{name}");
                    assert!(received.is_empty(), "{name}: nothing is relayed");
                }
                assert_eq!(
                    sessions.entry(HANDSHAKE).as_ref(),
                    Some(&opened),
                    "{name}: the entry is unchanged"
                );
            }
            assert_eq!(
                hits.load(Ordering::Relaxed),
                0,
                "no native read was dispatched"
            );
            let registry = test_registry(pool);
            assert!(
                registry.tool(MCP_SERVER, TOOL).is_some(),
                "production Sessions candidate is registered"
            );
        });
    }
}

#[test]
fn hook_preparation_existing_platform_id_reads_only_an_admitted_row() {
    use gobby_daemon::hook_preparation_reads::read_preparation_selection;
    use gobby_ingress::sessions::lookup::BindingRow;
    use gobby_ingress::sessions::preparation::{SelectedSession, Selection, SessionCandidate};
    use gobby_sessions::{hook_rows::HookRows, mutate::StatusSink};
    use gobby_workflows::engine::driver::PassProject;

    const RUN: &str = "56000000-0000-4000-8000-000000000001";
    seeded(
        &format!(
            "INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, prompt)
             VALUES ('{RUN}', '{MACHINE}', '{SESSION}', 'claude', 'synthetic');
             UPDATE sessions SET agent_run_id = '{RUN}' WHERE id = '{SESSION}';"
        ),
        async |pool| {
            let machine = MACHINE.parse().unwrap();
            let project = PassProject::Project(PROJECT.parse().unwrap());
            let sink: StatusSink = Arc::new(|_| panic!("selection must not dispatch effects"));
            let rows = HookRows::new(&pool, &sink, None, machine);
            let event = preparation_event("lookup-twin");
            let selection = Selection::PlatformId(SESSION);
            let expected = SelectedSession::Candidate(SessionCandidate {
                row: BindingRow {
                    id: SESSION.into(),
                    machine_id: Some(MACHINE.into()),
                    project_id: PROJECT.into(),
                    source: "claude".into(),
                    external_id: "lookup-twin".into(),
                    session_type: "terminal".into(),
                    terminal_context: Some(json!({"parent_pid":424242,"tmux_pane":"%synthetic"})),
                },
                expected_run_id: Some(RUN.into()),
            });
            assert_eq!(
                read_preparation_selection(&rows, machine, project, &event, selection).await,
                Ok(expected)
            );
            for (origin, selection) in [
                (machine, Selection::PlatformId(AWAY_SESSION)),
                (uuid::Uuid::from_u128(42), selection),
                (machine, Selection::PlatformId("invalid-id")),
            ] {
                assert_eq!(
                    read_preparation_selection(&rows, origin, project, &event, selection).await,
                    Ok(SelectedSession::Miss)
                );
            }
        },
    );
}

#[test]
fn hook_preparation_existing_exact_lookup_respects_project_source_and_retirement() {
    use gobby_daemon::hook_preparation_reads::read_preparation_selection;
    use gobby_ingress::sessions::preparation::{SelectedSession, Selection};
    use gobby_sessions::{hook_rows::HookRows, mutate::StatusSink};
    use gobby_workflows::{engine::driver::PassProject, event::SessionSource};

    const EXPIRED: &str = "52000000-0000-4000-8000-000000000006";
    seeded(
        &format!(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
             VALUES ('{EXPIRED}', 'lookup-retired', '{MACHINE}', 'claude', '{PROJECT}', 2, 'expired');"
        ),
        async |pool| {
            let machine = MACHINE.parse().unwrap();
            let project = PassProject::Project(PROJECT.parse().unwrap());
            let sink: StatusSink = Arc::new(|_| panic!("selection must not dispatch effects"));
            let rows = HookRows::new(&pool, &sink, None, machine);
            let mut event = preparation_event("lookup-twin");
            let actual = read_preparation_selection(&rows, machine, project, &event, Selection::Exact).await;
            assert!(
                matches!(&actual, Ok(SelectedSession::Candidate(candidate)) if candidate.row.id == SESSION),
                "{actual:?}"
            );
            event.source = SessionSource::Codex;
            assert_eq!(
                read_preparation_selection(&rows, machine, project, &event, Selection::Exact).await,
                Ok(SelectedSession::Miss)
            );
            let event = preparation_event("lookup-retired");
            assert_eq!(
                read_preparation_selection(&rows, machine, project, &event, Selection::Exact).await,
                Ok(SelectedSession::Miss)
            );
        },
    );
}

fn preparation_event(external_id: &str) -> gobby_workflows::event::HookEvent {
    use gobby_workflows::event::{HookEvent, HookEventType, SessionSource};

    HookEvent {
        event_type: HookEventType::BeforeTool,
        session_id: external_id.into(),
        source: SessionSource::Claude,
        timestamp: time::OffsetDateTime::UNIX_EPOCH,
        data: Default::default(),
        machine_id: None,
        cwd: None,
        user_id: None,
        project_id: None,
        task_id: None,
        workflow_id: None,
        metadata: Default::default(),
        lifecycle: Default::default(),
    }
}

#[path = "sessions_lookup/preparation_selectors.rs"]
mod preparation_selectors;

#[path = "sessions_lookup/preparation_selectors_history.rs"]
mod preparation_selectors_history;
