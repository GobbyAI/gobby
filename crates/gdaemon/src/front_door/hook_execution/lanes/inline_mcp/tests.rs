//! Which deliveries may call as their session, and what the hook fills into a call.

use gobby_workflows::definitions::Delivery;
use serde_json::json;
use uuid::Uuid;

use super::super::preparation::tests::unconnected_pool;
use super::*;

/// An installed-scope evaluator these rows never reach: none makes a memory write.
fn no_scope() -> Arc<InstalledScope> {
    Arc::new(InstalledScope::fixture(unconnected_pool()))
}

const SESSION: Uuid = Uuid::from_u128(0xa1);
const PROJECT: Uuid = Uuid::from_u128(0xb1);
const MACHINE: Uuid = Uuid::from_u128(0xd1);

/// A hook of this machine, bound to a row of its own project whose agent matches.
fn delivery() -> InlineMcpDelivery {
    InlineMcpDelivery {
        session_id: Some(SESSION),
        binding: Some(SessionBinding {
            session_id: SESSION,
            machine_id: MACHINE,
            project_id: PROJECT,
            source: "codex".to_owned(),
            external_id: "synthetic-conversation".to_owned(),
            agent_matches: true,
        }),
        project: PassProject::Project(PROJECT),
        checkout_origin: EpochScope::Local,
        deadline: Instant::now() + Duration::from_secs(30),
        prompt: Some("the prompt".to_owned()),
        project_path: Some("/synthetic/project".to_owned()),
    }
}

fn unmatched() -> InlineMcpDelivery {
    let mut delivery = delivery();
    if let Some(bound) = delivery.binding.as_mut() {
        bound.agent_matches = false;
    }
    delivery
}

/// Why a call of `delivery` fails over a table that was never filled: a delivery that may call
/// gets as far as the table.
async fn refused(delivery: &InlineMcpDelivery) -> &'static str {
    let calls = BoundCalls::new(
        unconnected_pool(),
        NativeToolsSlot::default(),
        no_scope(),
        delivery,
    );
    match calls.call("synthetic", "tool", &Map::new(), None).await {
        Err(BoundCallError::NoResult(reason)) => reason,
        Err(BoundCallError::Reported(_)) | Ok(_) => panic!("an empty table answered a call"),
    }
}

#[tokio::test]
async fn only_a_hook_of_this_machine_calls_as_its_own_session() {
    assert_eq!(
        refused(&delivery()).await,
        "the tool is not available to this hook",
        "control: this hook may call"
    );
    let cases = [
        (
            "a node's hook",
            InlineMcpDelivery {
                checkout_origin: EpochScope::Remote(MACHINE),
                ..delivery()
            },
        ),
        ("an agent that is not the row's", unmatched()),
        (
            "a row of another project",
            InlineMcpDelivery {
                project: PassProject::Project(Uuid::from_u128(0xb2)),
                ..delivery()
            },
        ),
        (
            "a hook with no project",
            InlineMcpDelivery {
                project: PassProject::GlobalOnly,
                ..delivery()
            },
        ),
        (
            "a pass for another session",
            InlineMcpDelivery {
                session_id: Some(Uuid::from_u128(0xa2)),
                ..delivery()
            },
        ),
        (
            "a hook with no row",
            InlineMcpDelivery {
                binding: None,
                ..delivery()
            },
        ),
    ];
    for (case, delivery) in cases {
        assert_eq!(refused(&delivery).await, NO_CALLER, "{case}");
    }
}

#[tokio::test]
async fn a_call_with_no_time_left_is_not_started() {
    let calls = BoundCalls::new(
        unconnected_pool(),
        NativeToolsSlot::default(),
        no_scope(),
        &delivery(),
    );
    let answer = calls
        .call("synthetic", "tool", &Map::new(), Some(Duration::ZERO))
        .await;
    assert!(matches!(
        answer,
        Err(BoundCallError::NoResult("the call ran out of time"))
    ));
}

#[tokio::test]
async fn the_hook_fills_only_what_the_rule_left_out() {
    let delivery = delivery();
    let calls = BoundCalls::new(
        unconnected_pool(),
        NativeToolsSlot::default(),
        no_scope(),
        &delivery,
    );
    let session = delivery.binding.as_ref().expect("the hook has a row");
    let filled = |arguments: Value| {
        let Value::Object(arguments) = arguments else {
            unreachable!("the arguments are an object")
        };
        Value::Object(calls.filled(session, &arguments))
    };
    let own = SESSION.to_string();

    assert_eq!(
        filled(json!({"project_path": "", "prompt_text": null})),
        json!({
            "session_id": own,
            "prompt_text": "the prompt",
            "project_path": "/synthetic/project",
            "query": "the prompt",
        })
    );
    let given = json!({
        "session_id": "the rule's session",
        "prompt_text": "the rule's prompt",
        "project_path": "/the/rule/path",
        "query": "the rule's query",
    });
    assert_eq!(filled(given.clone()), given);
    assert_eq!(
        filled(json!({"prompt_text": ""})),
        json!({
            "session_id": own,
            "prompt_text": "",
            "project_path": "/synthetic/project",
        }),
        "a blank prompt makes no query"
    );
}

#[tokio::test]
async fn only_a_hook_that_may_call_is_given_late_results() {
    let results = Arc::new(InlineResults::default());
    let call = InlineMcpCall {
        rule_id: Uuid::from_u128(0xc1),
        rule_name: "synthetic-rule".to_owned(),
        server: "synthetic-server".to_owned(),
        tool: "synthetic-tool".to_owned(),
        arguments: Map::new(),
        background: false,
        block_on_failure: false,
        block_on_success: false,
        timeout_seconds: None,
        success_variable: None,
        delivery: Delivery::Eager,
    };
    let key = CallKey::new(SESSION, &call);
    let Lookup::Started(run, _running) = results.lookup(&key, Instant::now()) else {
        panic!("nothing is held yet")
    };
    assert_eq!(results.settle(&key, &call), InlineMcpOutcome::Pending);
    run.fill(json!("answer"));

    let port = |delivery: &InlineMcpDelivery| {
        InlineMcpPort::new(
            unconnected_pool(),
            NativeToolsSlot::default(),
            no_scope(),
            Arc::clone(&results),
            delivery,
        )
    };
    assert_eq!(port(&unmatched()).take_late().await, []);
    assert_eq!(port(&delivery()).take_late().await.len(), 1);
}

/// 10e: a memory write's scope evaluation is bounded by the policy limit, and a shorter call
/// limit caps it.
#[test]
fn a_short_call_limit_caps_the_scope_evaluation() {
    let short = Duration::from_millis(250);
    assert_eq!(scope_budget(Some(short)), short, "the call's shorter limit");
    assert_eq!(
        scope_budget(None),
        PREFLIGHT_TIMEOUT,
        "no limit: the policy's"
    );
    assert_eq!(
        scope_budget(Some(PREFLIGHT_TIMEOUT * 2)),
        PREFLIGHT_TIMEOUT,
        "a longer limit never extends the policy's"
    );
}
