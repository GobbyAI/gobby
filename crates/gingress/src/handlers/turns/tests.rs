use chrono::{DateTime, Utc};
use gobby_agents::turn::TurnEvidence;
use gobby_core::json::Json;
use gobby_workflows::event::{
    HookEvent, HookEventType, HookLifecycle, ProtocolCursor, SessionSource,
};
use serde_json::Map;
use time::OffsetDateTime;

use super::project_turn_evidence;

const SECONDS: i64 = 1_700_000_001;
const NANOS: u32 = 123_456_789;

fn event(lifecycle: HookLifecycle) -> HookEvent {
    HookEvent {
        event_type: HookEventType::InstructionsLoaded,
        session_id: "synthetic-observation".into(),
        source: SessionSource::Grok,
        timestamp: OffsetDateTime::from_unix_timestamp_nanos(
            i128::from(SECONDS) * 1_000_000_000 + i128::from(NANOS),
        )
        .unwrap(),
        data: Map::new(),
        machine_id: None,
        cwd: None,
        user_id: None,
        project_id: None,
        task_id: None,
        workflow_id: None,
        metadata: Map::new(),
        lifecycle,
    }
}

fn timestamp() -> DateTime<Utc> {
    DateTime::from_timestamp(SECONDS, NANOS).unwrap()
}

#[test]
fn turn_evidence_preserves_text_cursor_and_observation_fields() {
    let event = event(HookLifecycle {
        provider_turn_key: Some("turn-example".into()),
        request_id: Some("request-example".into()),
        protocol_cursor: Some(
            ProtocolCursor::try_from(&Json::Str("cursor-example".into())).unwrap(),
        ),
        ..HookLifecycle::default()
    });
    assert_eq!(
        project_turn_evidence(&event),
        Ok(TurnEvidence {
            source: "grok".into(),
            generation: None,
            provider_turn_key: Some("turn-example".into()),
            request_id: Some("request-example".into()),
            cursor: Some(ProtocolCursor::try_from(&Json::Str("cursor-example".into())).unwrap()),
            event_time: timestamp(),
        })
    );
}

#[test]
fn turn_evidence_preserves_unsigned_cursor() {
    let event = event(HookLifecycle {
        protocol_cursor: Some(ProtocolCursor::try_from(&Json::Int("42".into())).unwrap()),
        ..HookLifecycle::default()
    });
    assert_eq!(
        project_turn_evidence(&event),
        Ok(TurnEvidence {
            source: "grok".into(),
            generation: None,
            provider_turn_key: None,
            request_id: None,
            cursor: Some(ProtocolCursor::try_from(&Json::Int("42".into())).unwrap()),
            event_time: timestamp(),
        })
    );
}

#[test]
fn turn_evidence_preserves_absent_optional_fields() {
    let event = event(HookLifecycle::default());
    assert_eq!(
        project_turn_evidence(&event),
        Ok(TurnEvidence {
            source: "grok".into(),
            generation: None,
            provider_turn_key: None,
            request_id: None,
            cursor: None,
            event_time: timestamp(),
        })
    );
}

#[test]
fn turn_evidence_preserves_bool_signed_and_large_integer_cursors() {
    for raw in [
        Json::Bool(true),
        Json::Bool(false),
        Json::Int("-71".into()),
        Json::Int("18446744073709551633".into()),
    ] {
        let cursor = ProtocolCursor::try_from(&raw).unwrap();
        let event = event(HookLifecycle {
            protocol_cursor: Some(cursor.clone()),
            ..HookLifecycle::default()
        });
        assert_eq!(
            project_turn_evidence(&event),
            Ok(TurnEvidence {
                source: "grok".into(),
                generation: None,
                provider_turn_key: None,
                request_id: None,
                cursor: Some(cursor),
                event_time: timestamp(),
            }),
            "{raw:?}"
        );
    }
}
