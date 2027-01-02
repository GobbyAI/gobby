#[path = "driver_hub/base_merge_authority.rs"]
mod base_merge_authority;
#[path = "driver_hub/block_metrics.rs"]
mod block_metrics;
#[path = "driver_hub/bundled_bindings.rs"]
mod bundled_bindings;
#[path = "driver_hub/checkout_roots.rs"]
mod checkout_roots;
#[path = "driver_hub/claim_binding.rs"]
mod claim_binding;
#[path = "driver_hub/claim_merge_parity.rs"]
mod claim_merge_parity;
#[path = "driver_hub/dirty_facts.rs"]
mod dirty_facts;
#[path = "support/driver_cases.rs"]
pub mod driver_cases;
#[path = "driver_hub/fence_audit.rs"]
mod fence_audit;
#[path = "driver_hub/ledger_reconcile.rs"]
mod ledger_reconcile;
#[path = "support/lifecycle_fixtures.rs"]
pub mod lifecycle_fixtures;
#[path = "support/lifecycle_rewrite.rs"]
pub mod lifecycle_rewrite;
#[path = "driver_hub/native_gate.rs"]
mod native_gate;
#[path = "driver_hub/observer_projections.rs"]
mod observer_projections;
#[path = "driver_hub/observer_variables.rs"]
mod observer_variables;
#[path = "driver_hub/observer_writes.rs"]
mod observer_writes;
#[path = "driver_hub/ownership_release.rs"]
mod ownership_release;
#[path = "driver_hub/path_host.rs"]
mod path_host;
#[path = "driver_hub/release_bounds.rs"]
mod release_bounds;
#[path = "driver_hub/review_facts.rs"]
mod review_facts;
#[path = "driver_hub/rule_bindings.rs"]
mod rule_bindings;
#[path = "driver_hub/step_completion.rs"]
mod step_completion;
#[path = "support/step_state_fixtures.rs"]
pub mod step_state_fixtures;
#[path = "driver_hub/stop_accounting.rs"]
mod stop_accounting;
#[path = "driver_hub/stop_analysis.rs"]
mod stop_analysis;
#[path = "driver_hub/stop_refusal.rs"]
mod stop_refusal;
#[path = "driver_hub/stop_wait.rs"]
mod stop_wait;
#[path = "support/stored_seat.rs"]
pub mod stored_seat;
mod support;
#[path = "driver_hub/tool_error_replay.rs"]
mod tool_error_replay;
#[path = "driver_hub/unclaimed_work.rs"]
mod unclaimed_work;
#[path = "driver_hub/variable_defaults.rs"]
mod variable_defaults;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use driver_cases::{
    Admission, ClaimMerge, DriverLifecycle, LifecycleContext, ObserveNote, PassRunner, Probe,
    event, input, note_row, step_binding, subject_with_store,
};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_core::session_variables::{SessionVariableMutation, advisory_lock_keys};
use gobby_workflows::definitions::{RuleTriggerEvent, StoredRule};
use gobby_workflows::engine::{
    CleanLedgerRelease,
    driver::{DriverError, DriverOutcome, RuleDriver, SessionBinding},
    eval_context::ProjectRecord,
    native_driver::{DriverStore, HubDriverStore, ReleaseError},
    observers::{HubObserverReads, ObserverRead, SessionRow},
    pass::Outcome,
    tool_class::ToolClassPolicy,
};
use gobby_workflows::event::{HookDecision, HookEventType, HookResponse, SessionSource};
use serde_json::{Value, json};
use step_state_fixtures::seed_step_fixture;
use support::{fixture_pool, fixture_runtime, migrated_database};
use uuid::Uuid;

fn hub_subject(pool: &Pool, probe: Arc<Probe>, rows: Vec<StoredRule>) -> impl RuleDriver {
    subject_with_store(
        rows,
        probe.clone(),
        Arc::new(ObserveNote::standard(probe)),
        HubDriverStore::new(pool),
    )
}

#[test]
fn isolated_observer_session_read_projects_the_stored_row() {
    let Some(db) = migrated_database() else {
        return;
    };
    let session = Uuid::from_u128(225);
    seed_step_fixture(db.url(), session);
    let pool = Arc::new(fixture_pool(db.url()));
    let reads = HubObserverReads::new(pool.clone());
    fixture_runtime().block_on(async {
        let context = json!({"tmux_pane": "%42"});
        let client = pool.get().await.expect("fixture client");
        client
            .execute(
                "UPDATE sessions SET session_type = 'terminal', chat_mode = 'plan',
                 transcript_path = 'fixture.jsonl', context_used_tokens = 700,
                 context_window = 1000, terminal_context = $2 WHERE id = $1",
                &[&session, &context],
            )
            .await
            .expect("seed the stored observer fields");
        drop(client);

        assert_eq!(
            reads.session(session).await,
            ObserverRead::Available(SessionRow {
                session_type: "terminal".into(),
                chat_mode: Some("plan".into()),
                transcript_path: Some("fixture.jsonl".into()),
                context_used_tokens: Some(700),
                context_window: Some(1000),
                parent_session_id: None,
                terminal_context: Some(context),
            })
        );
        assert_eq!(
            reads.session(Uuid::from_u128(226)).await,
            ObserverRead::Missing
        );
    });
}

#[test]
fn isolated_observer_session_read_surfaces_statement_deadline() {
    let Some(db) = migrated_database() else {
        return;
    };
    let pool = Arc::new(fixture_pool(db.url()));
    let reads = HubObserverReads::new(pool.clone());
    fixture_runtime().block_on(async {
        let holder = pool.get().await.expect("fixture lock holder");
        holder
            .batch_execute("BEGIN; RESET ROLE; LOCK TABLE sessions IN ACCESS EXCLUSIVE MODE")
            .await
            .expect("hold the fixture sessions table lock");
        let reader = pool.get().await.expect("fixture reader");
        reader
            .batch_execute("SET statement_timeout = '1s'")
            .await
            .expect("bound the fixture reader's statements");
        drop(reader);

        let outcome =
            tokio::time::timeout(Duration::from_secs(4), reads.session(Uuid::nil())).await;
        holder
            .batch_execute("ROLLBACK")
            .await
            .expect("release the fixture lock");
        assert_eq!(
            outcome.expect("the observer read returns"),
            ObserverRead::Deadline
        );
    });
}

#[test]
fn isolated_observer_session_read_keeps_ordinary_unavailability() {
    let Some(db) = migrated_database() else {
        return;
    };
    let pool = Arc::new(fixture_pool(db.url()));
    let reads = HubObserverReads::new(pool.clone());
    fixture_runtime().block_on(async {
        let client = pool.get().await.expect("fixture client");
        client
            .batch_execute(
                "RESET ROLE; ALTER TABLE sessions RENAME TO fixture_unavailable_sessions",
            )
            .await
            .expect("make the sessions table unavailable in the isolated database");
        drop(client);
        assert_eq!(reads.session(Uuid::nil()).await, ObserverRead::Unavailable);
    });
}

#[test]
fn isolated_target_task_commit_presence_is_project_scoped() {
    let Some(db) = migrated_database() else {
        return;
    };
    seed_step_fixture(db.url(), Uuid::from_u128(220));
    let pool = fixture_pool(db.url());
    let project = Uuid::from_u128(45);
    let foreign = Uuid::from_u128(221);
    let linked = Uuid::from_u128(222);
    let unlinked = Uuid::from_u128(223);
    let missing = Uuid::from_u128(224);
    fixture_runtime().block_on(async {
        let client = pool.get().await.expect("fixture client");
        client
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1::text::uuid, 'other fixture')",
                &[&foreign.to_string()],
            )
            .await
            .expect("seed the other project");
        client
            .execute(
                "INSERT INTO tasks (id, project_id, title, commits) VALUES
                 ($1::text::uuid, $3::text::uuid, 'linked fixture', $4::text::jsonb),
                 ($2::text::uuid, $3::text::uuid, 'unlinked fixture', '[]'::jsonb)",
                &[
                    &linked.to_string(),
                    &unlinked.to_string(),
                    &project.to_string(),
                    &json!(["0123456789abcdef0123456789abcdef01234567"]).to_string(),
                ],
            )
            .await
            .expect("seed both tasks");
        drop(client);

        let unbound = HubDriverStore::new(&pool);
        let bound = HubDriverStore::new(&pool).with_task_commit_presence();
        assert_eq!(
            unbound.target_task_commit_presence(project, linked).await,
            Ok(None)
        );
        assert_eq!(
            bound.target_task_commit_presence(project, linked).await,
            Ok(Some(true))
        );
        assert_eq!(
            bound.target_task_commit_presence(project, unlinked).await,
            Ok(Some(false))
        );
        assert_eq!(
            bound.target_task_commit_presence(foreign, linked).await,
            Ok(None)
        );
        assert_eq!(
            bound.target_task_commit_presence(project, missing).await,
            Ok(None)
        );
    });
}

#[test]
fn isolated_target_task_commit_presence_surfaces_read_failure() {
    let Some(db) = migrated_database() else {
        return;
    };
    let pool = fixture_pool(db.url());
    fixture_runtime().block_on(async {
        let client = pool.get().await.expect("fixture client");
        client
            .batch_execute("RESET ROLE; ALTER TABLE tasks RENAME TO fixture_unavailable_tasks")
            .await
            .expect("make the tasks table unavailable in the isolated database");

        let bound = HubDriverStore::new(&pool).with_task_commit_presence();
        assert_eq!(
            bound
                .target_task_commit_presence(Uuid::from_u128(45), Uuid::from_u128(222))
                .await,
            Err(DriverError::SeamUnavailable)
        );
    });
}

/// Run one pass whose merge waits on the session's variable lock while another writer changes
/// an unrelated key, and return the variables it leaves.
fn merge_after_lock_wait(event_type: HookEventType) -> Option<Value> {
    let db = migrated_database()?;
    let session = Uuid::from_u128(42);
    seed_step_fixture(db.url(), session);
    let pool = fixture_pool(db.url());
    let probe = Arc::new(Probe::default());
    let driver = hub_subject(&pool, probe.clone(), vec![note_row()]);
    let id = session.to_string();
    let key = advisory_lock_keys(&SessionVariableMutation {
        session_id: session,
    })
    .remove(0);
    let after = fixture_runtime().block_on(async {
        let holder = pool.get().await.expect("fixture lock holder");
        holder.execute("INSERT INTO session_variables (session_id, variables, updated_at) VALUES ($1::text::uuid, '{\"fixture_other\":\"original\"}'::jsonb, CURRENT_TIMESTAMP)", &[&id]).await.expect("seed disjoint key");
        holder.execute("SELECT pg_advisory_lock(hashtext($1))", &[&key]).await.expect("hold fixture variable lock");
        let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
        let mut hook = event(SessionSource::Codex);
        hook.event_type = event_type;
        let mut admission = Admission(0);
        let write = driver.evaluate(input(&mut hook, Some(session), &classes, &mut admission));
        tokio::pin!(write);
        let wait_for_lock = async {
            let mut interval = tokio::time::interval(Duration::from_millis(20));
            loop {
                interval.tick().await;
                let waiting: i64 = holder.query_one("SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND NOT granted AND objsubid = 1 AND ((classid::bigint << 32) | objid::bigint) = hashtext($1)::bigint AND database = (SELECT oid FROM pg_database WHERE datname = current_database())", &[&key]).await.expect("observe fixture lock").get(0);
                if waiting > 0 { break waiting; }
            }
        };
        let observation = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::select! {
                completed = &mut write => (None, Some(completed)),
                waiting = wait_for_lock => (Some(waiting), None),
            }
        }).await;
        let before: String = holder.query_one("SELECT variables::text FROM session_variables WHERE session_id = $1::text::uuid", &[&id]).await.expect("read before release").get(0);
        holder.execute("UPDATE session_variables SET variables = variables || '{\"fixture_other\":\"concurrent\"}'::jsonb WHERE session_id = $1::text::uuid", &[&id]).await.expect("write unrelated fixture key");
        holder.execute("SELECT pg_advisory_unlock(hashtext($1))", &[&key]).await.expect("release fixture lock");
        let (waiting, completed) = observation.expect("pass reaches fixture lock or returns");
        let outcome = if let Some(completed) = completed { completed.expect("fixture pass") } else { tokio::time::timeout(Duration::from_secs(3), &mut write).await.expect("finish after release").expect("fixture pass") };
        let after: String = holder.query_one("SELECT variables::text FROM session_variables WHERE session_id = $1::text::uuid", &[&id]).await.expect("read merged fixture").get(0);
        let before: Value = serde_json::from_str(&before).expect("decode snapshot");
        let after: Value = serde_json::from_str(&after).expect("decode snapshot");
        assert_eq!(outcome.eager_changes.get("fixture_seen"), Some(&json!(true)));
        assert_eq!(waiting, Some(1));
        assert_eq!(before, json!({"fixture_other":"original"}));
        after
    });
    Some(after)
}

// A Stop reconciles claims (hooks.py:844-852), and this session owns none. Every pass first
// stores the mark that it loaded the variable defaults (hooks.py:454-477).
#[test]
fn isolated_variable_merge_preserves_unrelated_keys() {
    let Some(after) = merge_after_lock_wait(HookEventType::Stop) else {
        return;
    };
    assert_eq!(
        after,
        json!({
            "fixture_other": "concurrent",
            "fixture_seen": true,
            "_variable_defaults_loaded": true,
            "claimed_tasks": {},
            "task_claimed": false,
            "active_task_id": null,
            "task_has_commits": false,
            "claimed_task_extra_skills": [],
            "unresolvable_claimed_task_extra_skills": [],
            "claimed_task_requires_tdd": false,
            "claimed_task_is_source_work": false,
        })
    );
}

// An AfterTool does not reconcile claims, so the plain merge writes only its change.
#[test]
fn isolated_plain_variable_merge_preserves_unrelated_keys() {
    let Some(after) = merge_after_lock_wait(HookEventType::AfterTool) else {
        return;
    };
    assert_eq!(
        after,
        json!({
            "fixture_other": "concurrent",
            "fixture_seen": true,
            "_variable_defaults_loaded": true,
        })
    );
}

// hooks.py:62,385-386: a canceled statement (SQLSTATE 57014, psycopg `QueryCanceled`) during
// the variable load is a database timeout, which re-raises on every event.
#[test]
fn isolated_canceled_variable_load_is_a_deadline() {
    let Some(db) = migrated_database() else {
        return;
    };
    let pool = fixture_pool(db.url());
    let store = HubDriverStore::new(&pool);
    fixture_runtime().block_on(async {
        let holder = pool.get().await.expect("fixture lock holder");
        holder
            .batch_execute(
                "BEGIN; RESET ROLE; LOCK TABLE session_variables IN ACCESS EXCLUSIVE MODE",
            )
            .await
            .expect("hold fixture table lock");
        let load = store.load(Uuid::from_u128(43));
        tokio::pin!(load);
        let wait_for_lock = async {
            let mut interval = tokio::time::interval(Duration::from_millis(20));
            loop {
                interval.tick().await;
                let waiter = holder.query_opt("SELECT l.pid FROM pg_locks l JOIN pg_stat_activity a ON a.pid = l.pid WHERE l.locktype = 'relation' AND l.relation = 'session_variables'::regclass AND NOT l.granted AND l.database = (SELECT oid FROM pg_database WHERE datname = current_database()) AND a.datname = current_database() AND a.usename = session_user AND a.backend_type = 'client backend' AND a.query LIKE 'SELECT variables::text FROM session_variables%' LIMIT 1", &[]).await.expect("observe fixture lock");
                if let Some(row) = waiter { break row.get::<_, i32>(0); }
            }
        };
        let observed = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::select! {
                loaded = &mut load => panic!("the load returned before reaching the fixture lock: {loaded:?}"),
                waiter = wait_for_lock => waiter,
            }
        }).await;
        let waiter = match observed {
            Ok(waiter) => waiter,
            Err(_) => {
                let waiting: Vec<String> = holder.query("SELECT l.pid, a.usename::text, a.backend_type, a.query FROM pg_locks l JOIN pg_stat_activity a ON a.pid = l.pid WHERE l.locktype = 'relation' AND l.relation = 'session_variables'::regclass AND NOT l.granted AND l.database = (SELECT oid FROM pg_database WHERE datname = current_database()) AND a.datname = current_database()", &[]).await.expect("list fixture lock waiters").iter().map(|row| format!("pid={} usename={:?} backend_type={:?} query={:?}", row.get::<_, i32>(0), row.get::<_, Option<String>>(1), row.get::<_, Option<String>>(2), row.get::<_, Option<String>>(3))).collect();
                panic!("load reaches fixture lock: ungranted session_variables locks in this database: {waiting:?}");
            }
        };
        let canceled: bool = holder.query_one("SELECT pg_cancel_backend($1)", &[&waiter]).await.expect("cancel fixture load").get(0);
        assert!(canceled);
        let loaded = tokio::time::timeout(Duration::from_secs(3), &mut load).await.expect("load returns after cancel");
        holder.batch_execute("ROLLBACK").await.expect("release fixture table lock");
        assert_eq!(loaded, Err(DriverError::DeadlineExceeded));
    });
}

#[test]
fn isolated_workflow_audit_records_only_the_blocking_rule() {
    let Some(db) = migrated_database() else {
        return;
    };
    let session = Uuid::from_u128(42);
    seed_step_fixture(db.url(), session);
    let pool = fixture_pool(db.url());
    let probe = Arc::new(Probe::default());
    let block = StoredRule {
        id: Uuid::from_u128(2),
        name: "fixture-block".into(),
        priority: 20,
        definition: Some(
            json!({"event":"turn_end", "mandatory":true, "effects":[{"type":"block", "reason":"Synthetic observation declined"}]}),
        ),
        ..note_row()
    };
    let driver = hub_subject(&pool, probe, vec![note_row(), block]);
    let id = session.to_string();
    fixture_runtime().block_on(async {
        let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
        let mut hook = event(SessionSource::Codex);
        let mut admission = Admission(0);
        let outcome = driver.evaluate(input(&mut hook, Some(session), &classes, &mut admission)).await.expect("completed fixture pass");
        let reader = pool.get().await.expect("fixture audit reader");
        let rows = reader.query("SELECT rule_id, result, event_type FROM workflow_audit_log WHERE session_id = $1::text::uuid ORDER BY id", &[&id]).await.expect("read fixture audit rows");
        assert_eq!(outcome.eager_changes.get("fixture_seen"), Some(&json!(true)));
        assert_eq!(outcome.response.decision, HookDecision::Block);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].get::<_, String>(0), "fixture-block");
        assert_eq!(rows[0].get::<_, String>(1), "block");
        assert_eq!(rows[0].get::<_, String>(2), "rule_eval");
    });
}

#[test]
fn isolated_suppression_audit_is_bound_and_best_effort() {
    let Some(db) = migrated_database() else {
        return;
    };
    let session = Uuid::from_u128(702);
    seed_step_fixture(db.url(), session);
    let pool = fixture_pool(db.url());
    let block = StoredRule {
        id: Uuid::from_u128(2),
        name: "fixture-block".into(),
        priority: 20,
        definition: Some(json!({
            "event": "turn_end",
            "mandatory": true,
            "effects": [{"type": "block", "reason": "Synthetic observation declined"}]
        })),
        ..note_row()
    };
    let driver = subject_with_store(
        vec![note_row(), block],
        Arc::new(Probe::default()),
        Arc::new(lifecycle_rewrite::subject(
            lifecycle_rewrite::Seams::default(),
        )),
        HubDriverStore::new(&pool),
    );
    let id = session.to_string();
    fixture_runtime().block_on(async {
        let client = pool.get().await.expect("fixture client");
        let variables = json!({
            "_handoff_turn_end_pending": true,
            "current_step": "  fixture-step  "
        });
        client
            .execute(
                "INSERT INTO session_variables (session_id, variables, updated_at) \
                 VALUES ($1::text::uuid, $2::text::jsonb, CURRENT_TIMESTAMP) \
                 ON CONFLICT (session_id) DO UPDATE SET variables = EXCLUDED.variables",
                &[&id, &variables.to_string()],
            )
            .await
            .expect("seed trusted handoff variables");

        let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
        let mut hook = event(SessionSource::Codex);
        let mut admission = Admission(0);
        let outcome = driver
            .evaluate(input(&mut hook, Some(session), &classes, &mut admission))
            .await
            .expect("completed handoff Stop");
        assert_eq!(outcome.response.decision, HookDecision::Allow);

        let audit = client
            .query_one(
                "SELECT result, event_type, rule_id, step, tool_name, condition, reason \
                 FROM workflow_audit_log WHERE session_id = $1::text::uuid",
                &[&id],
            )
            .await
            .expect("exactly one audit row for the suppressed Stop");
        for (column, expected) in [
            ("result", "allow"),
            ("event_type", "rule_eval"),
            ("rule_id", "pending-handoff-delivery"),
            ("step", "fixture-step"),
            ("tool_name", "-"),
            ("condition", "-"),
        ] {
            assert_eq!(audit.get::<_, String>(column), expected, "{column}");
        }
        assert_eq!(
            audit.get::<_, String>("reason"),
            format!("Suppressed 1 turn_end stop gate(s) for pending handoff delivery (session {session}): fixture-block")
        );

        client
            .batch_execute(
                "RESET ROLE; ALTER TABLE workflow_audit_log ADD CONSTRAINT fixture_reject_allow \
                 CHECK (result <> 'allow') NOT VALID",
            )
            .await
            .expect("reject future allow inserts in the isolated database");
        let cleared = client
            .query_one(
                "UPDATE session_variables SET variables = variables - 'fixture_seen' \
                 WHERE session_id = $1::text::uuid RETURNING variables ? 'fixture_seen'",
                &[&id],
            )
            .await
            .expect("clear the first Stop's effect");
        assert!(!cleared.get::<_, bool>(0));

        let mut hook = event(SessionSource::Codex);
        let outcome = driver
            .evaluate(input(&mut hook, Some(session), &classes, &mut admission))
            .await
            .expect("completed handoff Stop despite audit failure");
        assert_eq!(outcome.response.decision, HookDecision::Allow);
        let persisted = client
            .query_one(
                "SELECT (variables -> 'fixture_seen')::text FROM session_variables \
                 WHERE session_id = $1::text::uuid",
                &[&id],
            )
            .await
            .expect("read the second Stop's effect");
        assert_eq!(persisted.get::<_, Option<String>>(0).as_deref(), Some("true"));
        let count = client
            .query_one(
                "SELECT count(*) FROM workflow_audit_log WHERE session_id = $1::text::uuid",
                &[&id],
            )
            .await
            .expect("count audit rows after the rejected insert");
        assert_eq!(count.get::<_, i64>(0), 1);
    });
}

/// The stored block row's descriptive columns.
#[derive(Debug, PartialEq)]
struct BlockRow {
    rule_id: Option<String>,
    step: String,
    tool_name: Option<String>,
    condition: Option<String>,
    reason: Option<String>,
}

/// A before-tool rule with one block effect, evaluated in `order`.
fn block_rule(
    order: u8,
    name: &str,
    when: Option<&str>,
    effect_when: Option<&str>,
    reason: &str,
) -> StoredRule {
    let mut definition = json!({
        "event": "before_tool",
        "mandatory": true,
        "effects": [{"type": "block", "reason": reason}],
    });
    if let Some(when) = when {
        definition["when"] = json!(when);
    }
    if let Some(when) = effect_when {
        definition["effects"][0]["when"] = json!(when);
    }
    StoredRule {
        id: Uuid::from_u128(order.into()),
        name: name.into(),
        priority: order.into(),
        definition: Some(definition),
        ..note_row()
    }
}

/// One pass over the before-tool rules.
fn before_tool_pass() -> ObserveNote {
    ObserveNote {
        triggers: vec![RuleTriggerEvent::BeforeTool],
        ..ObserveNote::standard(Arc::new(Probe::default()))
    }
}

/// Runs the pass, then answers with a scripted final response.
struct FinalAnswer {
    pass: ObserveNote,
    response: HookResponse,
    outcome: Outcome,
}

impl DriverLifecycle for FinalAnswer {
    fn run<'a>(
        &'a self,
        context: LifecycleContext<'a>,
        pass: &'a mut dyn PassRunner,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        Box::pin(async move {
            let passed = self.pass.run(context, pass).await?;
            assert_eq!(passed.response.decision, HookDecision::Block);
            Ok(DriverOutcome {
                response: self.response.clone(),
                outcome: self.outcome,
                ..passed
            })
        })
    }
}

/// Evaluate one before-tool event per (event data, session variables) pair, expect `decision`
/// each time, and return the session's audit rows in write order.
fn block_rows(
    rules: Vec<StoredRule>,
    lifecycle: Arc<dyn DriverLifecycle>,
    decision: HookDecision,
    events: &[(Value, Value)],
) -> Option<Vec<BlockRow>> {
    let db = migrated_database()?;
    let session = Uuid::from_u128(42);
    seed_step_fixture(db.url(), session);
    let pool = fixture_pool(db.url());
    let driver = subject_with_store(
        rules,
        Arc::new(Probe::default()),
        lifecycle,
        HubDriverStore::new(&pool),
    );
    let id = session.to_string();
    Some(fixture_runtime().block_on(async {
        let client = pool.get().await.expect("fixture audit reader");
        let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
        for (data, variables) in events {
            client
                .execute(
                    "INSERT INTO session_variables (session_id, variables, updated_at) \
                     VALUES ($1::text::uuid, $2::text::jsonb, CURRENT_TIMESTAMP) \
                     ON CONFLICT (session_id) DO UPDATE SET variables = EXCLUDED.variables",
                    &[&id, &variables.to_string()],
                )
                .await
                .expect("seed fixture variables");
            let mut hook = event(SessionSource::Codex);
            hook.event_type = HookEventType::BeforeTool;
            hook.data = data.as_object().expect("fixture event data").clone();
            let mut admission = Admission(0);
            let outcome = driver
                .evaluate(input(&mut hook, Some(session), &classes, &mut admission))
                .await
                .expect("completed fixture pass");
            assert_eq!(outcome.response.decision, decision);
        }
        client
            .query(
                "SELECT rule_id, step, tool_name, condition, reason FROM workflow_audit_log \
                 WHERE session_id = $1::text::uuid ORDER BY id",
                &[&id],
            )
            .await
            .expect("read fixture audit rows")
            .iter()
            .map(|row| BlockRow {
                rule_id: row.get(0),
                step: row.get(1),
                tool_name: row.get(2),
                condition: row.get(3),
                reason: row.get(4),
            })
            .collect()
    }))
}

#[test]
fn isolated_failed_block_audit_preserves_the_rule_decision() {
    let Some(db) = migrated_database() else {
        return;
    };
    let session = Uuid::from_u128(703);
    seed_step_fixture(db.url(), session);
    let pool = fixture_pool(db.url());
    let id = session.to_string();
    let driver = subject_with_store(
        vec![block_rule(
            1,
            "fixture-block",
            None,
            None,
            "Fixture decline",
        )],
        Arc::new(Probe::default()),
        Arc::new(before_tool_pass()),
        HubDriverStore::new(&pool),
    );
    fixture_runtime().block_on(async {
        let client = pool.get().await.expect("fixture audit reader");
        let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
        for reject_insert in [false, true] {
            if reject_insert {
                client
                    .batch_execute(
                        "RESET ROLE; ALTER TABLE workflow_audit_log ADD CONSTRAINT \
                         fixture_reject_block CHECK (result <> 'block') NOT VALID",
                    )
                    .await
                    .expect("reject future block inserts in the isolated database");
            }
            let mut hook = event(SessionSource::Codex);
            hook.event_type = HookEventType::BeforeTool;
            hook.data.insert("tool_name".into(), json!("fixture_tool"));
            let mut admission = Admission(0);
            let outcome = driver
                .evaluate(input(&mut hook, Some(session), &classes, &mut admission))
                .await
                .expect("the blocking pass completes despite an audit write failure");
            assert_eq!(outcome.response.decision, HookDecision::Block);
            assert!(
                outcome
                    .response
                    .reason
                    .as_deref()
                    .is_some_and(|reason| reason.contains("Fixture decline")),
                "the rule's reason remains visible: {:?}",
                outcome.response.reason,
            );
            let rows: i64 = client
                .query_one(
                    "SELECT count(*) FROM workflow_audit_log \
                     WHERE session_id = $1::text::uuid AND result = 'block'",
                    &[&id],
                )
                .await
                .expect("read the committed block audit rows")
                .get(0);
            assert_eq!(rows, 1, "only the successful audit insert commits");
        }
    });
}

// block_audit.py:18-31: the rule and effect conditions combine, and the row holds them as
// compact, key-sorted, ASCII-escaped JSON, or "-" when there is none. Every reason is the same,
// so Python builds no aggregate (evaluation.py:176-185) and adds no row for one.
#[test]
fn isolated_block_audit_records_the_condition() {
    let cases: [(&str, Option<&str>, Option<&str>, &str); 6] = [
        ("fixture-none", None, None, "-"),
        ("fixture-rule", Some("1 == 1"), None, r#""1 == 1""#),
        ("fixture-effect", None, Some("2 == 2"), r#""2 == 2""#),
        (
            "fixture-equal",
            Some("1 == 1"),
            Some("1 == 1"),
            r#""1 == 1""#,
        ),
        (
            "fixture-both",
            Some("1 == 1"),
            Some("2 == 2"),
            r#"{"effect":"2 == 2","rule":"1 == 1"}"#,
        ),
        (
            "fixture-escaped",
            Some("'é😀' == 'é😀'"),
            None,
            "\"'\\u00e9\\ud83d\\ude00' == '\\u00e9\\ud83d\\ude00'\"",
        ),
    ];
    let rules = (1..)
        .zip(cases)
        .map(|(order, (name, when, effect_when, _))| {
            block_rule(order, name, when, effect_when, "Declined")
        })
        .collect();
    let Some(rows) = block_rows(
        rules,
        Arc::new(before_tool_pass()),
        HookDecision::Block,
        &[(json!({"tool_name": "fixture_tool"}), json!({}))],
    ) else {
        return;
    };
    let stored: Vec<_> = rows
        .iter()
        .map(|row| (row.rule_id.as_deref(), row.condition.as_deref()))
        .collect();
    let expected: Vec<_> = cases
        .iter()
        .map(|(name, _, _, condition)| (Some(*name), Some(*condition)))
        .collect();
    assert_eq!(stored, expected);
}

// evaluation.py:363-370: each gate's row holds its own rendered reason, without the header the
// response adds. Python cuts it to 4096 characters (block_audit.py:15); the native row keeps it
// whole (docs/port/plan-drift.md). One rule blocks per event, so neither event aggregates.
#[test]
fn isolated_block_audit_records_each_whole_reason() {
    let long = "z".repeat(5_000);
    let Some(rows) = block_rows(
        vec![
            block_rule(
                1,
                "fixture-rendered",
                Some("fixture_label == 'sample'"),
                None,
                "Declined for {{ fixture_label }}",
            ),
            block_rule(
                2,
                "fixture-long",
                Some("fixture_label == 'long'"),
                None,
                &long,
            ),
        ],
        Arc::new(before_tool_pass()),
        HookDecision::Block,
        &[
            (
                json!({"tool_name": "fixture_tool"}),
                json!({"fixture_label": "sample"}),
            ),
            (
                json!({"tool_name": "fixture_tool"}),
                json!({"fixture_label": "long"}),
            ),
        ],
    ) else {
        return;
    };
    let stored: Vec<_> = rows
        .iter()
        .map(|row| (row.rule_id.as_deref(), row.reason.as_deref()))
        .collect();
    assert_eq!(
        stored,
        [
            (Some("fixture-rendered"), Some("Declined for sample")),
            (Some("fixture-long"), Some(long.as_str())),
        ]
    );
}

// event_utils.py:29-54: an MCP call is named by its server and tool, whether native or through
// the proxy; a blank name is stored as "-". A provider's own field name is normalized first
// (_normalization_tools.py:254-260).
#[test]
fn isolated_block_audit_records_the_tool_identity() {
    let cases = [
        (json!({"tool_name": "fixture_tool"}), "fixture_tool"),
        (
            json!({"tool_name": "mcp__fixture-server__fixture__lookup"}),
            "fixture-server:fixture__lookup",
        ),
        (
            json!({
                "tool_name": "mcp__gobby__call_tool",
                "mcp_server": "fixture-server",
                "mcp_tool": "fixture_lookup",
            }),
            "fixture-server:fixture_lookup",
        ),
        (
            json!({
                "tool_name": "mcp__gobby__call_tool",
                "tool_input": {
                    "server_name": "fixture-server",
                    "tool_name": "fixture_write",
                    "arguments": {},
                },
            }),
            "fixture-server:fixture_write",
        ),
        (json!({"function_name": "fixture_alias"}), "fixture_alias"),
        (json!({}), "-"),
    ];
    let events: Vec<_> = cases
        .iter()
        .map(|(data, _)| (data.clone(), json!({})))
        .collect();
    let Some(rows) = block_rows(
        vec![block_rule(1, "fixture-block", None, None, "Declined")],
        Arc::new(before_tool_pass()),
        HookDecision::Block,
        &events,
    ) else {
        return;
    };
    let stored: Vec<_> = rows.iter().map(|row| row.tool_name.as_deref()).collect();
    let expected: Vec<_> = cases.iter().map(|(_, name)| Some(*name)).collect();
    assert_eq!(stored, expected);
}

// evaluation.py:377 reads `current_step` from the live variables, so a rule's write in the same
// pass counts; block_audit.py stores it stripped, or "-" when it is blank or not text.
#[test]
fn isolated_block_audit_records_the_current_step() {
    let advance = StoredRule {
        definition: Some(json!({
            "event": "before_tool",
            "mandatory": true,
            "when": "fixture_advance",
            "effects": [{"type": "set_variable", "variable": "current_step", "value": "fixture-next"}],
        })),
        ..block_rule(1, "fixture-advance", None, None, "")
    };
    let cases = [
        (
            json!({"fixture_advance": false, "current_step": "  fixture-step  "}),
            "fixture-step",
        ),
        (
            json!({"fixture_advance": false, "current_step": "   "}),
            "-",
        ),
        (json!({"fixture_advance": false, "current_step": 7}), "-"),
        (json!({"fixture_advance": false}), "-"),
        (
            json!({"fixture_advance": true, "current_step": "fixture-step"}),
            "fixture-next",
        ),
    ];
    let events: Vec<_> = cases
        .iter()
        .map(|(variables, _)| (json!({"tool_name": "fixture_tool"}), variables.clone()))
        .collect();
    let Some(rows) = block_rows(
        vec![
            advance,
            block_rule(2, "fixture-block", None, None, "Declined"),
        ],
        Arc::new(before_tool_pass()),
        HookDecision::Block,
        &events,
    ) else {
        return;
    };
    let stored: Vec<_> = rows.iter().map(|row| row.step.as_str()).collect();
    let expected: Vec<_> = cases.iter().map(|(_, step)| *step).collect();
    assert_eq!(stored, expected);
}

// evaluation.py:371-372: when the final reason names a rule that is no gate, as an aggregate
// does, one more row holds that name and the whole final reason.
#[test]
fn isolated_block_audit_adds_a_row_for_an_aggregated_reason() {
    let aggregate = "Rule enforced by Gobby: [aggregated:2-gates]\n\
                     1. [fixture-first] First declined\n\
                     2. [fixture-second] Second declined";
    let lifecycle = FinalAnswer {
        pass: before_tool_pass(),
        response: HookResponse {
            decision: HookDecision::Block,
            reason: Some(aggregate.into()),
            ..HookResponse::default()
        },
        outcome: Outcome::Block,
    };
    let Some(rows) = block_rows(
        vec![
            block_rule(1, "fixture-first", Some("1 == 1"), None, "First declined"),
            block_rule(2, "fixture-second", None, None, "Second declined"),
        ],
        Arc::new(lifecycle),
        HookDecision::Block,
        &[(
            json!({"tool_name": "fixture_tool"}),
            json!({"current_step": "fixture-step"}),
        )],
    ) else {
        return;
    };
    let row = |rule: &str, condition: &str, reason: &str| BlockRow {
        rule_id: Some(rule.into()),
        step: "fixture-step".into(),
        tool_name: Some("fixture_tool".into()),
        condition: Some(condition.into()),
        reason: Some(reason.into()),
    };
    assert_eq!(
        rows,
        [
            row("fixture-first", r#""1 == 1""#, "First declined"),
            row("fixture-second", "-", "Second declined"),
            row("aggregated:2-gates", "-", aggregate),
        ]
    );
}

// evaluation.py:308,363: rows are written only when the final decision is a block, so a
// lifecycle that lifts the gates leaves none.
#[test]
fn isolated_lifted_block_writes_no_audit_row() {
    let lifecycle = FinalAnswer {
        pass: before_tool_pass(),
        response: HookResponse::default(),
        outcome: Outcome::MatchedAllow,
    };
    let Some(rows) = block_rows(
        vec![block_rule(1, "fixture-block", None, None, "Declined")],
        Arc::new(lifecycle),
        HookDecision::Allow,
        &[(json!({"tool_name": "fixture_tool"}), json!({}))],
    ) else {
        return;
    };
    assert!(rows.is_empty(), "{rows:?}");
}

/// The claim keys task_claim_projection.py:84-95 writes, plus the change-set note; the
/// extra-skill keys (:96) are pinned in `claim_merge_parity`.
const CLAIM_KEYS: [&str; 5] = [
    "fixture_claim_note",
    "claimed_tasks",
    "task_claimed",
    "active_task_id",
    "task_has_commits",
];

/// A session that claims fixture tasks it does not own.
const OTHER_SESSION: u128 = 131;

/// A fixture task id whose first 8 characters are `a1b2c3` and two hex digits of `n`.
fn task(n: u128) -> Uuid {
    Uuid::from_u128(((0xa1b2_c300 + n) << 96) | n)
}

struct ClaimCase {
    label: &'static str,
    session: u128,
    /// (task, claimed by, closed, seq_num)
    tasks: Vec<(Uuid, Option<u128>, bool, Option<i32>)>,
    stored: Option<Value>,
    changes: Value,
    claims: ClaimMerge,
}

/// Seed each case's session, tasks and stored variables, merge its changes through the hub
/// store, and project the claim keys it leaves (absent and null alike read as null).
fn claim_projection(cases: Vec<ClaimCase>) -> Vec<(&'static str, Value)> {
    let Some(db) = migrated_database() else {
        return Vec::new();
    };
    seed_step_fixture(db.url(), Uuid::from_u128(130));
    let pool = fixture_pool(db.url());
    let store = HubDriverStore::new(&pool);
    fixture_runtime().block_on(async {
        let client = pool.get().await.expect("fixture client");
        let machine = Uuid::from_u128(44).to_string();
        let project = Uuid::from_u128(45).to_string();
        let mut sessions: Vec<u128> = cases.iter().map(|case| case.session).collect();
        sessions.push(OTHER_SESSION);
        for session in sessions {
            client
                .execute(
                    "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num) VALUES ($1::text::uuid, $2, $3::text::uuid, 'codex', $4::text::uuid, $5)",
                    &[
                        &Uuid::from_u128(session).to_string(),
                        &format!("claim-fixture-{session}"),
                        &machine,
                        &project,
                        &i32::try_from(session).expect("fixture seq"),
                    ],
                )
                .await
                .expect("seed claim fixture session");
        }
        let mut projected = Vec::new();
        for case in cases {
            let id = Uuid::from_u128(case.session);
            for (task_id, claimed_by, closed, seq) in &case.tasks {
                let claimed_by = claimed_by.map(|s| Uuid::from_u128(s).to_string());
                client
                    .execute(
                        "INSERT INTO tasks (id, project_id, title, claimed_by_session_id, closed_at, closed_reason, seq_num) VALUES ($1::text::uuid, $2::text::uuid, 'claim fixture', $3::text::uuid, CASE WHEN $4 THEN now() END, CASE WHEN $4 THEN 'fixture' END, $5)",
                        &[&task_id.to_string(), &project, &claimed_by, closed, seq],
                    )
                    .await
                    .expect("seed claim fixture task");
            }
            if let Some(stored) = &case.stored {
                client
                    .execute(
                        "INSERT INTO session_variables (session_id, variables, updated_at) VALUES ($1::text::uuid, $2::text::jsonb, CURRENT_TIMESTAMP)",
                        &[&id.to_string(), &stored.to_string()],
                    )
                    .await
                    .expect("seed stored claim variables");
            }
            let changes = case.changes.as_object().expect("fixture changes").clone();
            let claims = ClaimMerge {
                binding: Some(SessionBinding {
                    external_id: format!("claim-fixture-{}", case.session),
                    ..step_binding(id)
                }),
                ..case.claims
            };
            store
                .merge(id, &changes, &claims)
                .await
                .expect("fixture claim merge");
            let text: String = client
                .query_one(
                    "SELECT variables::text FROM session_variables WHERE session_id = $1::text::uuid",
                    &[&id.to_string()],
                )
                .await
                .expect("read merged claim variables")
                .get(0);
            let variables: Value = serde_json::from_str(&text).expect("decode claim variables");
            let keys = CLAIM_KEYS.iter().map(|key| {
                let value = variables.get(*key).cloned().unwrap_or(Value::Null);
                ((*key).to_owned(), value)
            });
            projected.push((case.label, Value::Object(keys.collect())));
        }
        projected
    })
}

fn short(id: Uuid) -> String {
    id.to_string()[..8].to_owned()
}

// task_claim_projection.py:29-113 via state_manager.py:563-568: a merge that reconciles or
// carries an observed claim rewrites the claim keys from the task rows the session owns
// (claimed by it, not closed): `#seq`, else the id's first 8 characters (:60-62).
// Unpinned: the UUID order of the row locks (:55). The inherited active task (:77-83) and the
// extra-skill refresh (:96) are pinned in `claim_merge_parity`.
#[test]
fn isolated_claim_merge_projects_the_owned_claims() {
    let s1 = 132;
    let s2 = 133;
    let s3 = 134;
    let s4 = 135;
    let (t1, t2, t3, t4, t5, t6, t7, t8) = (
        task(1),
        task(2),
        task(3),
        task(4),
        task(5),
        task(6),
        task(7),
        task(8),
    );
    let reconcile = ClaimMerge {
        reconcile: true,
        observed_claim_task_id: None,
        ..Default::default()
    };
    let note = json!({"fixture_claim_note": "set"});
    let cases = vec![
        ClaimCase {
            label: "reconcile drops lost claims and keeps owned ones",
            session: s1,
            tasks: vec![
                (t1, Some(s1), false, Some(101)),
                (t2, Some(s1), false, None),
                (t3, Some(OTHER_SESSION), false, Some(103)),
                (t4, Some(s1), true, Some(104)),
            ],
            stored: Some(json!({
                "claimed_tasks": {t3.to_string(): "#103", t4.to_string(): "#104"},
                "task_claimed": true,
                "active_task_id": t3.to_string(),
                "task_has_commits": true,
            })),
            changes: note.clone(),
            claims: reconcile.clone(),
        },
        ClaimCase {
            label: "an observed claim without reconcile selects the sole claim",
            session: s2,
            tasks: vec![(t5, Some(s2), false, Some(105))],
            stored: None,
            changes: note.clone(),
            claims: ClaimMerge {
                reconcile: false,
                observed_claim_task_id: Some(t5.to_string()),
                ..Default::default()
            },
        },
        ClaimCase {
            label: "nothing owned clears the claim and the commit flag",
            session: s3,
            tasks: vec![(t6, Some(s3), true, Some(106))],
            stored: Some(json!({
                "claimed_tasks": {t6.to_string(): "#106"},
                "task_claimed": true,
                "active_task_id": t6.to_string(),
                "task_has_commits": true,
            })),
            changes: note.clone(),
            claims: reconcile.clone(),
        },
        ClaimCase {
            label: "a change set's claim keys do not replace the owned claims",
            session: s4,
            tasks: vec![
                (t7, Some(s4), false, Some(107)),
                (t8, Some(OTHER_SESSION), false, Some(108)),
            ],
            stored: Some(json!({
                "claimed_tasks": {t7.to_string(): "#107"},
                "active_task_id": t7.to_string(),
            })),
            changes: json!({
                "fixture_claim_note": "set",
                "claimed_tasks": {t8.to_string(): "#108"},
                "active_task_id": t8.to_string(),
            }),
            claims: reconcile,
        },
    ];
    let observed = claim_projection(cases);
    if observed.is_empty() {
        return;
    }
    let expected = vec![
        (
            "reconcile drops lost claims and keeps owned ones",
            json!({
                "fixture_claim_note": "set",
                "claimed_tasks": {t1.to_string(): "#101", t2.to_string(): short(t2)},
                "task_claimed": true,
                "active_task_id": null,
                "task_has_commits": true,
            }),
        ),
        (
            "an observed claim without reconcile selects the sole claim",
            json!({
                "fixture_claim_note": "set",
                "claimed_tasks": {t5.to_string(): "#105"},
                "task_claimed": true,
                "active_task_id": t5.to_string(),
                "task_has_commits": null,
            }),
        ),
        (
            "nothing owned clears the claim and the commit flag",
            json!({
                "fixture_claim_note": "set",
                "claimed_tasks": {},
                "task_claimed": false,
                "active_task_id": null,
                "task_has_commits": false,
            }),
        ),
        (
            "a change set's claim keys do not replace the owned claims",
            json!({
                "fixture_claim_note": "set",
                "claimed_tasks": {t7.to_string(): "#107"},
                "task_claimed": true,
                "active_task_id": t7.to_string(),
                "task_has_commits": null,
            }),
        ),
    ];
    assert_eq!(observed, expected);
}

// Born passing. state_manager.py:570-574: a merge that neither reconciles nor carries an
// observed claim writes only its changes, so a lost claim stays as stored.
#[test]
fn born_passing_isolated_plain_merge_leaves_the_claim_keys() {
    let s1 = 136;
    let t3 = task(9);
    let stored = json!({
        "claimed_tasks": {t3.to_string(): "#109"},
        "task_claimed": true,
        "active_task_id": t3.to_string(),
        "task_has_commits": true,
    });
    let observed = claim_projection(vec![ClaimCase {
        label: "plain merge",
        session: s1,
        tasks: vec![(t3, Some(OTHER_SESSION), false, Some(109))],
        stored: Some(stored),
        changes: json!({"fixture_claim_note": "set"}),
        claims: ClaimMerge::default(),
    }]);
    if observed.is_empty() {
        return;
    }
    assert_eq!(
        observed,
        vec![(
            "plain merge",
            json!({
                "fixture_claim_note": "set",
                "claimed_tasks": {t3.to_string(): "#109"},
                "task_claimed": true,
                "active_task_id": t3.to_string(),
                "task_has_commits": true,
            }),
        )]
    );
}

/// What another writer met, and what the merge left, when the writer ran between the merge's
/// task read and its variable lock.
struct ClaimGap {
    /// SQLSTATE from probing each task row the merge must hold: owned, stored, observed, change.
    row_locks: Vec<Option<String>>,
    /// SQLSTATE of each statement the writer ran.
    writes: Vec<Option<String>>,
    /// The `claimed_tasks` the merge stored.
    claimed: Value,
    /// The open claims the task rows show afterwards, in the same shape.
    owned: Value,
}

const WAITING_FOR_VARIABLES: &str = "SELECT EXISTS (SELECT 1 FROM pg_locks \
     WHERE locktype = 'advisory' AND NOT granted AND objsubid = 1 \
     AND ((classid::bigint << 32) | objid::bigint) = hashtext($1)::bigint \
     AND database = (SELECT oid FROM pg_database WHERE datname = current_database()))";

/// Run one claim merge for a session that owns `task(10)`, holding its variable lock so that
/// `writes` (each takes the session as `$1` and its task as `$2`) run in the gap.
fn merge_across_a_gap(writes: &[(&str, Uuid)]) -> Option<ClaimGap> {
    let db = migrated_database()?;
    let session = Uuid::from_u128(137);
    seed_step_fixture(db.url(), session);
    let pool = fixture_pool(db.url());
    let store = HubDriverStore::new(&pool);
    let id = session.to_string();
    let project = Uuid::from_u128(45).to_string();
    let key = advisory_lock_keys(&SessionVariableMutation {
        session_id: session,
    })
    .remove(0);
    let (owned, stored, observed, change) = (task(10), task(12), task(13), task(14));
    let changes = json!({"claimed_tasks": {change.to_string(): "#114"}});
    let changes = changes.as_object().expect("fixture changes");
    let claims = ClaimMerge {
        reconcile: true,
        observed_claim_task_id: Some(observed.to_string()),
        binding: Some(step_binding(session)),
        ..Default::default()
    };
    let gap = fixture_runtime().block_on(async {
        let writer = pool.get().await.expect("fixture writer");
        for n in 10..=14 {
            let claimed_by = (n == 10).then_some(&id);
            let seq = i32::try_from(100 + n).expect("fixture seq");
            writer
                .execute(
                    "INSERT INTO tasks (id, project_id, title, claimed_by_session_id, seq_num) \
                     VALUES ($1::text::uuid, $2::text::uuid, 'claim fixture', $3::text::uuid, $4)",
                    &[&task(n).to_string(), &project, &claimed_by, &seq],
                )
                .await
                .expect("seed claim fixture task");
        }
        let variables = json!({
            "claimed_tasks": {owned.to_string(): "#110", stored.to_string(): "#112"},
        });
        writer
            .execute(
                "INSERT INTO session_variables (session_id, variables, updated_at) \
                 VALUES ($1::text::uuid, $2::text::jsonb, CURRENT_TIMESTAMP)",
                &[&id, &variables.to_string()],
            )
            .await
            .expect("seed stored claims");
        writer
            .execute("SELECT pg_advisory_lock(hashtext($1))", &[&key])
            .await
            .expect("hold fixture variable lock");
        let merge = store.merge(session, changes, &claims);
        tokio::pin!(merge);
        let wait_for_lock = async {
            let mut interval = tokio::time::interval(Duration::from_millis(20));
            loop {
                interval.tick().await;
                let row = writer.query_one(WAITING_FOR_VARIABLES, &[&key]).await;
                let waiting: bool = row.expect("observe fixture lock").get(0);
                if waiting {
                    break;
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(3), async {
            tokio::select! {
                merged = &mut merge => panic!("the merge never waited: {merged:?}"),
                () = wait_for_lock => (),
            }
        })
        .await
        .expect("merge reaches the variable lock");

        let mut row_locks = Vec::new();
        for task_id in [owned, stored, observed, change] {
            let probe = writer
                .execute(
                    "SELECT 1 FROM tasks WHERE id = $1::text::uuid FOR UPDATE NOWAIT",
                    &[&task_id.to_string()],
                )
                .await;
            row_locks.push(probe.err().map(|error| {
                let code = error.code().expect("a server error");
                code.code().to_owned()
            }));
        }
        writer
            .batch_execute("SET lock_timeout = '250ms'")
            .await
            .expect("bound the writer's lock waits");
        let mut written = Vec::new();
        for (sql, task_id) in writes {
            let write = writer.execute(*sql, &[&id, &task_id.to_string()]).await;
            written.push(write.err().map(|error| {
                let code = error.code().expect("a server error");
                code.code().to_owned()
            }));
        }
        writer
            .execute("SELECT pg_advisory_unlock(hashtext($1))", &[&key])
            .await
            .expect("release fixture variable lock");
        tokio::time::timeout(Duration::from_secs(3), &mut merge)
            .await
            .expect("finish after release")
            .expect("fixture claim merge");
        let row = writer
            .query_one(
                "SELECT (SELECT (variables->'claimed_tasks')::text FROM session_variables \
                 WHERE session_id = $1::text::uuid), \
                 (SELECT coalesce(jsonb_object_agg(id::text, '#' || seq_num), '{}')::text \
                 FROM tasks WHERE claimed_by_session_id = $1::text::uuid AND closed_at IS NULL)",
                &[&id],
            )
            .await
            .expect("read merged claims");
        let decode = |column: usize| -> Value {
            let text: String = row.get(column);
            serde_json::from_str(&text).expect("decode claims")
        };
        ClaimGap {
            row_locks,
            writes: written,
            claimed: decode(0),
            owned: decode(1),
        }
    });
    Some(gap)
}

// task_claim_projection.py:43-57, :72-75: the merge holds every task row it may project before it
// waits for the variable lock, and a claim stored during that wait widens the set and retries.
#[test]
fn isolated_claim_merge_keeps_a_claim_stored_in_the_gap() {
    let arriving = task(11);
    let Some(gap) = merge_across_a_gap(&[
        (
            "UPDATE tasks SET claimed_by_session_id = $1::text::uuid WHERE id = $2::text::uuid",
            arriving,
        ),
        (
            "UPDATE session_variables SET variables = \
             jsonb_set(variables, ARRAY['claimed_tasks', $2::text], '\"#111\"') \
             WHERE session_id = $1::text::uuid",
            arriving,
        ),
    ]) else {
        return;
    };
    let both = json!({task(10).to_string(): "#110", arriving.to_string(): "#111"});
    let held = Some("55P03".to_owned());
    assert_eq!(
        (gap.row_locks, gap.writes, gap.claimed, gap.owned),
        (vec![held; 4], vec![None, None], both.clone(), both)
    );
}

// task_claim_projection.py:51-57: a claim cannot be closed, released or transferred between the
// task read and the variable lock, so the merge never writes a lost claim back as owned.
#[test]
fn isolated_claim_merge_never_restores_a_claim_closed_in_the_gap() {
    let Some(gap) = merge_across_a_gap(&[(
        "UPDATE tasks SET closed_at = now(), closed_reason = 'fixture' \
         WHERE id = $2::text::uuid AND claimed_by_session_id = $1::text::uuid",
        task(10),
    )]) else {
        return;
    };
    let sole = json!({task(10).to_string(): "#110"});
    assert_eq!(
        (gap.writes, gap.claimed, gap.owned),
        (vec![Some("55P03".to_owned())], sole.clone(), sole)
    );
}

// task_claim_projection.py:46-57: the observed id is bound as a uuid, so a malformed one fails
// the merge and nothing is written.
#[test]
fn isolated_malformed_observed_claim_fails_the_merge() {
    let Some(db) = migrated_database() else {
        return;
    };
    let session = Uuid::from_u128(138);
    seed_step_fixture(db.url(), session);
    let pool = fixture_pool(db.url());
    let store = HubDriverStore::new(&pool);
    let id = session.to_string();
    let changes = json!({"fixture_claim_note": "set"});
    let changes = changes.as_object().expect("fixture changes");
    let claims = ClaimMerge {
        reconcile: false,
        observed_claim_task_id: Some("fixture-not-a-uuid".to_owned()),
        binding: Some(step_binding(session)),
        ..Default::default()
    };
    let stored = json!({"fixture_claim_note": "original"});
    let (merged, after) = fixture_runtime().block_on(async {
        let client = pool.get().await.expect("fixture client");
        client
            .execute(
                "INSERT INTO session_variables (session_id, variables, updated_at) \
                 VALUES ($1::text::uuid, $2::text::jsonb, CURRENT_TIMESTAMP)",
                &[&id, &stored.to_string()],
            )
            .await
            .expect("seed fixture variables");
        let merged = store.merge(session, changes, &claims).await;
        let after: String = client
            .query_one(
                "SELECT variables::text FROM session_variables WHERE session_id = $1::text::uuid",
                &[&id],
            )
            .await
            .expect("read fixture variables")
            .get(0);
        let after: Value = serde_json::from_str(&after).expect("decode fixture variables");
        (merged, after)
    });
    assert_eq!((merged, after), (Err(DriverError::SeamUnavailable), stored));
}

// hooks.py:864-865, :889-895: a canceled statement (SQLSTATE 57014, psycopg `QueryCanceled`)
// during a merge is a database timeout, wherever the merge waits: the plain path on the variable
// lock, the claim path on a task row or on the variable lock.
#[test]
fn isolated_canceled_merges_are_deadlines() {
    let Some(db) = migrated_database() else {
        return;
    };
    let session = Uuid::from_u128(139);
    seed_step_fixture(db.url(), session);
    let pool = fixture_pool(db.url());
    let store = HubDriverStore::new(&pool);
    let id = session.to_string();
    let key = advisory_lock_keys(&SessionVariableMutation {
        session_id: session,
    })
    .remove(0);
    let changes = json!({"fixture_claim_note": "set"});
    let changes = changes.as_object().expect("fixture changes");
    let stored = json!({"fixture_claim_note": "original"});
    let reconcile = ClaimMerge {
        reconcile: true,
        observed_claim_task_id: None,
        binding: Some(step_binding(session)),
        ..Default::default()
    };
    let owned = task(15).to_string();
    let variable_lock = format!("SELECT pg_advisory_xact_lock(hashtext('{key}'))");
    let row_lock = format!("SELECT 1 FROM tasks WHERE id = '{owned}' FOR UPDATE");
    let cases = [
        (
            "plain, variable lock",
            ClaimMerge::default(),
            &variable_lock,
        ),
        ("claim, task row", reconcile.clone(), &row_lock),
        ("claim, variable lock", reconcile, &variable_lock),
    ];
    let observed = fixture_runtime().block_on(async {
        let holder = pool.get().await.expect("fixture lock holder");
        // Only the login role may cancel the merge's backend.
        holder
            .batch_execute("RESET ROLE")
            .await
            .expect("use the login role");
        holder
            .execute(
                "INSERT INTO session_variables (session_id, variables, updated_at) \
                 VALUES ($1::text::uuid, $2::text::jsonb, CURRENT_TIMESTAMP)",
                &[&id, &stored.to_string()],
            )
            .await
            .expect("seed fixture variables");
        holder
            .execute(
                "INSERT INTO tasks (id, project_id, title, claimed_by_session_id, seq_num) \
                 VALUES ($1::text::uuid, $2::text::uuid, 'claim fixture', $3::text::uuid, 115)",
                &[&owned, &Uuid::from_u128(45).to_string(), &id],
            )
            .await
            .expect("seed claim fixture task");
        let mut observed = Vec::new();
        for (path, claims, lock) in cases {
            holder
                .batch_execute(&format!("BEGIN; {lock}"))
                .await
                .expect("hold fixture lock");
            let merge = store.merge(session, changes, &claims);
            tokio::pin!(merge);
            let wait_for_lock = async {
                let mut interval = tokio::time::interval(Duration::from_millis(20));
                loop {
                    interval.tick().await;
                    let waiter = holder
                        .query_opt(
                            "SELECT pid FROM pg_locks WHERE NOT granted \
                             AND pg_backend_pid() = ANY(pg_blocking_pids(pid))",
                            &[],
                        )
                        .await
                        .expect("observe fixture lock");
                    if let Some(row) = waiter {
                        break row.get::<_, i32>(0);
                    }
                }
            };
            let waiter = tokio::time::timeout(Duration::from_secs(3), async {
                tokio::select! {
                    merged = &mut merge => panic!("{path}: the merge never waited: {merged:?}"),
                    waiter = wait_for_lock => waiter,
                }
            })
            .await
            .expect("merge reaches the fixture lock");
            let canceled: bool = holder
                .query_one("SELECT pg_cancel_backend($1)", &[&waiter])
                .await
                .expect("cancel fixture merge")
                .get(0);
            assert!(canceled);
            let merged = tokio::time::timeout(Duration::from_secs(3), &mut merge)
                .await
                .expect("merge returns after cancel");
            holder
                .batch_execute("ROLLBACK")
                .await
                .expect("release fixture lock");
            let after: String = holder
                .query_one(
                    "SELECT variables::text FROM session_variables \
                     WHERE session_id = $1::text::uuid",
                    &[&id],
                )
                .await
                .expect("read fixture variables")
                .get(0);
            let after: Value = serde_json::from_str(&after).expect("decode fixture variables");
            observed.push((path, merged, after));
        }
        observed
    });
    let deadline: Result<(), DriverError> = Err(DriverError::DeadlineExceeded);
    assert_eq!(
        observed,
        vec![
            ("plain, variable lock", deadline.clone(), stored.clone()),
            ("claim, task row", deadline.clone(), stored.clone()),
            ("claim, variable lock", deadline, stored),
        ]
    );
}

/// projects.py:393-398 and project_checkouts.py:363-376. A checkout-free project, an unknown
/// machine and an unknown project all leave Python's project unresolved, so each reads as none.
#[test]
fn isolated_project_read_names_this_machines_checkout() {
    let Some(db) = migrated_database() else {
        return;
    };
    let session = Uuid::from_u128(47);
    seed_step_fixture(db.url(), session);
    let pool = fixture_pool(db.url());
    let (machine, other_machine) = (Uuid::from_u128(44), Uuid::from_u128(48));
    let project = Uuid::from_u128(45);
    let checkout_free = Uuid::from_u128(2);
    let found = |root: Option<&str>| {
        Ok(Some(ProjectRecord {
            name: "step-fixture".into(),
            root: root.map(Into::into),
        }))
    };
    fixture_runtime().block_on(async {
        let client = pool.get().await.expect("fixture client");
        client
            .execute(
                "INSERT INTO machines (id, hostname, owner_user_id)
                 SELECT $1::text::uuid, 'other-fixture', owner_user_id FROM machines
                 WHERE id = $2::text::uuid",
                &[&other_machine.to_string(), &machine.to_string()],
            )
            .await
            .expect("seed the other machine");
        client
            .execute(
                "INSERT INTO project_checkouts (machine_id, project_id, root_path)
                 VALUES ($1::text::uuid, $2::text::uuid, '/synthetic/root')",
                &[&machine.to_string(), &project.to_string()],
            )
            .await
            .expect("seed the checkout");
        client
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1::text::uuid, 'fixture-free')
                 ON CONFLICT DO NOTHING",
                &[&checkout_free.to_string()],
            )
            .await
            .expect("seed the checkout-free project");

        let here = HubDriverStore::new(&pool).with_machine_id(machine);
        let elsewhere = HubDriverStore::new(&pool).with_machine_id(other_machine);
        let unbound = HubDriverStore::new(&pool);
        assert_eq!(here.project(project).await, found(Some("/synthetic/root")));
        assert_eq!(elsewhere.project(project).await, found(None));
        assert_eq!(unbound.project(project).await, Ok(None));
        assert_eq!(here.project(checkout_free).await, Ok(None));
        assert_eq!(here.project(Uuid::from_u128(99)).await, Ok(None));

        // The read by ID ignores `deleted_at`.
        client
            .execute(
                "UPDATE projects SET deleted_at = now() WHERE id = $1::text::uuid",
                &[&project.to_string()],
            )
            .await
            .expect("delete the project");
        assert_eq!(here.project(project).await, found(Some("/synthetic/root")));
    });
}

/// Applies each batch of clean-ledger releases through the pass, then runs the note pass.
struct ReleaseFirst {
    batches: Vec<Vec<CleanLedgerRelease>>,
    answers: Mutex<Vec<Result<(), ReleaseError>>>,
    note: ObserveNote,
}

impl DriverLifecycle for ReleaseFirst {
    fn run<'a>(
        &'a self,
        context: LifecycleContext<'a>,
        pass: &'a mut dyn PassRunner,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        Box::pin(async move {
            for batch in &self.batches {
                let answer = pass.release_clean_ledger(batch).await;
                self.answers.lock().expect("fixture answers").push(answer);
            }
            self.note.run(context, pass).await
        })
    }
}

/// commit_guard.py:731-754: each owner is released in its own transaction, a failed owner is
/// passed over and the rest are still tried, and the first error is answered after the last
/// owner. The root is normalized before the transaction (task_claim_state.py:148-155). A
/// missing row writes nothing (state_manager.py:367-395), and malformed live starts leave
/// their owner's row as stored without a store error.
#[test]
fn isolated_clean_ledger_release_continues_past_a_failed_owner() {
    let Some(db) = migrated_database() else {
        return;
    };
    let caller = Uuid::from_u128(230);
    seed_step_fixture(db.url(), caller);
    let refused = Uuid::from_u128(231);
    let released = Uuid::from_u128(232);
    let missing = Uuid::from_u128(233);
    let malformed = Uuid::from_u128(234);
    let root = "/p4b-fixture-missing/main";
    let pool = fixture_pool(db.url());
    let release = |owner: Uuid| CleanLedgerRelease {
        owner_session_id: owner.to_string(),
        checkout_root: "/p4b-fixture-missing/x/../main".to_owned(),
        paths: ["a.py".to_owned()].into(),
    };
    let probe = Arc::new(Probe::default());
    let lifecycle = Arc::new(ReleaseFirst {
        batches: vec![
            vec![
                release(refused),
                release(released),
                release(missing),
                release(malformed),
            ],
            vec![release(malformed)],
        ],
        answers: Mutex::new(Vec::new()),
        note: ObserveNote::standard(probe.clone()),
    });
    let driver = subject_with_store(
        vec![note_row()],
        probe,
        lifecycle.clone(),
        HubDriverStore::new(&pool),
    );
    let row_text = "SELECT session_variables::text FROM session_variables \
                    WHERE session_id = $1::text::uuid";
    fixture_runtime().block_on(async {
        let client = pool.get().await.expect("fixture client");
        for (seq, owner) in [
            (2_i32, refused),
            (3, released),
            (4, missing),
            (5, malformed),
        ] {
            client
                .execute(
                    "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num)
                     VALUES ($1::text::uuid, $2, $3::text::uuid, 'codex', $4::text::uuid, $5)",
                    &[
                        &owner.to_string(),
                        &format!("release-fixture-{seq}"),
                        &Uuid::from_u128(44).to_string(),
                        &Uuid::from_u128(45).to_string(),
                        &seq,
                    ],
                )
                .await
                .expect("seed an owner session");
        }
        for (owner, variables) in [
            (
                refused,
                json!({
                    "session_dirty_files": ["a.py"],
                    "session_dirty_file_checkouts": {root: ["a.py"]},
                    "task_live_edit_starts": {},
                }),
            ),
            (
                released,
                json!({
                    "fixture_other": "kept",
                    "session_dirty_files": ["a.py", "b.py"],
                    "session_dirty_file_checkouts": {root: ["a.py", "b.py"]},
                    "task_live_edit_starts": {"t1": {root: {"a.py": 1, "b.py": 2}}},
                }),
            ),
            (
                malformed,
                json!({
                    "session_dirty_files": ["a.py"],
                    "session_dirty_file_checkouts": {},
                    "task_live_edit_starts": "x",
                }),
            ),
        ] {
            client
                .execute(
                    "INSERT INTO session_variables (session_id, variables, updated_at)
                     VALUES ($1::text::uuid, $2::text::jsonb, CURRENT_TIMESTAMP)",
                    &[&owner.to_string(), &variables.to_string()],
                )
                .await
                .expect("seed owner variables");
        }
        client
            .batch_execute(&format!(
                "RESET ROLE;
                 CREATE FUNCTION fixture_refuse_release() RETURNS trigger LANGUAGE plpgsql
                 AS $$ BEGIN RAISE EXCEPTION 'fixture release refused'; END $$;
                 CREATE TRIGGER fixture_refuse_release BEFORE UPDATE ON session_variables
                 FOR EACH ROW WHEN (OLD.session_id = '{refused}'::uuid)
                 EXECUTE FUNCTION fixture_refuse_release();"
            ))
            .await
            .expect("refuse one owner's write in the isolated database");
        let mut before = Vec::new();
        for owner in [refused, malformed] {
            let row = client
                .query_one(row_text, &[&owner.to_string()])
                .await
                .expect("read the owner row");
            before.push(row.get::<_, String>(0));
        }

        let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
        let mut hook = event(SessionSource::Codex);
        let mut admission = Admission(0);
        driver
            .evaluate(input(&mut hook, Some(caller), &classes, &mut admission))
            .await
            .expect("completed fixture pass");

        assert_eq!(
            *lifecycle.answers.lock().expect("fixture answers"),
            vec![Err(ReleaseError::Database), Ok(())]
        );
        let mut after = Vec::new();
        for owner in [refused, malformed] {
            let row = client
                .query_one(row_text, &[&owner.to_string()])
                .await
                .expect("read the owner row");
            after.push(row.get::<_, String>(0));
        }
        assert_eq!(after, before);
        let variables: String = client
            .query_one(
                "SELECT variables::text FROM session_variables WHERE session_id = $1::text::uuid",
                &[&released.to_string()],
            )
            .await
            .expect("read the released owner")
            .get(0);
        assert_eq!(
            serde_json::from_str::<Value>(&variables).expect("decode the released owner"),
            json!({
                "fixture_other": "kept",
                "session_dirty_files": ["b.py"],
                "session_dirty_file_checkouts": {root: ["b.py"]},
                "task_live_edit_starts": {"t1": {root: {"b.py": 2}}},
            })
        );
        let missing_rows: i64 = client
            .query_one(
                "SELECT count(*) FROM session_variables WHERE session_id = $1::text::uuid",
                &[&missing.to_string()],
            )
            .await
            .expect("count the missing owner's rows")
            .get(0);
        assert_eq!(missing_rows, 0);
    });
}
