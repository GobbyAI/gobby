use gobby_workflows::event::HookResponse;
use serde_json::{Map, Value, json};

use super::responses::{SessionStartResponseInput, compose_session_response};

#[test]
fn session_start_response_preserves_banner_context_and_metadata() {
    let additional = vec![
        ("task".to_owned(), "Current task".to_owned()),
        ("empty".to_owned(), String::new()),
        ("note".to_owned(), "Resume note".to_owned()),
    ];
    let terminal = Map::from_iter([
        ("id".to_owned(), json!("terminal-example")),
        ("optional".to_owned(), Value::Null),
        ("index".to_owned(), json!(0)),
    ]);
    let response: HookResponse = compose_session_response(SessionStartResponseInput {
        session_id: Some("session-example"),
        session_ref: Some("example#42"),
        external_id: "external-example",
        parent_session_id: Some("parent-example"),
        machine_id: "machine-example",
        project_id: Some("project-example"),
        task_id: Some("task-example"),
        additional_context: &additional,
        is_pre_created: true,
        terminal_context: Some(&terminal),
    });
    assert_eq!(
        response.system_message.as_deref(),
        Some("\nGobby Session ID: example#42 (session-example)")
    );
    assert_eq!(
        response.context_parts,
        [
            (
                "parent_session".to_owned(),
                "Parent session: parent-example".to_owned(),
            ),
            additional[0].clone(),
            additional[2].clone(),
        ]
    );
    assert_eq!(
        response.context.as_deref(),
        Some("Parent session: parent-example\n\nCurrent task\n\nResume note")
    );
    assert_eq!(
        Value::Object(response.metadata),
        json!({
            "session_id": "session-example",
            "session_ref": "example#42",
            "parent_session_id": "parent-example",
            "machine_id": "machine-example",
            "project_id": "project-example",
            "external_id": "external-example",
            "task_id": "task-example",
            "is_pre_created": true,
            "terminal_id": "terminal-example",
            "terminal_index": 0
        })
    );
}

#[test]
fn session_start_response_falls_back_to_id_without_extra_context() {
    let response: HookResponse = compose_session_response(SessionStartResponseInput {
        session_id: Some("session-example"),
        session_ref: None,
        external_id: "external-example",
        parent_session_id: None,
        machine_id: "machine-example",
        project_id: None,
        task_id: None,
        additional_context: &[],
        is_pre_created: false,
        terminal_context: None,
    });
    assert_eq!(
        response.system_message.as_deref(),
        Some("\nGobby Session ID: session-example")
    );
    assert!(response.context.is_none());
    assert!(response.context_parts.is_empty());
    assert_eq!(
        Value::Object(response.metadata),
        json!({
            "session_id": "session-example",
            "session_ref": "session-example",
            "parent_session_id": null,
            "machine_id": "machine-example",
            "project_id": null,
            "external_id": "external-example",
            "task_id": null
        })
    );
}

#[test]
fn session_start_claimed_tasks_preserve_order_and_compact_format() {
    use super::responses::{ClaimedTaskInfo, build_claimed_task_context};

    let tasks = [
        ClaimedTaskInfo {
            reference: "#42",
            status: "ready",
            title: "Resume ordinary work",
        },
        ClaimedTaskInfo {
            reference: "#43",
            status: "escalated",
            title: "Review a decision",
        },
        ClaimedTaskInfo {
            reference: "#44",
            status: "closed",
            title: "Completed work",
        },
    ];
    assert_eq!(
        build_claimed_task_context(&tasks, true).as_deref(),
        Some("Claimed task refs: #42 [ready], #43 [escalated], #44 [closed]")
    );
    assert_eq!(
        build_claimed_task_context(&tasks, false).as_deref(),
        Some(concat!(
            "\n## Claimed Tasks (Persisted)\n\n",
            "You have claimed the following tasks from a previous context. ",
            "These tasks are still assigned to you.\n\n",
            "- #42 [ready] Resume ordinary work\n",
            "- #43 [escalated] Review a decision\n",
            "- #44 [closed] Completed work"
        ))
    );
    assert_eq!(build_claimed_task_context(&[], true), None);
    assert_eq!(build_claimed_task_context(&[], false), None);
}

#[test]
fn session_end_status_matches_compact_idle_and_exit_lifecycle() {
    use super::session_end::{SessionEndStatus, classify_end_status};
    use crate::adapters::hook_types::SessionEndReason;

    let cases = [
        (
            SessionEndReason::Compact,
            Some("terminal"),
            Some("active"),
            SessionEndStatus::AwaitingHandoff,
        ),
        (
            SessionEndReason::Idle,
            Some("web_chat"),
            Some("paused"),
            SessionEndStatus::Paused,
        ),
        (
            SessionEndReason::Idle,
            Some("web_chat"),
            Some("interrupted"),
            SessionEndStatus::Interrupted,
        ),
        (
            SessionEndReason::Idle,
            Some("web_chat"),
            Some("active"),
            SessionEndStatus::Idle,
        ),
        (
            SessionEndReason::Idle,
            Some("terminal"),
            Some("active"),
            SessionEndStatus::Expired,
        ),
        (
            SessionEndReason::Exit,
            Some("web_chat"),
            Some("active"),
            SessionEndStatus::Expired,
        ),
        (
            SessionEndReason::Other,
            None,
            None,
            SessionEndStatus::Expired,
        ),
    ];
    for (reason, session_type, previous, expected) in cases {
        let status = classify_end_status(reason, session_type, previous);
        assert_eq!(status, expected);
        assert_eq!(
            status.is_terminal_outcome(),
            expected == SessionEndStatus::Expired
        );
    }
}

#[test]
fn session_end_auto_link_enqueues_resolved_job_and_records_failure() {
    use std::{cell::RefCell, path::PathBuf};

    use super::session_end::{
        AutoLinkOutcome, LifecycleError, SessionEndAutoLink, SessionEndAutoLinkJob,
        enqueue_auto_link,
    };

    #[derive(Default)]
    struct FakeAutoLink {
        jobs: RefCell<Vec<SessionEndAutoLinkJob>>,
        fail: bool,
    }
    impl SessionEndAutoLink for FakeAutoLink {
        fn submit_session_end_auto_link(
            &self,
            job: SessionEndAutoLinkJob,
        ) -> Result<(), LifecycleError> {
            self.jobs.borrow_mut().push(job);
            if self.fail {
                Err(LifecycleError::Unavailable)
            } else {
                Ok(())
            }
        }
    }
    let job = SessionEndAutoLinkJob {
        session_id: "session-example".to_owned(),
        project_id: "project-example".to_owned(),
        machine_id: "machine-example".to_owned(),
        created_at: chrono::DateTime::parse_from_rfc3339("2026-01-02T03:04:05Z")
            .unwrap()
            .to_utc(),
        cwd: Some(PathBuf::from("/example/repo")),
    };
    let success = FakeAutoLink::default();
    assert_eq!(
        enqueue_auto_link(Some(&success), Some(job.clone())),
        AutoLinkOutcome::Accepted
    );
    assert_eq!(success.jobs.borrow().as_slice(), std::slice::from_ref(&job));

    let failure = FakeAutoLink {
        fail: true,
        ..FakeAutoLink::default()
    };
    assert_eq!(
        enqueue_auto_link(Some(&failure), Some(job.clone())),
        AutoLinkOutcome::Failed(LifecycleError::Unavailable)
    );
    assert_eq!(failure.jobs.borrow().as_slice(), std::slice::from_ref(&job));
    assert_eq!(
        enqueue_auto_link(Some(&success), None),
        AutoLinkOutcome::Skipped
    );
    assert_eq!(enqueue_auto_link(None, Some(job)), AutoLinkOutcome::Skipped);
    assert_eq!(success.jobs.borrow().len(), 1);
}

#[test]
fn agent_run_terminal_outcomes_with_mock_port() {
    use std::{
        future::Future,
        pin::pin,
        sync::Mutex,
        task::{Context, Poll, Waker},
    };

    use super::session_end::{
        AgentRunTermination, AgentRunTerminationRequest, LifecycleError, RunTerminalOutcome,
        TerminalAction,
    };

    type RecordedTerminationRequest = (String, String, String, Option<String>, u64, u64);

    struct FakeTerminalPort {
        requests: Mutex<Vec<RecordedTerminationRequest>>,
        outcome: Result<RunTerminalOutcome, LifecycleError>,
    }
    impl AgentRunTermination for FakeTerminalPort {
        async fn terminate(
            &self,
            request: AgentRunTerminationRequest<'_>,
        ) -> Result<RunTerminalOutcome, LifecycleError> {
            let action = match request.action {
                TerminalAction::Complete => "complete".to_owned(),
                TerminalAction::Fail { reason } => format!("fail: {reason}"),
            };
            self.requests.lock().unwrap().push((
                request.run_id.to_owned(),
                request.session_id.to_owned(),
                action,
                request.result.map(str::to_owned),
                request.tool_calls_count,
                request.turns_used,
            ));
            self.outcome.clone()
        }
    }

    fn sendable_mock_future(
        port: &impl AgentRunTermination,
        request: AgentRunTerminationRequest<'_>,
    ) -> impl Future<Output = Result<RunTerminalOutcome, LifecycleError>> + Send {
        port.terminate(request)
    }

    let mut context = Context::from_waker(Waker::noop());
    for (action, expected_action, outcome) in [
        (
            TerminalAction::Complete,
            "complete",
            Ok(RunTerminalOutcome::Terminated {
                persisted_status: "completed".to_owned(),
            }),
        ),
        (
            TerminalAction::Fail { reason: "example" },
            "fail: example",
            Ok(RunTerminalOutcome::AlreadyTerminal {
                status: "failed".to_owned(),
            }),
        ),
        (
            TerminalAction::Complete,
            "complete",
            Ok(RunTerminalOutcome::OwnedByTerminator),
        ),
        (
            TerminalAction::Complete,
            "complete",
            Ok(RunTerminalOutcome::NotFound),
        ),
        (
            TerminalAction::Complete,
            "complete",
            Err(LifecycleError::Unavailable),
        ),
    ] {
        let port = FakeTerminalPort {
            requests: Mutex::new(Vec::new()),
            outcome: outcome.clone(),
        };
        let request = AgentRunTerminationRequest {
            run_id: "run-example",
            session_id: "session-example",
            action,
            result: Some("example result"),
            tool_calls_count: 3,
            turns_used: 2,
        };
        let mut future = pin!(sendable_mock_future(&port, request));
        assert_eq!(future.as_mut().poll(&mut context), Poll::Ready(outcome));
        assert_eq!(
            port.requests.lock().unwrap().as_slice(),
            &[(
                "run-example".to_owned(),
                "session-example".to_owned(),
                expected_action.to_owned(),
                Some("example result".to_owned()),
                3,
                2,
            )]
        );
    }
}

#[test]
fn processor_registration_contract_with_mock_port() {
    use std::{
        cell::RefCell,
        path::{Path, PathBuf},
    };

    use super::{processor::SessionProcessor, session_end::LifecycleError};
    use uuid::Uuid;

    #[derive(Debug, Eq, PartialEq)]
    enum Call {
        Register(Uuid, PathBuf, String),
        Unregister(Uuid),
    }

    struct FakeProcessor {
        calls: RefCell<Vec<Call>>,
        outcome: Result<(), LifecycleError>,
    }
    impl SessionProcessor for FakeProcessor {
        fn register_session(
            &self,
            session_id: Uuid,
            transcript_path: &Path,
            source: &str,
        ) -> Result<(), LifecycleError> {
            self.calls.borrow_mut().push(Call::Register(
                session_id,
                transcript_path.to_owned(),
                source.to_owned(),
            ));
            self.outcome
        }

        fn unregister_session(&self, session_id: Uuid) -> Result<(), LifecycleError> {
            self.calls.borrow_mut().push(Call::Unregister(session_id));
            self.outcome
        }
    }

    let session_id = Uuid::from_u128(42);
    let transcript_path = Path::new("/example/transcript.jsonl");
    for outcome in [Ok(()), Err(LifecycleError::Unavailable)] {
        let port = FakeProcessor {
            calls: RefCell::new(Vec::new()),
            outcome,
        };
        assert_eq!(
            port.register_session(session_id, transcript_path, "example"),
            outcome
        );
        assert_eq!(port.unregister_session(session_id), outcome);
        assert_eq!(
            port.calls.borrow().as_slice(),
            &[
                Call::Register(session_id, transcript_path.to_owned(), "example".to_owned(),),
                Call::Unregister(session_id),
            ]
        );
    }
}

#[test]
fn summary_generation_contract_with_mock_port() {
    use std::{
        future::Future,
        pin::pin,
        sync::Mutex,
        task::{Context, Poll, Waker},
    };

    use super::{session_end::LifecycleError, summary::SessionSummaryGenerator};
    use uuid::Uuid;

    struct FakeSummaryGenerator {
        calls: Mutex<Vec<Uuid>>,
        outcome: Result<(), LifecycleError>,
    }
    impl SessionSummaryGenerator for FakeSummaryGenerator {
        async fn generate_session_summary(&self, session_id: Uuid) -> Result<(), LifecycleError> {
            self.calls.lock().unwrap().push(session_id);
            self.outcome
        }
    }

    fn sendable_mock_future(
        port: &impl SessionSummaryGenerator,
        session_id: Uuid,
    ) -> impl Future<Output = Result<(), LifecycleError>> + Send {
        port.generate_session_summary(session_id)
    }

    let session_id = Uuid::from_u128(43);
    let mut context = Context::from_waker(Waker::noop());
    for outcome in [Ok(()), Err(LifecycleError::Unavailable)] {
        let port = FakeSummaryGenerator {
            calls: Mutex::new(Vec::new()),
            outcome,
        };
        let mut future = pin!(sendable_mock_future(&port, session_id));
        assert_eq!(future.as_mut().poll(&mut context), Poll::Ready(outcome));
        assert_eq!(port.calls.lock().unwrap().as_slice(), &[session_id]);
    }
}

#[test]
fn plan_archive_request_matches_terminal_epic_event() {
    use serde_json::json;

    use super::plan::{PlanArchiveRequest, plan_archive_request};

    let cases = [
        (
            json!({
                "event_type": "task_closed",
                "task_ref": "#42",
                "root_task_ref": "#1",
                "project_id": "example",
                "closure_reason": "completed"
            }),
            Some(("#42", Some("example"), "closed-completed")),
        ),
        (
            json!({
                "event_type": "",
                "type": "task_closed",
                "task_ref": null,
                "root_task_ref": "#1",
                "project_id": "  ",
                "closure_reason": "",
                "closed_reason": "cancelled"
            }),
            Some(("#1", None, "closed-cancelled")),
        ),
        (
            json!({"status": "closed", "task_ref": " #7 ", "project_id": 12}),
            Some((" #7 ", None, "closed")),
        ),
        (
            json!({"event_type": "task_closed", "task_ref": "  ", "root_task_ref": "#1"}),
            None,
        ),
        (
            json!({"event_type": "task_closed", "task_ref": true, "root_task_ref": "#1"}),
            None,
        ),
        (
            json!({"event_type": "task_created", "type": "task_closed", "task_ref": "#1"}),
            None,
        ),
        (json!({"status": "closed"}), None),
    ];
    for (event, expected) in cases {
        assert_eq!(
            plan_archive_request(event.as_object().unwrap()),
            expected.map(|(task_ref, project_id, reason)| PlanArchiveRequest {
                task_ref,
                project_id,
                reason: reason.to_owned(),
            }),
            "{event}"
        );
    }
}

#[test]
fn hub_edit_notifies_the_trigger() {
    use std::{
        cell::RefCell,
        path::{Path, PathBuf},
    };

    use super::{
        session_end::LifecycleError,
        tool::{EditIndexNotification, EditIndexTrigger, notify_resolved_edit},
    };

    struct FakeEditTrigger {
        calls: RefCell<Vec<(PathBuf, String, String)>>,
        outcome: Result<(), LifecycleError>,
    }
    impl EditIndexTrigger for FakeEditTrigger {
        fn notify_file_changed(
            &self,
            edit: EditIndexNotification<'_>,
        ) -> Result<(), LifecycleError> {
            self.calls.borrow_mut().push((
                edit.repo_root.to_owned(),
                edit.repo_relative_path.to_owned(),
                edit.project_id.to_owned(),
            ));
            self.outcome
        }
    }

    let edit = EditIndexNotification {
        repo_root: Path::new("/example/repository"),
        repo_relative_path: "docs/example.md",
        project_id: "project-example",
    };
    for outcome in [Ok(()), Err(LifecycleError::Unavailable)] {
        let trigger = FakeEditTrigger {
            calls: RefCell::new(Vec::new()),
            outcome,
        };
        let response = serde_json::json!({"status": "success", "context": "unchanged"});
        let (output, diagnostic) = notify_resolved_edit(response.clone(), &trigger, edit);
        assert_eq!(output, response);
        assert_eq!(diagnostic, outcome);
        assert_eq!(
            trigger.calls.borrow().as_slice(),
            &[(
                PathBuf::from("/example/repository"),
                "docs/example.md".to_owned(),
                "project-example".to_owned(),
            )]
        );
    }
}

#[test]
fn neutral_observation_returns_empty_response() {
    use gobby_workflows::event::{HookEventType, HookResponse};
    use serde_json::json;

    use super::misc::neutral_observation_response;

    let cases = [
        (
            HookEventType::InstructionsLoaded,
            json!({"_platform_session_id": "session-example"}),
            "INSTRUCTIONS_LOADED",
            Some("session-example"),
        ),
        (
            HookEventType::ConfigChange,
            json!({}),
            "CONFIG_CHANGE",
            None,
        ),
        (
            HookEventType::InstructionsLoaded,
            json!({"_platform_session_id": ""}),
            "INSTRUCTIONS_LOADED",
            None,
        ),
    ];
    for (event_type, metadata, expected_name, expected_session) in cases {
        let metadata = metadata.as_object().unwrap();
        let (name, session, response) = neutral_observation_response(event_type, metadata);
        assert_eq!(name, expected_name);
        assert_eq!(session, expected_session);
        assert_eq!(response, HookResponse::default());
        assert!(response.context_parts.is_empty());
    }
}
