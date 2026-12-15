use uuid::Uuid;

use super::*;

#[test]
fn manager_checks_caller_scope_before_reading_compaction_owner() {
    let project = Uuid::from_u128(51);
    let other = Uuid::from_u128(52);
    let confined = |admitted_project| {
        Some(HookCallerScope::Project {
            caller_project: project,
            admitted_project,
        })
    };
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for (label, caller, top_level, payload, allowed) in [
        ("missing caller", None, None, json!(null), false),
        (
            "missing admitted project",
            confined(None),
            Some(project),
            json!(project),
            false,
        ),
        (
            "different admitted project",
            confined(Some(other)),
            Some(project),
            json!(project),
            false,
        ),
        (
            "conflicting top-level project",
            confined(Some(project)),
            Some(other),
            json!(project),
            false,
        ),
        (
            "conflicting payload project",
            confined(Some(project)),
            Some(project),
            json!(other),
            false,
        ),
        (
            "malformed payload project",
            confined(Some(project)),
            Some(project),
            json!(123),
            false,
        ),
        (
            "verified project",
            confined(Some(project)),
            Some(project),
            json!(project),
            true,
        ),
        (
            "verified operator",
            Some(HookCallerScope::Operator),
            None,
            json!(null),
            true,
        ),
    ] {
        let mut script = Script::new([Action::ScanNewest]);
        script.replay_fixture = true;
        let mut delivery = event(HookEventType::SessionStart);
        delivery.project_id = top_level.map(|project| project.to_string());
        delivery.data = json!({
            "source": "compact",
            "transcript_path": "/synthetic/main.jsonl",
            "project_id": payload,
        })
        .as_object()
        .unwrap()
        .clone();
        let mut release = Release;
        let mut manager = HookManager::default();
        let response = ready(manager.dispatch(
            &script.ports(),
            AdmittedDelivery {
                event: &mut delivery,
                receipt_delivery_id: None,
                scope: EpochScope::Local,
                caller,
                received_at: OffsetDateTime::UNIX_EPOCH,
                deadline: script.deadline,
                admission: &mut release,
            },
        ));
        let unread = script.calls.lock().unwrap().len();
        actual.push((label, response, unread));
        expected.push(if allowed {
            (label, Ok(HookResponse::default()), 0)
        } else {
            (label, Err(DispatchError::CallerScopeRefused), 1)
        });
    }
    assert_eq!(actual, expected);
}

#[test]
fn manager_keeps_compaction_state_separate_for_admitted_projects() {
    let mut script = Script::new([Action::ScanNewest, Action::ScanNewest]);
    script.replay_fixture = true;
    let ports = script.ports();
    let mut manager = HookManager::default();
    let mut release = Release;
    for project in [Uuid::from_u128(51), Uuid::from_u128(52)] {
        let mut delivery = event(HookEventType::SessionStart);
        delivery.data = json!({
            "source": "compact",
            "transcript_path": "/synthetic/main.jsonl",
        })
        .as_object()
        .unwrap()
        .clone();
        assert_eq!(
            ready(manager.dispatch(
                &ports,
                AdmittedDelivery {
                    event: &mut delivery,
                    receipt_delivery_id: None,
                    scope: EpochScope::Local,
                    caller: Some(HookCallerScope::Project {
                        caller_project: project,
                        admitted_project: Some(project),
                    }),
                    received_at: OffsetDateTime::UNIX_EPOCH,
                    deadline: script.deadline,
                    admission: &mut release,
                },
            )),
            Ok(HookResponse::default())
        );
        assert_eq!(delivery.project_id, Some(project.to_string()));
        assert_eq!(delivery.data["project_id"], json!(project));
    }
    assert!(script.calls.lock().unwrap().is_empty());
}
