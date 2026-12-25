use super::*;

#[test]
fn compaction_dispatch_checks_each_replay_skips_failed_and_prepends_start_context() {
    use Action::*;
    use HookEventType::*;
    let mut script = Script::new([
        ScanNewest,
        ScanAfter,
        // Failed held PreCompact: the same routed health/manager phases, no observers.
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
        ToolClasses,
        Rule,
        BlockingWebhook,
        Handle,
        // Held SessionStart: handler first and only its context contributes.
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
        Reconcile,
        ToolClasses,
        Rule,
        BlockingWebhook,
        Enrich,
        Process,
        Broadcast,
        Webhook,
        // Held Claude PostCompact: rule first.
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
        ToolClasses,
        Rule,
        BlockingWebhook,
        Handle,
        Enrich,
        Process,
        Broadcast,
        Webhook,
        // Settling event after all replays.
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
    ]);
    script.replay_fixture = true;
    let manager = HookManager::default();
    let ports = script.ports();
    let mut release = Release;
    let mut dispatch_one = |kind| {
        let mut delivery = event(kind);
        delivery.data = json!({"source":"compact", "trigger":"auto", "transcript_path":"/synthetic/main.jsonl"}).as_object().unwrap().clone();
        ready(manager.dispatch(
            &ports,
            AdmittedDelivery {
                event: &mut delivery,
                receipt_delivery_id: None,
                scope: EpochScope::Local,
                caller: Some(HookCallerScope::Operator),
                received_at: OffsetDateTime::UNIX_EPOCH,
                deadline: script.deadline,
                admission: &mut release,
            },
        ))
    };
    for kind in [PreCompact, SessionStart, PostCompact] {
        assert_eq!(dispatch_one(kind), Ok(HookResponse::default()));
        assert!(script.routed.lock().unwrap().is_empty());
    }
    let result = dispatch_one(BeforeAgent).unwrap();
    assert_eq!(result.context.as_deref(), Some("start replay\n\nsettling"));
    assert_eq!(
        *script.routed.lock().unwrap(),
        vec![PreCompact, SessionStart, PostCompact, BeforeAgent]
    );
    script.finished();
}

/// The held Claude PostCompact's replay, then the settling delivery up to its rule pass, each
/// through a deferred activation that answers nothing.
fn held_replay_through_rule() -> Vec<Action> {
    use Action::*;
    let routed = [
        Health,
        ProjectCached,
        ProjectActive,
        ProjectRecover,
        ProjectLocal,
        Prepare,
        DeferredCheck,
        Activate,
        PostActivation,
        HandlerExists,
        Briefing,
    ];
    let mut calls = vec![ScanNewest, ScanAfter];
    calls.extend(routed);
    calls.extend([
        ToolClasses,
        Rule,
        BlockingWebhook,
        Handle,
        Enrich,
        Process,
        Broadcast,
        Webhook,
    ]);
    calls.extend(routed);
    calls.extend([Reconcile, ToolClasses, Rule]);
    calls
}

/// A script whose held replay's activation stages `replay_marker`.
fn held_replay_script(calls: Vec<Action>) -> Script {
    let mut script = Script::new(calls);
    script.replay_fixture = true;
    script.activate_deferred = true;
    script.held_startup_staged = Some(json!({
        "session_variables": {"replay_marker": 1},
        "pending_message_ids": ["held-message"],
    }));
    script
}

/// Hold the PostCompact, then settle a BeforeAgent through `manager`, by `dispatch_carrying`
/// into `carried` when given and by `dispatch` otherwise, under `receipt_delivery_id`.
fn settle_held(
    manager: &HookManager,
    script: &Script,
    carried: Option<&mut StagedEffects>,
    receipt_delivery_id: Option<&str>,
) -> (
    Result<HookResponse, DispatchError>,
    Result<HookResponse, DispatchError>,
) {
    let ports = script.ports();
    let mut release = Release;
    let mut held = event(HookEventType::PostCompact);
    held.data =
        json!({"source": "compact", "trigger": "auto", "transcript_path": "/synthetic/main.jsonl"})
            .as_object()
            .unwrap()
            .clone();
    let first = ready(manager.dispatch(
        &ports,
        AdmittedDelivery {
            event: &mut held,
            receipt_delivery_id: None,
            scope: EpochScope::Local,
            caller: Some(HookCallerScope::Operator),
            received_at: OffsetDateTime::UNIX_EPOCH,
            deadline: script.deadline,
            admission: &mut release,
        },
    ));
    let mut settling = event(HookEventType::BeforeAgent);
    settling.data = held.data.clone();
    let delivery = AdmittedDelivery {
        event: &mut settling,
        receipt_delivery_id,
        scope: EpochScope::Local,
        caller: Some(HookCallerScope::Operator),
        received_at: OffsetDateTime::UNIX_EPOCH,
        deadline: script.deadline,
        admission: &mut release,
    };
    let second = match carried {
        Some(carried) => ready(manager.dispatch_carrying(&ports, delivery, carried)),
        None => ready(manager.dispatch(&ports, delivery)),
    };
    (first, second)
}

/// A held replay has no receipt of its own and hands its startup effects on to the delivery.
/// Only the delivery's own `dispatch_carrying` call hands them out, once. The replay prepares
/// no receipt, `dispatch` still refuses the same input, and with a receipt route the delivery
/// settles under its receipt and hands nothing out.
#[test]
fn a_held_replays_startup_effects_reach_the_deliverys_receipt_once() {
    use Action::*;
    let mut tail = vec![BlockingWebhook, Handle, Enrich, Process, Broadcast, Webhook];

    // Carried, no receipt route.
    let mut calls = held_replay_through_rule();
    calls.extend(tail.clone());
    let script = held_replay_script(calls);
    let receipt = Arc::new(InventoryReceipt::default());
    let manager = HookManager::default().with_receipt_preparation(receipt.clone());
    let mut carried = StagedEffects::default();
    let (held, settled) = settle_held(&manager, &script, Some(&mut carried), None);
    assert_eq!(
        carried.session_variables,
        Some(json!({"replay_marker": 1})),
        "the replay's effects are handed out by the delivery: {settled:?}"
    );
    assert_eq!(
        carried.pending_message_ids,
        Some(json!(["held-message"])),
        "handed out exactly once"
    );
    assert!(
        receipt.0.lock().unwrap().is_none(),
        "neither the replay nor the delivery prepared a receipt"
    );
    assert_eq!(held, Ok(HookResponse::default()));
    assert!(settled.is_ok(), "{settled:?}");
    script.finished();

    // `dispatch` still refuses the same input after the rule pass.
    let script = held_replay_script(held_replay_through_rule());
    let manager =
        HookManager::default().with_receipt_preparation(Arc::new(InventoryReceipt::default()));
    let (_, refused) = settle_held(&manager, &script, None, None);
    assert!(
        matches!(
            refused,
            Err(DispatchError::Rule(DriverError::SeamUnavailable))
        ),
        "{refused:?}"
    );
    script.finished();

    // Carried with a receipt route: the delivery settles under its receipt, hands out nothing.
    let mut calls = held_replay_through_rule();
    calls.append(&mut tail);
    let script = held_replay_script(calls);
    let receipt = Arc::new(InventoryReceipt::default());
    let manager = HookManager::default().with_receipt_preparation(receipt.clone());
    let mut carried = StagedEffects::default();
    let (_, settled) = settle_held(
        &manager,
        &script,
        Some(&mut carried),
        Some("settling-delivery"),
    );
    assert!(settled.is_ok(), "{settled:?}");
    assert!(
        carried == StagedEffects::default(),
        "a settled delivery hands out nothing: {:?}",
        serde_json::to_value(&carried)
    );
    let staged = receipt
        .0
        .lock()
        .unwrap()
        .take()
        .expect("the delivery's receipt was prepared");
    assert_eq!(staged.session_variables, Some(json!({"replay_marker": 1})));
    script.finished();
}
