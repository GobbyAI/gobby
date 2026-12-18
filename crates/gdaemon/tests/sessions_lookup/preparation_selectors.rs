use std::sync::Arc;

use gobby_core::postgres_pool::Pool;
use gobby_daemon::hook_preparation_reads::read_preparation_selection;
use gobby_ingress::{
    pipeline::DispatchError,
    sessions::{
        lookup::BindingRow,
        preparation::{CachedProjectSession, SelectedSession, Selection, SessionCandidate},
    },
};
use gobby_sessions::{
    hook_rows::{HookExternalSession, HookRows},
    mutate::StatusSink,
};
use gobby_workflows::{engine::driver::PassProject, event::SessionSource};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{AWAY, AWAY_SESSION, MACHINE, PROJECT, SESSION, USER, preparation_event, seeded};

const FOREIGN_MACHINE: &str = "54000000-0000-4000-8000-000000000002";
const FIRST: &str = "52000000-0000-4000-8000-000000000011";
const SECOND: &str = "52000000-0000-4000-8000-000000000012";
const THIRD: &str = "52000000-0000-4000-8000-000000000013";
const FOURTH: &str = "52000000-0000-4000-8000-000000000014";
const TERMINAL: &str = "57000000-0000-4000-8000-000000000001";

#[test]
fn named_git_lookup_replays_only_a_live_admitted_session() {
    seeded(
        &format!(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status)
             VALUES ('{FIRST}', 'git-live', '{MACHINE}', 'claude', '{PROJECT}', 'idle'),
                    ('{SECOND}', 'git-expired', '{MACHINE}', 'claude', '{PROJECT}', 'expired'),
                    ('{THIRD}', 'git-deleted', '{MACHINE}', 'claude', '{PROJECT}', 'deleted');",
        ),
        async |pool| {
            let machine = MACHINE.parse().unwrap();
            let project = PassProject::Project(PROJECT.parse().unwrap());
            let sink = effect_guard();
            let rows = HookRows::new(&pool, &sink, None, machine);
            let before = durable_state(&pool).await;
            let mut event = preparation_event(FIRST);
            event.source = SessionSource::Git;
            let hit = read_preparation_selection(
                &rows,
                machine,
                project,
                &event,
                Selection::NamedLiveGit,
            )
            .await;
            assert!(
                matches!(&hit, Ok(SelectedSession::Candidate(row)) if row.row.id == FIRST),
                "{hit:?}"
            );
            for id in [SECOND, THIRD, AWAY_SESSION, "invalid-id"] {
                event.session_id = id.into();
                assert_eq!(
                    read_preparation_selection(
                        &rows,
                        machine,
                        project,
                        &event,
                        Selection::NamedLiveGit
                    )
                    .await,
                    Ok(SelectedSession::Miss),
                    "{id}",
                );
            }
            event.session_id = FIRST.into();
            assert_eq!(
                read_preparation_selection(
                    &rows,
                    machine,
                    PassProject::Project(AWAY.parse().unwrap()),
                    &event,
                    Selection::NamedLiveGit,
                )
                .await,
                Ok(SelectedSession::Miss),
            );
            assert_eq!(
                read_preparation_selection(
                    &rows,
                    FOREIGN_MACHINE.parse().unwrap(),
                    project,
                    &event,
                    Selection::NamedLiveGit
                )
                .await,
                Ok(SelectedSession::Miss),
            );
            assert_eq!(durable_state(&pool).await, before);
        },
    );
}

#[test]
fn acp_lookup_replays_only_the_typed_parent_in_the_admitted_scope() {
    seeded(
        &format!(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, session_type)
             VALUES ('{FIRST}', 'acp-shared', '{MACHINE}', 'claude', '{PROJECT}', 'idle', 'web_chat'),
                    ('{SECOND}', 'acp-shared', '{MACHINE}', 'claude', '{PROJECT}', 'active', 'terminal');",
        ),
        async |pool| {
            let machine = MACHINE.parse().unwrap();
            let project = PassProject::Project(PROJECT.parse().unwrap());
            let sink = effect_guard();
            let rows = HookRows::new(&pool, &sink, None, machine);
            let before = durable_state(&pool).await;
            let mut event = preparation_event("acp-shared");
            let context = json!({"gobby_acp_child": "1"});
            event.data.insert("terminal_context".into(), context.clone());
            let hit = read_preparation_selection(
                &rows, machine, project, &event, Selection::AcpParent,
            ).await;
            assert!(matches!(&hit, Ok(SelectedSession::Candidate(row)) if row.row.id == FIRST && row.row.session_type == "web_chat"), "{hit:?}");
            assert_eq!(
                read_preparation_selection(&rows, machine, PassProject::Project(AWAY.parse().unwrap()), &event, Selection::AcpParent).await,
                Ok(SelectedSession::Miss),
            );
            assert_eq!(
                read_preparation_selection(&rows, FOREIGN_MACHINE.parse().unwrap(), project, &event, Selection::AcpParent).await,
                Ok(SelectedSession::Miss),
            );
            event.data.remove("terminal_context");
            assert_eq!(
                read_preparation_selection(&rows, machine, project, &event, Selection::AcpParent).await,
                Ok(SelectedSession::Miss),
            );
            event.data.insert("terminal_context".into(), context);
            event.session_id = "acp-missing".into();
            assert_eq!(
                read_preparation_selection(&rows, machine, project, &event, Selection::AcpParent).await,
                Ok(SelectedSession::Miss),
            );
            assert_eq!(durable_state(&pool).await, before);
        },
    );
}

fn effect_guard() -> StatusSink {
    Arc::new(|_| panic!("a selector must not dispatch session effects"))
}

fn assert_candidate(result: Result<SelectedSession, DispatchError>, expected: &str) {
    assert!(
        matches!(&result, Ok(SelectedSession::Candidate(candidate)) if candidate.row.id == expected),
        "expected session {expected}, got {result:?}"
    );
}

async fn durable_state(pool: &Pool) -> (Value, Value, Value) {
    let row = pool
        .get()
        .await
        .expect("fixture pool")
        .query_one(
            "SELECT
               (SELECT jsonb_agg(to_jsonb(s) ORDER BY s.id) FROM sessions s),
               (SELECT jsonb_agg(to_jsonb(v) ORDER BY v.session_id) FROM session_variables v),
               (SELECT jsonb_agg(to_jsonb(t) ORDER BY t.id) FROM terminals t)",
            &[],
        )
        .await
        .expect("snapshot selector state");
    (
        row.get::<_, Option<Value>>(0).unwrap_or(Value::Null),
        row.get::<_, Option<Value>>(1).unwrap_or(Value::Null),
        row.get::<_, Option<Value>>(2).unwrap_or(Value::Null),
    )
}

#[test]
fn project_cache_accepts_only_the_row_from_trusted_project_resolution() {
    seeded("", async |pool| {
        let machine = MACHINE.parse().unwrap();
        let project_id = PROJECT.parse().unwrap();
        let project = PassProject::Project(project_id);
        let sink = effect_guard();
        let rows = HookRows::new(&pool, &sink, None, machine);
        let mut event = preparation_event("lookup-twin");
        event
            .metadata
            .insert("_project_cached_session".into(), json!(AWAY_SESSION));
        let cached = CachedProjectSession {
            project_id,
            candidate: SessionCandidate {
                row: BindingRow {
                    id: SESSION.into(),
                    machine_id: Some(MACHINE.into()),
                    project_id: PROJECT.into(),
                    source: "claude".into(),
                    external_id: "lookup-twin".into(),
                    session_type: "terminal".into(),
                    terminal_context: Some(
                        json!({"parent_pid": 424242, "tmux_pane": "%synthetic"}),
                    ),
                },
                expected_run_id: None,
            },
        };
        let foreign_project = CachedProjectSession {
            project_id: AWAY.parse().unwrap(),
            ..cached.clone()
        };
        let before = durable_state(&pool).await;
        let hit = read_preparation_selection(
            &rows,
            machine,
            project,
            &event,
            Selection::ProjectCache(Some(&cached)),
        )
        .await;
        let absent = read_preparation_selection(
            &rows,
            machine,
            project,
            &event,
            Selection::ProjectCache(None),
        )
        .await;
        let wrong_project = read_preparation_selection(
            &rows,
            machine,
            project,
            &event,
            Selection::ProjectCache(Some(&foreign_project)),
        )
        .await;
        let wrong_machine = read_preparation_selection(
            &rows,
            FOREIGN_MACHINE.parse().unwrap(),
            project,
            &event,
            Selection::ProjectCache(Some(&cached)),
        )
        .await;
        assert_eq!(durable_state(&pool).await, before);
        assert_eq!(hit, Ok(SelectedSession::Candidate(cached.candidate)));
        assert_eq!(
            [absent, wrong_project, wrong_machine],
            [
                Ok(SelectedSession::Miss),
                Ok(SelectedSession::Miss),
                Ok(SelectedSession::Miss)
            ]
        );
    });
}

#[test]
fn mapping_reads_an_eligible_cached_row_in_the_admitted_scope() {
    seeded("", async |pool| {
        let machine = MACHINE.parse().unwrap();
        let project_id = PROJECT.parse().unwrap();
        let project = PassProject::Project(project_id);
        let sink = effect_guard();
        let rows = HookRows::new(&pool, &sink, None, machine);
        let event = preparation_event("lookup-twin");
        let before = durable_state(&pool).await;
        let cold =
            read_preparation_selection(&rows, machine, project, &event, Selection::Mapping).await;
        let warm = rows
            .lookup_session_id(HookExternalSession {
                external_id: &event.session_id,
                source: event.source.as_str(),
                project_id: Some(project_id),
                session_type: Some("terminal"),
            })
            .await
            .expect("populate the fixture's process mapping");
        assert_eq!(warm, Some(SESSION.parse().unwrap()));
        let hit =
            read_preparation_selection(&rows, machine, project, &event, Selection::Mapping).await;
        let foreign = read_preparation_selection(
            &rows,
            FOREIGN_MACHINE.parse().unwrap(),
            project,
            &event,
            Selection::Mapping,
        )
        .await;
        let cross_project = read_preparation_selection(
            &rows,
            machine,
            PassProject::Project(AWAY.parse().unwrap()),
            &event,
            Selection::Mapping,
        )
        .await;
        assert_eq!(durable_state(&pool).await, before);
        assert_candidate(hit, SESSION);
        assert_eq!(cold, Ok(SelectedSession::Miss));
        assert_eq!(foreign, Ok(SelectedSession::Miss));
        assert_eq!(cross_project, Ok(SelectedSession::Miss));
    });
}

fn terminal_context(pid: i64, created: f64) -> Value {
    json!({"gobby_terminal_id": TERMINAL, "parent_pid": pid, "parent_create_time": created})
}

#[test]
fn native_grok_child_requires_the_live_local_terminal_process() {
    seeded(
        &format!(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, terminal_context)
             VALUES ('{FIRST}', 'grok-owner', '{MACHINE}', 'grok', '{PROJECT}', 'active', '{}');
             INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id, locator,
                 locator_key, host_epoch, rows, cols, project_id, session_id)
             VALUES ('{TERMINAL}', 'native', 'gobby', 'live', 'selector-terminal', '{MACHINE}',
                 '{{\"host_terminal_id\":\"selector-terminal\"}}', 'selector-terminal', 'selector-epoch',
                 24, 80, '{PROJECT}', '{FIRST}');",
            terminal_context(424242, 1700000000.25)
        ),
        async |pool| {
            let machine = MACHINE.parse().unwrap();
            let project = PassProject::Project(PROJECT.parse().unwrap());
            let sink = effect_guard();
            let rows = HookRows::new(&pool, &sink, None, machine);
            let mut event = preparation_event("grok-child");
            event.source = SessionSource::Grok;
            event.data.insert("terminal_context".into(), terminal_context(424242, 1700000000.25));
            let before = durable_state(&pool).await;
            let hit = read_preparation_selection(&rows, machine, project, &event, Selection::NativeGrokChild).await;
            let foreign = read_preparation_selection(
                &rows, FOREIGN_MACHINE.parse().unwrap(), project, &event, Selection::NativeGrokChild,
            ).await;
            let cross_project = read_preparation_selection(
                &rows, machine, PassProject::Project(AWAY.parse().unwrap()), &event, Selection::NativeGrokChild,
            ).await;
            event.data.insert("terminal_context".into(), json!({
                "gobby_terminal_id": FIRST,
                "parent_pid": 424242,
                "parent_create_time": 1700000000.25,
            }));
            let missing_terminal = read_preparation_selection(
                &rows, machine, project, &event, Selection::NativeGrokChild,
            ).await;
            event.data.insert("terminal_context".into(), terminal_context(424242, 1700000001.25));
            let reused_pid = read_preparation_selection(&rows, machine, project, &event, Selection::NativeGrokChild).await;
            assert_eq!(durable_state(&pool).await, before);
            assert_candidate(hit, FIRST);
            assert_eq!(foreign, Ok(SelectedSession::Miss));
            assert_eq!(cross_project, Ok(SelectedSession::Miss));
            assert_eq!(missing_terminal, Ok(SelectedSession::Miss));
            assert_eq!(reused_pid, Ok(SelectedSession::Miss));
        },
    );
}

#[test]
fn recover_scopes_candidates_before_ranking_and_refuses_ties() {
    seeded(
        &format!(
            "INSERT INTO machines (id, owner_user_id) VALUES ('{FOREIGN_MACHINE}', '{USER}');
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, transcript_path)
             VALUES ('{FIRST}', 'recover-me', '{MACHINE}', 'codex', '{PROJECT}', 'expired', NULL),
                    ('{SECOND}', 'recover-me', '{FOREIGN_MACHINE}', 'claude', '{PROJECT}', 'active', '/fixture/foreign'),
                    ('{THIRD}', 'recover-tie', '{MACHINE}', 'claude', '{PROJECT}', 'expired', NULL),
                    ('{FOURTH}', 'recover-tie', '{MACHINE}', 'codex', '{PROJECT}', 'expired', NULL);"
        ),
        async |pool| {
            let machine = MACHINE.parse().unwrap();
            let project = PassProject::Project(PROJECT.parse().unwrap());
            let sink = effect_guard();
            let rows = HookRows::new(&pool, &sink, None, machine);
            let mut event = preparation_event("recover-me");
            event.source = SessionSource::Grok;
            let before = durable_state(&pool).await;
            let hit = read_preparation_selection(&rows, machine, project, &event, Selection::Recover).await;
            let away = read_preparation_selection(
                &rows, machine, PassProject::Project(AWAY.parse().unwrap()), &event, Selection::Recover,
            ).await;
            event.session_id = "recover-tie".into();
            let tie = read_preparation_selection(&rows, machine, project, &event, Selection::Recover).await;
            assert_eq!(durable_state(&pool).await, before);
            assert_candidate(hit, FIRST);
            assert_eq!(away, Ok(SelectedSession::Miss));
            assert_eq!(tie, Ok(SelectedSession::Miss));
        },
    );
}

#[test]
fn compact_selects_the_scoped_process_and_refuses_ambiguous_continuations() {
    seeded(
        &format!(
            "INSERT INTO machines (id, owner_user_id) VALUES ('{FOREIGN_MACHINE}', '{USER}');
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, terminal_context)
             VALUES ('{FIRST}', 'compact-local', '{MACHINE}', 'claude', '{PROJECT}', 'expired', '{unique}'),
                    ('{SECOND}', 'compact-foreign', '{FOREIGN_MACHINE}', 'claude', '{PROJECT}', 'awaiting_handoff', '{unique}'),
                    ('{THIRD}', 'compact-tie-a', '{MACHINE}', 'claude', '{PROJECT}', 'awaiting_handoff', '{ambiguous}'),
                    ('{FOURTH}', 'compact-tie-b', '{MACHINE}', 'claude', '{PROJECT}', 'awaiting_handoff', '{ambiguous}');
             INSERT INTO session_variables (session_id, variables) VALUES ('{FIRST}', '{{\"handoff_source\":\"compact\"}}');",
            unique = terminal_context(424242, 1700000000.25),
            ambiguous = terminal_context(424243, 1700000002.25),
        ),
        async |pool| {
            let machine: Uuid = MACHINE.parse().unwrap();
            let project = PassProject::Project(PROJECT.parse().unwrap());
            let sink = effect_guard();
            let rows = HookRows::new(&pool, &sink, None, machine);
            let mut event = preparation_event("compact-observed");
            event.data.insert("terminal_context".into(), terminal_context(424242, 1700000000.25));
            let before = durable_state(&pool).await;
            let hit = read_preparation_selection(&rows, machine, project, &event, Selection::Compact).await;
            let away = read_preparation_selection(
                &rows, machine, PassProject::Project(AWAY.parse().unwrap()), &event, Selection::Compact,
            ).await;
            event.data.insert("terminal_context".into(), terminal_context(424243, 1700000002.25));
            let ambiguous = read_preparation_selection(&rows, machine, project, &event, Selection::Compact).await;
            assert_eq!(durable_state(&pool).await, before);
            assert_candidate(hit, FIRST);
            assert_eq!(away, Ok(SelectedSession::Miss));
            let Ok(SelectedSession::CompactRefusal(detail)) = ambiguous else {
                panic!("expected ambiguous compact refusal, got {ambiguous:?}");
            };
            assert_eq!(detail["error_code"], "compact_identity_ambiguous");
            let ids = detail["conflicting_session_ids"].as_array().expect("the conflicting session IDs");
            assert_eq!(ids.len(), 2);
            assert!(ids.contains(&json!(THIRD)) && ids.contains(&json!(FOURTH)));
        },
    );
}
