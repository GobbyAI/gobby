//! A handler's own staged effects (`_gobby_staged_effects` in its response metadata) ship with
//! the delivery's, the handler winning (_agent.py:373-377), only on an allowed handler answer
//! for the bound session; Grok's pending owner keeps its own key.

use super::*;

/// The response metadata key a native handler stages its effects under.
const HANDLER_STAGED: &str = "_gobby_staged_effects";

/// The bound session every scripted pass resolves.
const BOUND: &str = "2851582c-2f9f-463c-852d-7f8bacb39aea";

/// A BeforeAgent with no activation, through the handler and the response steps.
fn handled_calls() -> Vec<Action> {
    use Action::*;
    vec![
        Health,
        ProjectCached,
        ProjectActive,
        ProjectRecover,
        ProjectLocal,
        Prepare,
        DeferredCheck,
        PostActivation,
        HandlerExists,
        Briefing,
        Reconcile,
        ToolClasses,
        Rule,
        BlockingWebhook,
        Handle,
        Enrich,
        Process,
        Broadcast,
        Webhook,
    ]
}

/// A handler answer of `decision` that stages `effects`.
fn staging_handler(decision: HookDecision, effects: Value) -> HookResponse {
    let mut response = HookResponse {
        decision,
        ..Default::default()
    };
    response.metadata.insert(HANDLER_STAGED.into(), effects);
    response
}

fn rule_staging(variables: Value) -> StagedEffects {
    StagedEffects {
        session_variables: Some(variables),
        ..Default::default()
    }
}

/// (a) An allowed handler's effects reach the delivery's receipt, and the key never ships in
/// the response.
#[test]
fn an_allowed_handlers_staged_effects_reach_the_receipt() {
    let mut script = Script::new(handled_calls());
    script.handler_response = Ok(staging_handler(
        HookDecision::Allow,
        json!({"session_id": BOUND, "session_variables": {"handler_marker": true}}),
    ));
    let mut delivery = event(HookEventType::BeforeAgent);
    let (result, staged) = startup_delivery(&script, &mut delivery, true);
    let response = result.unwrap();
    script.finished();
    let staged = staged.expect("the delivery's receipt was prepared");
    assert_eq!(staged.session_id, Some(json!(BOUND)));
    assert_eq!(
        staged.session_variables,
        Some(json!({"handler_marker": true}))
    );
    assert!(
        !response.metadata.contains_key(HANDLER_STAGED),
        "{response:?}"
    );
}

/// (b) The rule pass's effects merge first and the handler's win on a shared key.
#[test]
fn a_handlers_staged_effects_win_over_the_rule_pass() {
    let mut script = Script::new(handled_calls());
    script.rule_staged = rule_staging(json!({"shared": "rule", "rule_only": 1}));
    script.handler_response = Ok(staging_handler(
        HookDecision::Allow,
        json!({"session_variables": {"shared": "handler"}}),
    ));
    let mut delivery = event(HookEventType::BeforeAgent);
    let (result, staged) = startup_delivery(&script, &mut delivery, true);
    result.unwrap();
    script.finished();
    let staged = staged.expect("the delivery's receipt was prepared");
    assert_eq!(
        staged.session_variables,
        Some(json!({"shared": "handler", "rule_only": 1}))
    );
}

/// (c) A handler that does not allow ships none of its effects, and the key is still removed.
#[test]
fn a_blocking_handlers_staged_effects_are_dropped() {
    let mut script = Script::new(handled_calls());
    script.rule_staged = rule_staging(json!({"rule_only": 1}));
    let mut blocked = staging_handler(
        HookDecision::Block,
        json!({"session_variables": {"handler_marker": true}}),
    );
    blocked.reason = Some("handler block".into());
    script.handler_response = Ok(blocked);
    let mut delivery = event(HookEventType::BeforeAgent);
    let (result, staged) = startup_delivery(&script, &mut delivery, true);
    let response = result.unwrap();
    script.finished();
    assert_eq!(response.decision, HookDecision::Block);
    assert!(
        !response.metadata.contains_key(HANDLER_STAGED),
        "{response:?}"
    );
    let staged = staged.expect("the delivery's receipt was prepared");
    assert_eq!(staged.session_variables, Some(json!({"rule_only": 1})));
}

/// (d) A caller that prepares the receipt itself gets the handler's effects handed out, after
/// the rule pass's.
#[test]
fn a_carried_delivery_hands_out_the_handlers_staged_effects() {
    let mut script = Script::new(handled_calls());
    script.rule_staged = rule_staging(json!({"shared": "rule"}));
    script.handler_response = Ok(staging_handler(
        HookDecision::Allow,
        json!({"session_variables": {"shared": "handler", "handler_marker": true}}),
    ));
    let mut delivery = event(HookEventType::BeforeAgent);
    let (result, carried, prepared) = carried_delivery(&script, &mut delivery);
    let response = result.unwrap();
    script.finished();
    assert_eq!(
        carried.session_variables,
        Some(json!({"shared": "handler", "handler_marker": true}))
    );
    assert!(prepared.is_none(), "no receipt is prepared here");
    assert!(
        !response.metadata.contains_key(HANDLER_STAGED),
        "{response:?}"
    );
}

/// (e) A Grok delivery leaves the key for its pending owner, which stashes it with the queued
/// context; the receipt carries only the rule pass's effects.
#[test]
fn a_grok_delivery_keeps_the_handler_key_for_its_pending_owner() {
    let mut script = Script::new(handled_calls());
    script.rule_staged = rule_staging(json!({"rule_only": 1}));
    let effects = json!({"session_variables": {"handler_marker": true}});
    script.handler_response = Ok(staging_handler(HookDecision::Allow, effects.clone()));
    let mut delivery = event(HookEventType::BeforeAgent);
    delivery.source = SessionSource::Grok;
    let (result, staged) = startup_delivery(&script, &mut delivery, true);
    let response = result.unwrap();
    script.finished();
    assert_eq!(response.metadata.get(HANDLER_STAGED), Some(&effects));
    let staged = staged.expect("the delivery's receipt was prepared");
    assert_eq!(staged.session_variables, Some(json!({"rule_only": 1})));
}

/// (f) Handler effects that name another session refuse the delivery instead of re-owning its
/// set; both owner fields and a nested startup context's owner are checked.
#[test]
fn handler_effects_for_another_session_refuse_the_delivery() {
    let foreign = "11111111-1111-4111-8111-111111111111";
    for effects in [
        json!({"session_id": foreign, "session_variables": {"handler_marker": true}}),
        json!({"pending_message_ids": ["m-1"], "pending_message_session_id": foreign}),
        json!({"startup_context": {"session_id": foreign, "context": "foreign start"}}),
    ] {
        let mut calls = handled_calls();
        calls.truncate(calls.len() - 4);
        let mut script = Script::new(calls);
        script.handler_response = Ok(staging_handler(HookDecision::Allow, effects));
        let mut delivery = event(HookEventType::BeforeAgent);
        let (result, staged) = startup_delivery(&script, &mut delivery, true);
        assert!(
            matches!(
                result,
                Err(DispatchError::Rule(DriverError::InputUnavailable))
            ),
            "{result:?}"
        );
        assert!(staged.is_none(), "no receipt is prepared");
        script.finished();
    }
}

/// (g) A start whose handler refuses, or that settles no session, completes early: its handler's
/// key reaches neither the observers, the export nor a receipt.
#[test]
fn a_refused_or_unbound_starts_handler_key_never_ships() {
    use Action::*;
    for (decision, bound) in [(HookDecision::Block, true), (HookDecision::Allow, false)] {
        let mut script = Script::new([
            Health,
            Prepare,
            ProjectCached,
            ProjectActive,
            ProjectRecover,
            ProjectLocal,
            PostActivation,
            HandlerExists,
            Briefing,
            Handle,
            Enrich,
            Process,
            Broadcast,
        ]);
        script.bind_session = bound;
        script.handler_response = Ok(staging_handler(
            decision,
            json!({"session_id": BOUND, "session_variables": {"handler_marker": true}}),
        ));
        let mut start = event(HookEventType::SessionStart);
        let (result, staged) = startup_delivery(&script, &mut start, true);
        let response = result.unwrap();
        script.finished();
        assert_eq!(response.decision, decision);
        assert!(
            !response.metadata.contains_key(HANDLER_STAGED),
            "{response:?}"
        );
        let observed = script.observer.lock().unwrap().clone().expect("observed");
        assert!(
            !observed.metadata.contains_key(HANDLER_STAGED),
            "{observed:?}"
        );
        let exported = script.exported.lock().unwrap();
        assert!(!exported.is_empty());
        assert!(
            exported
                .iter()
                .all(|export| !export.metadata.contains_key(HANDLER_STAGED)),
            "{exported:?}"
        );
        assert!(staged.is_none(), "no receipt is prepared");
    }
}

/// (h) A pass the rule driver ran for no session owns no handler effects: they are dropped,
/// not merged under the delivery's pre-pass session, and the key never ships.
#[test]
fn handler_effects_of_a_pass_run_for_no_session_are_dropped() {
    let mut script = Script::new(handled_calls());
    script.rule_unbinds = true;
    script.handler_response = Ok(staging_handler(
        HookDecision::Allow,
        json!({"session_id": BOUND, "session_variables": {"handler_marker": true}}),
    ));
    let mut delivery = event(HookEventType::BeforeAgent);
    let (result, staged) = startup_delivery(&script, &mut delivery, true);
    let response = result.unwrap();
    script.finished();
    assert!(
        !response.metadata.contains_key(HANDLER_STAGED),
        "{response:?}"
    );
    assert!(
        script
            .exported
            .lock()
            .unwrap()
            .iter()
            .all(|export| !export.metadata.contains_key(HANDLER_STAGED))
    );
    assert!(
        staged == Some(StagedEffects::default()),
        "the receipt carries nothing staged"
    );
}
