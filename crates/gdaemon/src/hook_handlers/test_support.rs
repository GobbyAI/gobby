use gobby_ingress::seams::HandlerError;
use gobby_workflows::event::{HookEvent, HookEventType, HookResponse, SessionSource};
use time::OffsetDateTime;

pub(super) fn event(event_type: HookEventType) -> HookEvent {
    HookEvent {
        event_type,
        session_id: "fixture-session".into(),
        source: SessionSource::Claude,
        timestamp: OffsetDateTime::UNIX_EPOCH,
        machine_id: None,
        project_id: None,
        user_id: None,
        task_id: None,
        workflow_id: None,
        cwd: None,
        data: Default::default(),
        metadata: Default::default(),
        lifecycle: Default::default(),
    }
}

pub(super) fn assert_unavailable(
    event_type: HookEventType,
    result: Result<HookResponse, HandlerError>,
) {
    let Err(HandlerError::SeamUnavailable { message }) = result else {
        panic!("expected a typed refusal for {}", event_type.as_str());
    };
    assert_eq!(
        message,
        format!(
            "native hook handler unavailable for {}",
            event_type.as_str()
        ),
    );
}
