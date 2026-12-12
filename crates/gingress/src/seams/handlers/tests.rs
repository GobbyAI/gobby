use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll, Waker};

use gobby_workflows::event::{HookDecision, HookEvent, HookEventType, HookResponse, SessionSource};
use serde_json::json;
use time::OffsetDateTime;

use super::{GrokPendingContext, HandlerError, HookHandlers, PendingContextError};

fn event(event_type: HookEventType) -> HookEvent {
    HookEvent {
        event_type,
        session_id: "provider-session".into(),
        source: SessionSource::Grok,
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

fn ready<T>(mut future: Pin<Box<dyn Future<Output = T> + Send + '_>>) -> T {
    match future
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
    {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("test-only handler returned a pending future"),
    }
}

struct MockHandlers;

impl HookHandlers for MockHandlers {
    fn has_handler(&self, event_type: HookEventType) -> bool {
        matches!(
            event_type,
            HookEventType::SessionStart | HookEventType::SessionEnd | HookEventType::Notification
        )
    }

    fn handle_session_start<'a>(
        &'a self,
        event: &'a mut HookEvent,
    ) -> Pin<Box<dyn Future<Output = Result<HookResponse, HandlerError>> + Send + 'a>> {
        Box::pin(async move {
            event
                .metadata
                .insert("_platform_session_id".into(), json!("bound-session"));
            Ok(HookResponse {
                context: Some("startup context".into()),
                ..Default::default()
            })
        })
    }

    fn handle_session_end<'a>(
        &'a self,
        _event: &'a mut HookEvent,
    ) -> Pin<Box<dyn Future<Output = Result<HookResponse, HandlerError>> + Send + 'a>> {
        Box::pin(async {
            Err(HandlerError::Handler {
                message: "session end failed".into(),
            })
        })
    }

    fn handle_event<'a>(
        &'a self,
        event: &'a mut HookEvent,
    ) -> Pin<Box<dyn Future<Output = Result<HookResponse, HandlerError>> + Send + 'a>> {
        Box::pin(async move {
            event.metadata.insert("observed".into(), json!(true));
            Ok(HookResponse::default())
        })
    }
}

struct MockPending;

impl GrokPendingContext for MockPending {
    fn mark_briefing_turn<'a>(
        &'a self,
        event: &'a mut HookEvent,
    ) -> Pin<Box<dyn Future<Output = Result<(), PendingContextError>> + Send + 'a>> {
        Box::pin(async move {
            event
                .metadata
                .insert("_grok_briefing_turn".into(), json!(true));
            Ok(())
        })
    }

    fn process_response<'a>(
        &'a self,
        _event: &'a mut HookEvent,
        _response: &'a mut HookResponse,
    ) -> Pin<Box<dyn Future<Output = Result<(), PendingContextError>> + Send + 'a>> {
        Box::pin(async { Err(PendingContextError::QueueUnavailable) })
    }

    fn flush_response<'a>(
        &'a self,
        _event: &'a mut HookEvent,
        response: &'a mut HookResponse,
    ) -> Pin<Box<dyn Future<Output = Result<(), PendingContextError>> + Send + 'a>> {
        Box::pin(async move {
            response.context = Some("full queued component".into());
            Ok(())
        })
    }
}

#[test]
fn declared_handler_seam_retains_mutable_shared_event_and_typed_outcome() {
    let handlers: &dyn HookHandlers = &MockHandlers;
    let mut start = event(HookEventType::SessionStart);
    assert!(handlers.has_handler(start.event_type));
    let response = ready(handlers.handle_session_start(&mut start)).expect("start response");
    assert_eq!(start.metadata["_platform_session_id"], "bound-session");
    assert_eq!(response.context.as_deref(), Some("startup context"));

    let mut end = event(HookEventType::SessionEnd);
    assert!(handlers.has_handler(end.event_type));
    assert_eq!(
        ready(handlers.handle_session_end(&mut end)),
        Err(HandlerError::Handler {
            message: "session end failed".into()
        })
    );

    let mut observation = event(HookEventType::Notification);
    assert!(handlers.has_handler(observation.event_type));
    assert_eq!(
        ready(handlers.handle_event(&mut observation)),
        Ok(HookResponse::default())
    );
    assert_eq!(observation.metadata["observed"], true);
    assert!(!handlers.has_handler(HookEventType::Setup));
}

#[test]
fn declared_pending_context_seam_keeps_typed_failure_and_mutable_response() {
    let pending: &dyn GrokPendingContext = &MockPending;
    let mut delivery = event(HookEventType::BeforeAgent);
    assert_eq!(ready(pending.mark_briefing_turn(&mut delivery)), Ok(()));
    assert_eq!(delivery.metadata["_grok_briefing_turn"], true);
    let mut denied = HookResponse {
        decision: HookDecision::Deny,
        reason: Some("full unqueued reason".into()),
        ..Default::default()
    };
    assert_eq!(
        ready(pending.process_response(&mut delivery, &mut denied)),
        Err(PendingContextError::QueueUnavailable)
    );
    assert_eq!(denied.decision, HookDecision::Deny);
    assert_eq!(denied.reason.as_deref(), Some("full unqueued reason"));
    let mut allowed = HookResponse::default();
    assert_eq!(
        ready(pending.flush_response(&mut delivery, &mut allowed)),
        Ok(())
    );
    assert_eq!(allowed.context.as_deref(), Some("full queued component"));
}

#[test]
fn declared_seam_errors_keep_diagnostic_and_class() {
    let errors: [(Box<dyn std::error::Error>, &str); 5] = [
        (
            Box::new(HandlerError::Ingress {
                reason: "ingress refused".into(),
            }),
            "ingress refused",
        ),
        (
            Box::new(HandlerError::Handler {
                message: "handler failed".into(),
            }),
            "handler failed",
        ),
        (
            Box::new(HandlerError::SeamUnavailable {
                message: "owner offline".into(),
            }),
            "seam unavailable: owner offline",
        ),
        (
            Box::new(PendingContextError::QueueUnavailable),
            "pending context queue unavailable",
        ),
        (
            Box::new(PendingContextError::Storage {
                message: "storage offline".into(),
            }),
            "pending context storage failed: storage offline",
        ),
    ];
    for (error, expected) in errors {
        assert_eq!(error.to_string(), expected);
    }
}
