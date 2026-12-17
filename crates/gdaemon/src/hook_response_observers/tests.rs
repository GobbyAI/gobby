use std::sync::Mutex;

use gobby_core::family::PublishRefused;
use gobby_workflows::event::{HookEventType, SessionSource};
use serde_json::{Value, json};
use time::OffsetDateTime;

use super::*;

#[derive(Default)]
struct Fixture {
    frames: Mutex<Vec<Value>>,
}

impl FramePublisher for Fixture {
    fn publish_frames(&self, filter: &Value, frames: Vec<String>) -> Result<(), PublishRefused> {
        assert_eq!(frames.len(), 1);
        let frame = serde_json::from_str(&frames[0]).expect("valid broadcast frame");
        assert_eq!(filter, &frame);
        self.frames.lock().unwrap().push(frame);
        Ok(())
    }
}

impl ResponseObservers for Fixture {
    fn enrich<'a>(
        &'a self,
        _: &'a HookEvent,
        response: &'a mut HookResponse,
        _: &'a [ContextPart],
    ) -> BoxFut<'a, Result<(), DispatchError>> {
        Box::pin(async {
            response.context = Some("enriched context".into());
            Ok(())
        })
    }

    fn broadcast<'a>(
        &'a self,
        _: &'a HookEvent,
        _: &'a HookResponse,
    ) -> BoxFut<'a, Result<(), DispatchError>> {
        panic!("the native observer must use the frame publisher")
    }
}

fn event() -> HookEvent {
    HookEvent {
        event_type: HookEventType::SessionStart,
        session_id: "external-session".into(),
        source: SessionSource::Claude,
        timestamp: OffsetDateTime::UNIX_EPOCH,
        data: [("source".into(), json!("startup"))].into_iter().collect(),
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

#[tokio::test]
async fn configured_defaults_publish_the_typed_payload() -> anyhow::Result<()> {
    let fixture = Fixture::default();
    let config = HookBroadcastSettings::default();
    let observers = NativeResponseObservers {
        enricher: &fixture,
        publisher: &fixture,
        settings: Some(&config),
    };
    let event = event();
    let mut response = HookResponse::default();
    observers.enrich(&event, &mut response, &[]).await?;
    observers.broadcast(&event, &response).await?;
    let frames = fixture.frames.lock().unwrap();
    assert_eq!(frames.len(), 1);
    let frame = &frames[0];
    assert_eq!(frame["type"], "hook_event");
    assert_eq!(frame["event_type"], "session-start");
    assert_eq!(frame["session_id"], "external-session");
    assert_eq!(frame["data"]["external_id"], "external-session");
    assert_eq!(frame["data"]["source"], "startup");
    assert_eq!(frame["result"]["additionalContext"], "enriched context");
    assert!(frame["timestamp"].is_string());
    Ok(())
}

#[tokio::test]
async fn selected_event_without_payload_publishes_only_the_envelope() -> anyhow::Result<()> {
    let fixture = Fixture::default();
    let config = HookBroadcastSettings {
        include_payload: false,
        ..HookBroadcastSettings::default()
    };
    let observers = NativeResponseObservers {
        enricher: &fixture,
        publisher: &fixture,
        settings: Some(&config),
    };
    observers
        .broadcast(&event(), &HookResponse::default())
        .await?;
    let frames = fixture.frames.lock().unwrap();
    assert_eq!(frames.len(), 1);
    let frame = frames[0].as_object().unwrap();
    assert_eq!(frame.len(), 3);
    assert!(frame.contains_key("event_type"));
    assert!(frame.contains_key("timestamp"));
    assert!(frame.contains_key("type"));
    Ok(())
}

#[tokio::test]
async fn missing_disabled_or_unselected_config_does_not_publish() -> anyhow::Result<()> {
    let fixture = Fixture::default();
    let disabled = HookBroadcastSettings {
        enabled: false,
        ..HookBroadcastSettings::default()
    };
    let unselected = HookBroadcastSettings {
        broadcast_events: vec!["stop".into()],
        ..HookBroadcastSettings::default()
    };
    for settings in [None, Some(&disabled), Some(&unselected)] {
        let observers = NativeResponseObservers {
            enricher: &fixture,
            publisher: &fixture,
            settings,
        };
        observers
            .broadcast(&event(), &HookResponse::default())
            .await?;
        assert!(fixture.frames.lock().unwrap().is_empty());
    }
    Ok(())
}
