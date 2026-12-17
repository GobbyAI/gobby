use std::{sync::Arc, time::Duration};

use gobby_core::postgres_pool::Pool;
use gobby_core::session_variables::mutate_in;
use gobby_workflows::engine::observers::task_bindings::{self, BindingStart};
use gobby_workflows::engine::observers::{ClaimRepair, HubObserverReads, ObserverRead};
use gobby_workflows::event::{HookEventType, SessionSource};
use gobby_workflows::evidence::tool_errors::track_tool_outcome;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{fixture_pool, fixture_runtime, migrated_database, seed_step_fixture};

const OWNER: Uuid = Uuid::from_u128(270);
const CLAIMANT: Uuid = Uuid::from_u128(271);
const TASK: Uuid = Uuid::from_u128(272);

#[test]
fn isolated_native_tool_binding_and_outcome_write_only_admitted_session_variables() {
    let Some(db) = migrated_database() else {
        return;
    };
    seed_step_fixture(db.url(), OWNER);
    let pool = fixture_pool(db.url());
    fixture_runtime().block_on(async {
        seed(&pool).await;
        for session in [OWNER, CLAIMANT] {
            pool.transaction(None, async |txn| {
                mutate_in(txn, session, &["unrelated"], false, |variables| {
                    variables.insert("unrelated".into(), json!({"kept": true}));
                    ((), true)
                })
                .await
            })
            .await
            .expect("seed a variable outside both mutation scopes");
        }

        let mut event = crate::driver_cases::event(SessionSource::Codex);
        event.event_type = HookEventType::BeforeTool;
        event.session_id = CLAIMANT.to_string();
        event.data = json!({
            "verification_execution_id": "fixture", "tool_name": "Read",
            "tool_input": {"file_path": "src/missing.rs"}
        })
        .as_object()
        .expect("fixture event object")
        .clone();
        assert_eq!(
            task_bindings::start(&pool, OWNER, &event)
                .await
                .expect("start binding"),
            BindingStart::Accepted
        );

        event.event_type = HookEventType::AfterTool;
        event.metadata.insert("is_failure".into(), json!(true));
        event
            .data
            .insert("tool_output".into(), json!("read failed"));
        track_tool_outcome(&pool, OWNER, &event)
            .await
            .expect("record failure");
        task_bindings::complete(&pool, OWNER, &event)
            .await
            .expect("complete binding");

        let client = pool.get().await.expect("fixture client");
        let stored = |id| {
            let client = &client;
            async move {
                let row = client
                    .query_one(
                        "SELECT variables::text FROM session_variables WHERE session_id = $1",
                        &[&id],
                    )
                    .await
                    .expect("read stored variables");
                serde_json::from_str::<Value>(&row.get::<_, String>(0))
                    .expect("parse stored variables")
            }
        };
        let owner = stored(OWNER).await;
        assert_eq!(
            owner["task_tool_bindings"]["codex:fixture"]["pending"],
            false
        );
        assert_eq!(owner["open_tool_errors"][0]["count"], 1);
        assert_eq!(owner["unrelated"], json!({"kept": true}));
        assert_eq!(stored(CLAIMANT).await, json!({"unrelated": {"kept": true}}));

        event.metadata.insert("is_failure".into(), json!(false));
        event
            .data
            .insert("tool_output".into(), json!("read succeeded"));
        track_tool_outcome(&pool, OWNER, &event)
            .await
            .expect("resolve matching failure");
        let owner = stored(OWNER).await;
        assert_eq!(owner["open_tool_errors"], json!([]));
        assert_eq!(owner["unrelated"], json!({"kept": true}));
    });
}

async fn seed(pool: &Pool) {
    let client = pool.get().await.expect("fixture client");
    client
        .execute(
            "INSERT INTO sessions
                 (id, external_id, machine_id, source, project_id, seq_num, parent_session_id, status)
             SELECT $2, 'fixture-claimant', machine_id, source, project_id, 2, id, 'active'
             FROM sessions WHERE id = $1",
            &[&OWNER, &CLAIMANT],
        )
        .await
        .expect("seed the active lineage claimant");
    client
        .execute(
            "INSERT INTO tasks (id, project_id, title, seq_num, claimed_by_session_id)
             SELECT $2, project_id, 'fixture-claim', 12, id FROM sessions WHERE id = $1",
            &[&OWNER, &TASK],
        )
        .await
        .expect("seed the owned task");
}

async fn claim_state(pool: &Pool) -> (Option<Uuid>, Vec<String>) {
    let client = pool.get().await.expect("fixture client");
    let owner = client
        .query_one(
            "SELECT claimed_by_session_id FROM tasks WHERE id = $1",
            &[&TASK],
        )
        .await
        .expect("read the claim owner")
        .get(0);
    let actions = client
        .query(
            "SELECT action FROM session_tasks WHERE session_id = $1 AND task_id = $2 ORDER BY action",
            &[&CLAIMANT, &TASK],
        )
        .await
        .expect("read the claimant's link actions")
        .into_iter()
        .map(|row| row.get(0))
        .collect();
    (owner, actions)
}

#[test]
fn isolated_observer_writes_repair_only_the_observed_owner() {
    let Some(db) = migrated_database() else {
        return;
    };
    seed_step_fixture(db.url(), OWNER);
    let pool = Arc::new(fixture_pool(db.url()));
    let reads = HubObserverReads::new(pool.clone());
    fixture_runtime().block_on(async {
        seed(&pool).await;
        let task = TASK.to_string();
        let stale = reads.claim_task(&task, CLAIMANT, Uuid::nil()).await;
        assert_eq!(
            (stale, claim_state(&pool).await),
            (
                ObserverRead::Available(ClaimRepair::Stale),
                (Some(OWNER), Vec::new())
            )
        );

        let repaired = reads.claim_task(&task, CLAIMANT, OWNER).await;
        let selected = reads.variable_subset(CLAIMANT, &["active_task_id"]).await;
        assert_eq!(
            (repaired, claim_state(&pool).await, selected),
            (
                ObserverRead::Available(ClaimRepair::Applied),
                (Some(CLAIMANT), vec!["claimed".to_owned()]),
                ObserverRead::Available(
                    [("active_task_id".into(), json!(TASK))]
                        .into_iter()
                        .collect()
                ),
            )
        );
        assert_eq!(
            reads.claim_task(&task, CLAIMANT, OWNER).await,
            ObserverRead::Available(ClaimRepair::Stale)
        );
    });
}

#[test]
fn isolated_observer_writes_link_both_actions_without_claiming() {
    let Some(db) = migrated_database() else {
        return;
    };
    seed_step_fixture(db.url(), OWNER);
    let pool = Arc::new(fixture_pool(db.url()));
    let reads = HubObserverReads::new(pool.clone());
    fixture_runtime().block_on(async {
        seed(&pool).await;
        let task = TASK.to_string();
        let worked_on = reads.link_task(CLAIMANT, &task, "worked_on").await;
        let claimed = reads.link_task(CLAIMANT, &task, "claimed").await;
        let duplicate = reads.link_task(CLAIMANT, &task, "claimed").await;
        let invalid = reads.link_task(CLAIMANT, &task, "fixture-invalid").await;
        assert_eq!(
            [worked_on, claimed, duplicate, invalid],
            [
                ObserverRead::Available(()),
                ObserverRead::Available(()),
                ObserverRead::Available(()),
                ObserverRead::Unavailable,
            ]
        );
        assert_eq!(
            claim_state(&pool).await,
            (
                Some(OWNER),
                vec!["claimed".to_owned(), "worked_on".to_owned()]
            )
        );
    });
}

#[test]
fn isolated_observer_writes_classify_statement_cancellation_as_deadline() {
    let Some(db) = migrated_database() else {
        return;
    };
    seed_step_fixture(db.url(), OWNER);
    let pool = Arc::new(fixture_pool(db.url()));
    let reads = HubObserverReads::new(pool.clone());
    fixture_runtime().block_on(async {
        seed(&pool).await;
        let holder = pool.get().await.expect("fixture lock holder");
        holder
            .batch_execute("BEGIN; RESET ROLE; LOCK TABLE tasks IN ACCESS EXCLUSIVE MODE")
            .await
            .expect("hold the fixture tasks table lock");
        let writer = pool.get().await.expect("fixture writer");
        writer
            .batch_execute("SET statement_timeout = '1s'")
            .await
            .expect("bound the fixture writer's statements");
        drop(writer);

        let task = TASK.to_string();
        let result = tokio::time::timeout(Duration::from_secs(5), async {
            let claim = reads.claim_task(&task, CLAIMANT, OWNER).await;
            let link = reads.link_task(CLAIMANT, &task, "worked_on").await;
            (claim, link)
        })
        .await;
        holder
            .batch_execute("ROLLBACK")
            .await
            .expect("release the fixture lock");
        assert_eq!(
            result.expect("both observer writes return"),
            (ObserverRead::Deadline, ObserverRead::Deadline)
        );
        drop(holder);
        assert_eq!(claim_state(&pool).await, (Some(OWNER), Vec::new()));
    });
}
