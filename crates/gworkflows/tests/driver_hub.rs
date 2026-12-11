#[path = "support/driver_cases.rs"]
pub mod driver_cases;
#[path = "support/step_state_fixtures.rs"]
pub mod step_state_fixtures;
mod support;

use std::sync::Arc;
use std::time::Duration;

use driver_cases::{Admission, ObserveNote, Probe, event, input, note_row, subject_with_store};
use gobby_core::postgres_pool::Pool;
use gobby_core::session_variables::{SessionVariableMutation, advisory_lock_keys};
use gobby_workflows::definitions::StoredRule;
use gobby_workflows::engine::{
    driver::{DriverError, RuleDriver},
    native_driver::{DriverStore, HubDriverStore},
    tool_class::ToolClassPolicy,
};
use gobby_workflows::event::{HookDecision, SessionSource};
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
fn isolated_variable_merge_preserves_unrelated_keys() {
    let Some(db) = migrated_database() else {
        return;
    };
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
    fixture_runtime().block_on(async {
        let holder = pool.get().await.expect("fixture lock holder");
        holder.execute("INSERT INTO session_variables (session_id, variables, updated_at) VALUES ($1::text::uuid, '{\"fixture_other\":\"original\"}'::jsonb, CURRENT_TIMESTAMP)", &[&id]).await.expect("seed disjoint key");
        holder.execute("SELECT pg_advisory_lock(hashtext($1))", &[&key]).await.expect("hold fixture variable lock");
        let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
        let mut hook = event(SessionSource::Codex);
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
        assert_eq!(after, json!({"fixture_other":"concurrent","fixture_seen":true}));
    });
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
