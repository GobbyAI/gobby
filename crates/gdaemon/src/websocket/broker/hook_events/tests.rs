use futures_util::sink::drain;
use serde_json::json;

use super::super::{ConnectionId, EntryMode};
use super::*;

fn confinement(project_id: Uuid, session_id: Uuid) -> Confinement {
    Confinement {
        user_id: Uuid::new_v4().to_string(),
        project_id: project_id.to_string(),
        session_id: Some(session_id.to_string()),
        run_id: None,
        expires_at: i64::MAX,
    }
}

#[tokio::test]
async fn native_hook_selection_uses_trusted_project_and_session_for_confined_readers() {
    let broker = BroadcastBroker::default();
    let project_id = Uuid::new_v4();
    let session_id = Uuid::new_v4();
    let scope = HookObservationScope {
        project_id,
        session_id,
    };
    let selectors = [
        "hook_event:session_id=shared-external-id",
        "hook_event",
        "session-start",
    ]
    .map(str::to_owned);
    let recipients = [
        (true, confinement(project_id, session_id)),
        (true, confinement(Uuid::new_v4(), session_id)),
        (true, confinement(project_id, Uuid::new_v4())),
        (false, confinement(project_id, session_id)),
        (false, confinement(project_id, session_id)),
    ];
    for (index, (confined, confinement)) in recipients.into_iter().enumerate() {
        let id = ConnectionId::new(index as u64 + 1);
        let registration = broker
            .register(id, EntryMode::Browser, confined, drain(), || {})
            .expect("unique fixture connection");
        broker.add_subscriptions(
            id,
            match (index, confined) {
                (_, true) => selectors.to_vec(),
                (3, false) => vec![selectors[0].clone()],
                _ => vec!["hook_event:task_id=task-1".to_owned()],
            },
        );
        assert_eq!(
            broker
                .subscribe_confined_hook_observation(&registration, &confinement)
                .is_ok(),
            confined
        );
    }
    let filter = json!({
        "type": "hook_event",
        "event_type": "session-start",
        "session_id": "shared-external-id",
        "task_id": "task-1",
    });
    let header = json!({"type": "hook_event", "event_type": "session-start"});
    let entries = broker.entries();
    let eligible =
        |id, scope, filter| selects_hook(&entries[&ConnectionId::new(id)], scope, filter);
    assert!(eligible(1, Some(scope), &filter));
    assert!(!eligible(1, None, &filter));
    assert!(!eligible(1, Some(scope), &header));
    assert!(!eligible(2, Some(scope), &filter));
    assert!(!eligible(3, Some(scope), &filter));
    assert!(eligible(4, None, &filter));
    assert!(!eligible(4, None, &header));
    assert!(eligible(5, None, &filter));
    assert!(!eligible(5, None, &header));
}
