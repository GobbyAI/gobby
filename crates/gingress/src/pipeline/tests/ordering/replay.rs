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
    let mut manager = HookManager::default();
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
