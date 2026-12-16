#[path = "support/driver_cases.rs"]
pub mod driver_cases;
#[path = "support/lifecycle_fixtures.rs"]
pub mod lifecycle_fixtures;
#[path = "support/lifecycle_rewrite.rs"]
pub mod lifecycle_rewrite;
#[path = "support/step_state_fixtures.rs"]
pub mod step_state_fixtures;
mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use driver_cases::{Admission, Probe, event, input, subject_with_store};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_workflows::engine::driver::{DriverError, DriverInput, DriverOutcome, RuleDriver};
use gobby_workflows::engine::lifecycle::HubActiveStepRead;
use gobby_workflows::engine::native_driver::{
    BlockAuditRow, ClaimMerge, DriverStore, HubDriverStore,
};
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::event::{HookEventType, SessionSource};
use lifecycle_rewrite::{Seams, object};
use serde_json::{Map, Value, json};
use step_state_fixtures::seed_step_fixture;
use support::{fixture_pool, fixture_runtime, migrated_database};
use uuid::Uuid;

const SESSION: Uuid = Uuid::from_u128(623);
const PENDING: &str = "enforce_pending_step_transition_notice";
const NOTICE: &str = "Step transition: collecting -> ready\nReady to proceed";

struct Store<'a> {
    hub: HubDriverStore<'a>,
    reject_merge: &'a AtomicBool,
}

impl DriverStore for Store<'_> {
    fn load(&self, session_id: Uuid) -> BoxFut<'_, Result<Map<String, Value>, DriverError>> {
        self.hub.load(session_id)
    }

    fn merge<'a>(
        &'a self,
        session_id: Uuid,
        changes: &'a Map<String, Value>,
        claims: &'a ClaimMerge,
    ) -> BoxFut<'a, Result<(), DriverError>> {
        if self.reject_merge.load(Ordering::Relaxed) {
            return Box::pin(async { Err(DriverError::InputUnavailable) });
        }
        self.hub.merge(session_id, changes, claims)
    }

    fn audit<'a>(
        &'a self,
        session_id: Uuid,
        step: &'a str,
        tool_name: &'a str,
        rows: &'a [BlockAuditRow<'a>],
    ) -> BoxFut<'a, ()> {
        self.hub.audit(session_id, step, tool_name, rows)
    }
}

fn driver<'a>(pool: &'a Arc<Pool>, reject_merge: &'a AtomicBool) -> impl RuleDriver + 'a {
    let lifecycle = lifecycle_rewrite::subject(Seams::default())
        .with_active_step_read(Arc::new(HubActiveStepRead::new(pool.clone())));
    subject_with_store(
        Vec::new(),
        Arc::new(Probe::default()),
        Arc::new(lifecycle),
        Store {
            hub: HubDriverStore::new(pool),
            reject_merge,
        },
    )
}

async fn deliver(
    driver: &impl RuleDriver,
    kind: HookEventType,
) -> Result<DriverOutcome, DriverError> {
    let mut hook = event(SessionSource::Codex);
    hook.event_type = kind;
    if kind == HookEventType::AfterTool {
        hook.metadata = object(json!({
            "_native_hook_type": "PostToolUse",
            "_mcp_proxy_direct_after_tool": true,
        }));
        hook.data = object(json!({
            "tool_name": "mcp__gobby__call_tool",
            "tool_input": {"server_name": "fixture-server", "tool_name": "signal", "arguments": {}},
            "tool_output": {"success": true},
        }));
    } else {
        hook.metadata = object(json!({"_native_hook_type": "UserPromptSubmit"}));
    }
    driver
        .evaluate(DriverInput {
            supports_model_context: kind == HookEventType::BeforeAgent,
            ..input(
                &mut hook,
                Some(SESSION),
                &ToolClassPolicy::default(),
                &mut Admission(0),
            )
        })
        .await
}

async fn seed_policy(pool: &Pool, steps: Value, local: Value, session: Value) {
    let client = pool.get().await.expect("get isolated fixture client");
    let snapshot = json!({"steps": steps});
    client
        .execute(
            "UPDATE agent_step_instances
             SET current_step = 'collecting', snapshot_json = $2, variables = $3, step_action_count = 3
             WHERE session_id = $1",
            &[&SESSION, &snapshot, &local],
        )
        .await
        .expect("write isolated step policy");
    client
        .execute(
            "INSERT INTO session_variables (session_id, variables, updated_at)
             VALUES ($1, $2, CURRENT_TIMESTAMP)",
            &[&SESSION, &session],
        )
        .await
        .expect("write isolated session variables");
}

async fn step(pool: &Pool) -> (String, i32, Value) {
    let client = pool.get().await.expect("get isolated fixture client");
    let row = client
        .query_one(
            "SELECT current_step, step_action_count, variables FROM agent_step_instances
             WHERE session_id = $1",
            &[&SESSION],
        )
        .await
        .expect("read stored step");
    (row.get(0), row.get(1), row.get(2))
}

async fn session_variables(pool: &Pool) -> Value {
    pool.get()
        .await
        .expect("get isolated fixture client")
        .query_one(
            "SELECT variables FROM session_variables WHERE session_id = $1",
            &[&SESSION],
        )
        .await
        .expect("read stored session variables")
        .get(0)
}

#[test]
fn dropped_response_keeps_step_notice_for_retry() {
    let Some(db) = migrated_database() else {
        return;
    };
    seed_step_fixture(db.url(), SESSION);
    let pool = Arc::new(fixture_pool(db.url()));
    let id = Uuid::from_u128(624);
    let queue = json!([{"id": id, "text": NOTICE}]);
    let (first, retry, stored) = fixture_runtime().block_on(async {
        seed_policy(
            &pool,
            json!([{"name": "collecting"}]),
            json!({}),
            json!({"is_spawned_agent": true, (PENDING): queue}),
        )
        .await;
        let reject_merge = AtomicBool::new(false);
        let driver = driver(&pool, &reject_merge);
        let first = deliver(&driver, HookEventType::BeforeAgent).await;
        let retry = deliver(&driver, HookEventType::BeforeAgent).await;
        (first, retry, session_variables(&pool).await)
    });
    drop(pool);
    db.teardown().expect("remove isolated receipt fixture");

    for outcome in [first, retry] {
        let outcome = outcome.expect("evaluate a model-context hook");
        assert_eq!(outcome.response.context.as_deref(), Some(NOTICE));
        let staged = serde_json::to_value(outcome.staged_effects).expect("encode staged receipt");
        assert_eq!(staged["session_id"], json!(SESSION));
        assert_eq!(staged["step_transition_notice_ids"], json!([id]));
    }
    assert_eq!(stored[PENDING], queue);
}

#[test]
fn committed_notice_survives_eager_merge_failures_until_receipt() {
    let Some(db) = migrated_database() else {
        return;
    };
    seed_step_fixture(db.url(), SESSION);
    let pool = Arc::new(fixture_pool(db.url()));
    let (direct, committed, queued, failed_prompt, after_failure, prompt, repeat) =
        fixture_runtime().block_on(async {
            seed_policy(
                &pool,
                json!([
                    {"name": "collecting", "transitions": [{"to": "ready", "when": "True"}]},
                    {"name": "ready", "status_message": "Ready to proceed"},
                ]),
                json!({}),
                json!({"is_spawned_agent": true}),
            )
            .await;
            let reject_merge = AtomicBool::new(true);
            let driver = driver(&pool, &reject_merge);
            let direct = deliver(&driver, HookEventType::AfterTool).await;
            let committed = step(&pool).await;
            let queued = session_variables(&pool).await;
            let failed_prompt = deliver(&driver, HookEventType::BeforeAgent).await;
            let after_failure = session_variables(&pool).await;
            reject_merge.store(false, Ordering::Relaxed);
            let prompt = deliver(&driver, HookEventType::BeforeAgent).await;
            let repeat = deliver(&driver, HookEventType::BeforeAgent).await;
            (
                direct,
                committed,
                queued,
                failed_prompt,
                after_failure,
                prompt,
                repeat,
            )
        });
    drop(pool);
    db.teardown().expect("remove isolated completion fixture");

    assert_eq!(direct.err(), Some(DriverError::InputUnavailable));
    assert_eq!(committed.0, "ready");
    assert_eq!(committed.1, 0);
    let id = queued[PENDING][0]["id"]
        .as_str()
        .and_then(|id| Uuid::parse_str(id).ok())
        .expect("the transition allocated a notice ID");
    assert_eq!(queued[PENDING], json!([{"id": id, "text": NOTICE}]));
    assert_eq!(failed_prompt.err(), Some(DriverError::InputUnavailable));
    assert_eq!(after_failure[PENDING], queued[PENDING]);
    for outcome in [prompt, repeat] {
        let outcome = outcome.expect("model prompt without receipt acknowledgement");
        assert_eq!(outcome.response.context.as_deref(), Some(NOTICE));
        assert_eq!(outcome.staged_effects.step_transition_notice_ids, [id]);
    }
}

struct ChainResult {
    name: String,
    action_count: i32,
    local: Value,
    session: Value,
}

fn run_chain(second_condition: &str) -> Option<ChainResult> {
    let db = migrated_database()?;
    seed_step_fixture(db.url(), SESSION);
    let pool = Arc::new(fixture_pool(db.url()));
    let result = fixture_runtime().block_on(async {
        seed_policy(
            &pool,
            json!([
                {"name": "collecting", "transitions": [{"to": "checking", "when": "True"}]},
                {"name": "checking", "transitions": [
                    {"to": "ready", "when": second_condition}
                ]},
                {"name": "ready"},
            ]),
            json!({"consecutive_tool_blocks": 7}),
            json!({"is_spawned_agent": true, "consecutive_tool_blocks": 3}),
        )
        .await;
        let reject_merge = AtomicBool::new(false);
        let driver = driver(&pool, &reject_merge);
        deliver(&driver, HookEventType::AfterTool)
            .await
            .expect("evaluate direct completion");
        let (name, action_count, local) = step(&pool).await;
        ChainResult {
            name,
            action_count,
            local,
            session: session_variables(&pool).await,
        }
    });
    drop(pool);
    db.teardown().expect("remove isolated completion fixture");
    Some(result)
}

#[test]
fn transition_chain_preserves_workflow_local_block_count_while_resetting_session_count() {
    let Some(result) = run_chain("vars.consecutive_tool_blocks == 7") else {
        return;
    };
    assert_eq!(result.name, "ready");
    assert_eq!(result.action_count, 0);
    assert_eq!(result.local["consecutive_tool_blocks"], 7);
    assert_eq!(result.session["consecutive_tool_blocks"], 0);
}

#[test]
fn transition_chain_commits_first_hop_when_second_condition_is_false() {
    let Some(result) = run_chain("vars.consecutive_tool_blocks == 99") else {
        return;
    };
    assert_eq!(result.name, "checking");
    assert_eq!(result.action_count, 0);
    assert_eq!(result.local["consecutive_tool_blocks"], 7);
    assert_eq!(result.session["consecutive_tool_blocks"], 0);
}
