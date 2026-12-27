use std::sync::Arc;

use gobby_workflows::engine::driver::{DriverInput, DriverOutcome, RuleDriver};
use gobby_workflows::engine::lifecycle::HubActiveStepRead;
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::event::{HookEventType, SessionSource};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::driver_cases::{Admission, Probe, event, input, subject};
use crate::lifecycle_rewrite::{Seams, object};
use crate::step_state_fixtures::seed_step_fixture;
use crate::support::{fixture_pool, fixture_runtime, migrated_database};

const SESSION: Uuid = Uuid::from_u128(622);
const NOTICE: &str = "Step transition: collecting -> ready\nReady to proceed";
const PENDING: &str = "enforce_pending_step_transition_notice";
/// The edit-attribution ledgers that only the runtime's own recorder writes.
const EDIT_LEDGERS: [&str; 8] = [
    "task_edited_checkout_hashes",
    "task_edited_checkout_times",
    "task_live_edit_starts",
    "task_edited_file_times",
    "task_edited_file_checkouts_history",
    "task_edited_file_checkouts_history_started_at",
    "session_edited_files",
    "task_edited_files",
];

async fn deliver(
    driver: &impl RuleDriver,
    kind: HookEventType,
    native_hook: &str,
    tool: Value,
    metadata: Value,
    supports_model_context: bool,
) -> DriverOutcome {
    let mut hook = event(SessionSource::Codex);
    hook.event_type = kind;
    hook.metadata = object(metadata);
    hook.metadata
        .insert("_native_hook_type".into(), json!(native_hook));
    if kind == HookEventType::AfterTool {
        hook.data = object(tool);
    }
    driver
        .evaluate(DriverInput {
            supports_model_context,
            ..input(
                &mut hook,
                Some(SESSION),
                &ToolClassPolicy::default(),
                &mut Admission(0),
            )
        })
        .await
        .expect("evaluate the fixture hook")
}

struct Completion {
    step: String,
    count: i32,
    step_variables: Value,
    response: DriverOutcome,
    after_completion: Map<String, Value>,
    prompt: DriverOutcome,
    after_prompt: Map<String, Value>,
    repeat_prompt: DriverOutcome,
}

/// The proxied call that the collecting step's handlers answer.
fn signal() -> Value {
    json!({
        "tool_name": "mcp__gobby__call_tool",
        "tool_input": {
            "server_name": "fixture-server",
            "tool_name": "signal",
            "arguments": {},
        },
        "tool_output": {"success": true},
    })
}

fn success_handler(variable: &str, value: Value) -> Value {
    json!({"server": "fixture-server", "tool": "signal", "action": "set_variable",
           "variable": variable, "value": value})
}

fn run_completion(metadata: Value, supports_model_context: bool) -> Option<Completion> {
    run_calls(
        vec![success_handler("fixture_ready", json!(true))],
        vec![signal()],
        metadata,
        supports_model_context,
    )
}

/// Delivers `calls` in turn to one step with `handlers`; the response is the last call's.
fn run_calls(
    handlers: Vec<Value>,
    calls: Vec<Value>,
    metadata: Value,
    supports_model_context: bool,
) -> Option<Completion> {
    let db = migrated_database()?;
    seed_step_fixture(db.url(), SESSION);
    let pool = Arc::new(fixture_pool(db.url()));
    let report = fixture_runtime().block_on(async {
        let snapshot = json!({"steps": [
            {"name": "collecting", "on_mcp_success": handlers, "transitions": [{"to": "ready", "when": "vars.fixture_ready == True"}]},
            {"name": "ready", "status_message": "Ready to proceed"},
        ]});
        let client = pool.get().await.expect("fixture client");
        client
            .execute(
                "UPDATE agent_step_instances
                 SET current_step = 'collecting', snapshot_json = $2, step_action_count = 3
                 WHERE session_id = $1",
                &[&SESSION, &snapshot],
            )
            .await
            .expect("seed an active step with a success handler and transition");
        drop(client);

        let probe = Arc::new(Probe::default());
        *probe.persisted.lock().unwrap() = object(json!({
            "is_spawned_agent": true,
            "fixture_ready": false,
        }));
        let lifecycle = crate::lifecycle_rewrite::subject(Seams::default())
            .with_active_step_read(Arc::new(HubActiveStepRead::new(pool.clone())));
        let driver = subject(Vec::new(), probe.clone(), Arc::new(lifecycle));
        let mut response = None;
        for tool in calls {
            response = Some(
                deliver(
                    &driver,
                    HookEventType::AfterTool,
                    "PostToolUse",
                    tool,
                    metadata.clone(),
                    supports_model_context,
                )
                .await,
            );
        }
        let response = response.expect("at least one fixture call");
        let after_completion = probe.variables();
        let client = pool.get().await.expect("fixture client");
        let row = client
            .query_one(
                "SELECT current_step, step_action_count, variables
                 FROM agent_step_instances WHERE session_id = $1",
                &[&SESSION],
            )
            .await
            .expect("read the completed fixture step");
        drop(client);
        let prompt = deliver(
            &driver,
            HookEventType::BeforeAgent,
            "UserPromptSubmit",
            Value::Null,
            json!({}),
            true,
        )
        .await;
        let after_prompt = probe.variables();
        let repeat_prompt = deliver(
            &driver,
            HookEventType::BeforeAgent,
            "UserPromptSubmit",
            Value::Null,
            json!({}),
            true,
        )
        .await;
        Completion {
            step: row.get(0),
            count: row.get(1),
            step_variables: row.get(2),
            response,
            after_completion,
            prompt,
            after_prompt,
            repeat_prompt,
        }
    });
    drop(pool);
    db.teardown()
        .expect("remove the isolated completion fixture");
    Some(report)
}

#[test]
fn successful_after_tool_persists_the_transition_and_returns_its_notice() {
    let Some(report) = run_completion(json!({}), true) else {
        return;
    };
    assert_eq!(
        report.step, "ready",
        "successful completion advances the stored step"
    );
    assert_eq!(report.count, 0);
    assert_eq!(report.step_variables["fixture_ready"], true);
    assert_eq!(report.after_completion["fixture_ready"], true);
    assert_eq!(
        report.response.response.context_contributors(),
        [("step_transition".into(), NOTICE.into())]
    );
    assert!(!report.after_completion.contains_key(PENDING));
}

#[test]
fn direct_after_tool_keeps_the_transition_notice_until_a_model_hook() {
    let Some(report) = run_completion(json!({"_mcp_proxy_direct_after_tool": true}), false) else {
        return;
    };
    assert_eq!(
        report.step, "ready",
        "direct completion advances the stored step"
    );
    assert_eq!(report.response.response.context, None);
    assert!(!report.after_completion.contains_key(PENDING));
    assert_eq!(report.prompt.response.context.as_deref(), Some(NOTICE));
    assert!(!report.after_prompt.contains_key(PENDING));
    assert_eq!(
        report.repeat_prompt.response.context.as_deref(),
        Some(NOTICE)
    );
    assert_eq!(
        report
            .repeat_prompt
            .staged_effects
            .step_transition_notice_ids,
        report.prompt.staged_effects.step_transition_notice_ids,
    );
}

#[test]
fn failed_or_duplicate_after_tool_leaves_the_step_and_notice_unchanged() {
    for metadata in [
        json!({"is_failure": true}),
        json!({"_mcp_proxy_duplicate_after_tool": true}),
    ] {
        let Some(report) = run_completion(metadata, true) else {
            return;
        };
        assert_eq!(report.step, "collecting");
        assert_eq!(report.count, 3);
        assert_eq!(report.after_completion["fixture_ready"], false);
        assert!(
            !report
                .step_variables
                .as_object()
                .unwrap()
                .contains_key("fixture_ready")
        );
        assert!(!report.after_completion.contains_key(PENDING));
        assert_eq!(report.response.response.context, None);
    }
}

/// Neither a step's success handler nor a finished native set_variable writes an edit ledger;
/// both still write another variable.
#[test]
fn step_completion_cannot_write_the_edit_ledgers() {
    let mut handlers: Vec<_> = EDIT_LEDGERS
        .iter()
        .map(|name| success_handler(name, json!({})))
        .collect();
    handlers.push(success_handler("fixture_ready", json!(true)));
    let Some(handled) = run_calls(handlers, vec![signal()], json!({}), true) else {
        return;
    };
    assert_eq!(handled.step, "ready");
    assert_eq!(handled.after_completion["fixture_ready"], true);

    let native = |name: &str| {
        json!({
            "tool_name": "mcp__gobby__set_variable",
            "tool_input": {"name": name, "value": {}},
            "tool_output": {"success": true, "value": {}},
        })
    };
    let mut calls: Vec<_> = EDIT_LEDGERS.iter().map(|name| native(name)).collect();
    calls.push(native("fixture_native"));
    let Some(written) = run_calls(Vec::new(), calls, json!({}), true) else {
        return;
    };
    assert_eq!(written.after_completion["fixture_native"], json!({}));

    let mut leaked = Vec::new();
    for name in EDIT_LEDGERS {
        if handled.after_completion.contains_key(name) || handled.step_variables.get(name).is_some()
        {
            leaked.push(format!("handler wrote {name}"));
        }
        if written.after_completion.contains_key(name) || written.step_variables.get(name).is_some()
        {
            leaked.push(format!("native set_variable wrote {name}"));
        }
    }
    assert!(leaked.is_empty(), "{}", leaked.join("\n"));
}
