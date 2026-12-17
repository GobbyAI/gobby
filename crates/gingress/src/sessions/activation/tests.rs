use std::sync::Mutex;
use std::task::{Context, Poll, Waker};

use gobby_workflows::engine::driver::SessionBinding;
use gobby_workflows::event::{HookDecision, HookEventType, SessionSource};
use serde_json::json;
use time::OffsetDateTime;

use super::*;
use crate::handlers::agent::grok_pending::PendingComponent;

fn event(source: SessionSource) -> HookEvent {
    HookEvent {
        event_type: HookEventType::BeforeAgent,
        session_id: "provider-session".into(),
        source,
        timestamp: OffsetDateTime::UNIX_EPOCH,
        data: Default::default(),
        machine_id: None,
        cwd: None,
        user_id: None,
        project_id: None,
        task_id: None,
        workflow_id: None,
        metadata: Default::default(),
        lifecycle: Default::default(),
    }
}

fn ready<T>(mut future: BoxFut<'_, T>) -> T {
    match future
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
    {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("scripted activation unexpectedly pending"),
    }
}

#[test]
fn deferred_grok_pretool_flush_represents_pending_context_without_acknowledging_it() {
    let mut event = event(SessionSource::Grok);
    event.event_type = HookEventType::BeforeTool;
    let component = PendingComponent {
        id: "queued-briefing".into(),
        text: "The queued session briefing.".into(),
        message_ids: vec!["message-id".into()],
        parts: vec![],
        staged_effects: Default::default(),
        plan_directive: None,
    };
    let mut state = PendingState::default();
    state.briefing.enqueue(component.clone());
    let blocked = HookResponse {
        decision: HookDecision::Block,
        ..HookResponse::default()
    };
    assert!(
        prepare_deferred_grok_pretool_flush(&event, &blocked, &mut state)
            .expect("blocked calls leave context queued")
            .is_none()
    );
    assert_eq!(state.briefing.pending(), std::slice::from_ref(&component));

    let allowed = HookResponse::default();
    let flush = prepare_deferred_grok_pretool_flush(&event, &allowed, &mut state)
        .expect("the queued briefing is readable")
        .expect("the allowed Grok tool response can carry pending context");
    assert!(flush.text.contains(&component.text));
    let staged = PendingComponent {
        parts: vec![(component.id.clone(), component.text.clone())],
        ..component
    };
    assert_eq!(flush.represented, [staged]);
    assert_eq!(state.briefing.pending(), flush.represented.as_slice());
    assert!(state.delivery.is_none());
}

struct Script {
    help: bool,
    activation: Result<Option<HookResponse>, HandlerError>,
    flush_fails: bool,
    trace: Mutex<Vec<&'static str>>,
}

impl Script {
    fn new(activation: Result<Option<HookResponse>, HandlerError>) -> Self {
        Self {
            help: false,
            activation,
            flush_fails: false,
            trace: Mutex::new(vec![]),
        }
    }

    fn note(&self, operation: &'static str) {
        self.trace.lock().unwrap().push(operation);
    }
}

impl DeferredMaterialization for Script {
    fn has_deferred_help_activation<'a>(&'a self, _event: &'a HookEvent) -> BoxFut<'a, bool> {
        Box::pin(async {
            self.note("help");
            self.help
        })
    }

    fn activate<'a>(
        &'a self,
        event: &'a mut HookEvent,
        _binding: Option<&'a SessionBinding>,
        _deadline: Instant,
    ) -> BoxFut<'a, Result<Option<HookResponse>, HandlerError>> {
        Box::pin(async {
            assert!(!event.metadata.contains_key("_session_just_materialized"));
            self.note("activate");
            self.activation.clone()
        })
    }

    fn report_activation_error(&self, _error: &HandlerError) {
        self.note("activation-error");
    }

    fn report_flush_error(&self, _error: &PendingContextError) {
        self.note("flush-error");
    }
}

impl GrokPendingContext for Script {
    fn mark_briefing_turn<'a>(
        &'a self,
        _event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<(), PendingContextError>> {
        panic!("briefing is outside materialization")
    }

    fn process_response<'a>(
        &'a self,
        _event: &'a mut HookEvent,
        _response: &'a mut HookResponse,
    ) -> BoxFut<'a, Result<(), PendingContextError>> {
        panic!("ordinary response processing is outside materialization")
    }

    fn flush_response<'a>(
        &'a self,
        event: &'a mut HookEvent,
        response: &'a mut HookResponse,
    ) -> BoxFut<'a, Result<(), PendingContextError>> {
        Box::pin(async {
            self.note("flush");
            if event.source == SessionSource::Grok {
                assert_eq!(
                    event.metadata.get("_session_just_materialized"),
                    Some(&json!(true))
                );
            }
            if self.flush_fails {
                return Err(PendingContextError::QueueUnavailable);
            }
            response.context = Some("flushed context".into());
            Ok(())
        })
    }
}

#[test]
fn deferred_materialization_trigger_and_continuation_preserve_marker_order() {
    let script = Script::new(Ok(None));
    let mut event = event(SessionSource::Grok);
    assert!(
        ready(flush_deferred_session_materialization(
            &script,
            &mut event,
            None,
            Instant::now(),
            &script
        ))
        .unwrap()
        .is_none()
    );
    assert_eq!(*script.trace.lock().unwrap(), ["help"]);
    assert!(!event.metadata.contains_key("_session_just_materialized"));

    script.trace.lock().unwrap().clear();
    event
        .metadata
        .insert("_session_just_materialized".into(), json!(true));
    assert!(
        ready(flush_deferred_session_materialization(
            &script,
            &mut event,
            None,
            Instant::now(),
            &script
        ))
        .unwrap()
        .is_none()
    );
    assert_eq!(*script.trace.lock().unwrap(), ["activate"]);
    assert_eq!(
        event.metadata.get("_session_just_materialized"),
        Some(&json!(true))
    );
}

#[test]
fn deferred_materialization_early_response_flushes_once_and_preserves_decision() {
    let mut script = Script::new(Ok(Some(HookResponse {
        decision: HookDecision::Block,
        reason: Some("ordinary refusal".into()),
        ..Default::default()
    })));
    script.help = true;
    let mut event = event(SessionSource::Grok);
    let response = ready(flush_deferred_session_materialization(
        &script,
        &mut event,
        None,
        Instant::now(),
        &script,
    ))
    .unwrap()
    .unwrap();
    assert_eq!(response.decision, HookDecision::Block);
    assert_eq!(response.reason.as_deref(), Some("ordinary refusal"));
    assert_eq!(response.context.as_deref(), Some("flushed context"));
    assert_eq!(*script.trace.lock().unwrap(), ["help", "activate", "flush"]);
    assert!(!event.metadata.contains_key("_session_just_materialized"));

    script.trace.lock().unwrap().clear();
    script.flush_fails = true;
    let response = ready(flush_deferred_session_materialization(
        &script,
        &mut event,
        None,
        Instant::now(),
        &script,
    ))
    .unwrap()
    .unwrap();
    assert_eq!(response.decision, HookDecision::Block);
    assert_eq!(response.reason.as_deref(), Some("ordinary refusal"));
    assert_eq!(response.context, None);
    assert_eq!(
        *script.trace.lock().unwrap(),
        ["help", "activate", "flush", "flush-error"]
    );
    assert!(!event.metadata.contains_key("_session_just_materialized"));
}

#[test]
fn deferred_materialization_non_grok_continuation_does_not_add_marker() {
    let script = Script::new(Ok(None));
    let mut event = event(SessionSource::Claude);
    event
        .metadata
        .insert("_session_just_materialized".into(), json!(true));
    assert!(
        ready(flush_deferred_session_materialization(
            &script,
            &mut event,
            None,
            Instant::now(),
            &script
        ))
        .unwrap()
        .is_none()
    );
    assert_eq!(*script.trace.lock().unwrap(), ["activate"]);
    assert!(!event.metadata.contains_key("_session_just_materialized"));
}

#[test]
fn deferred_materialization_unavailable_binding_is_not_successful_activation() {
    let mut event = event(SessionSource::Grok);
    let binding = UnboundDeferredMaterialization;
    assert!(!ready(binding.has_deferred_help_activation(&event)));
    assert!(matches!(
        ready(binding.activate(&mut event, None, Instant::now())),
        Err(HandlerError::SeamUnavailable { .. })
    ));
    assert!(event.metadata.is_empty());
}

#[test]
fn deferred_materialization_activation_error_reports_without_flushing() {
    let script = Script::new(Err(HandlerError::Handler {
        message: "boom".into(),
    }));
    let mut event = event(SessionSource::Grok);
    event
        .metadata
        .insert("_session_just_materialized".into(), json!(true));
    let response = ready(flush_deferred_session_materialization(
        &script,
        &mut event,
        None,
        Instant::now(),
        &script,
    ))
    .unwrap()
    .expect("ordinary activation failure produces a diagnostic response");
    assert_eq!(response.decision, HookDecision::Allow);
    assert_eq!(response.reason.as_deref(), Some("Handler error: boom"));
    assert_eq!(
        *script.trace.lock().unwrap(),
        ["activate", "activation-error"]
    );
    assert!(!event.metadata.contains_key("_session_just_materialized"));
}

#[test]
fn deferred_materialization_propagates_typed_failures_without_response() {
    let mut event = event(SessionSource::Grok);
    let binding = UnboundDeferredMaterialization;
    let pending = Script::new(Ok(None));
    event
        .metadata
        .insert("_session_just_materialized".into(), json!(true));
    assert!(matches!(
        ready(flush_deferred_session_materialization(
            &binding,
            &mut event,
            None,
            Instant::now(),
            &pending
        )),
        Err(HandlerError::SeamUnavailable { .. })
    ));
    assert!(pending.trace.lock().unwrap().is_empty());
    assert!(!event.metadata.contains_key("_session_just_materialized"));

    let denied = Script::new(Err(HandlerError::Ingress {
        reason: "admission refused".into(),
    }));
    event
        .metadata
        .insert("_session_just_materialized".into(), json!(true));
    assert_eq!(
        ready(flush_deferred_session_materialization(
            &denied,
            &mut event,
            None,
            Instant::now(),
            &pending
        )),
        Err(HandlerError::Ingress {
            reason: "admission refused".into()
        })
    );
    assert_eq!(
        *denied.trace.lock().unwrap(),
        ["activate", "activation-error"]
    );
    assert!(!event.metadata.contains_key("_session_just_materialized"));
    assert!(pending.trace.lock().unwrap().is_empty());
}
