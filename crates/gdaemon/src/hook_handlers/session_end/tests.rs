use std::sync::Mutex;

use gobby_workflows::event::HookDecision;
use serde_json::{Value, json};

use super::SessionEndStatus::*;
use super::SessionEndStep::*;
use super::*;
use crate::hook_handlers::test_support::event;

const SEAT: Uuid = Uuid::from_u128(11);
const PANE: Uuid = Uuid::from_u128(12);

#[derive(Clone, Debug, Eq, PartialEq)]
enum Call {
    Effect(String),
    WriteStatus(SessionEndStatus, bool),
    AttestedTurns,
    WorkflowCleanupAvailable,
    LiveTerminal,
}

fn step(effect: SessionEndStep<'_>) -> Call {
    Call::Effect(format!("{effect:?}"))
}

fn failure() -> HandlerError {
    HandlerError::Handler {
        message: "synthetic SessionEnd owner failure".into(),
    }
}

#[derive(Default)]
struct RecordingPorts {
    bound: Option<SessionEndBinding>,
    terminal: Option<SessionEndTerminal>,
    workflow_cleanup: bool,
    /// What the status write finds; `None` answers `Unchanged`.
    written: Option<SessionEndWrite>,
    fail: Option<Call>,
    calls: Mutex<Vec<Call>>,
}

impl RecordingPorts {
    fn owned() -> Self {
        Self {
            bound: Some(SessionEndBinding {
                session_id: SEAT,
                source: SessionSource::Claude,
                session_type: "terminal".into(),
                previous_status: Some("active".into()),
                native_child: false,
                live_cli: false,
                hub_local: true,
                spawned: false,
                has_admitted_run: false,
            }),
            workflow_cleanup: true,
            ..Self::default()
        }
    }

    fn seat(&mut self) -> &mut SessionEndBinding {
        self.bound.as_mut().expect("owned fixture")
    }

    fn record(&self, call: Call) -> Result<(), HandlerError> {
        let failed = self.fail.as_ref() == Some(&call);
        self.calls.lock().expect("recording fixture").push(call);
        if failed { Err(failure()) } else { Ok(()) }
    }

    fn trace(&self) -> Vec<Call> {
        self.calls.lock().expect("recording fixture").clone()
    }
}

impl SessionEndPorts for RecordingPorts {
    fn binding(&self) -> Option<&SessionEndBinding> {
        self.bound.as_ref()
    }

    fn apply<'a>(&'a self, effect: SessionEndStep<'a>) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async move { self.record(step(effect)) })
    }

    fn write_status(
        &self,
        status: SessionEndStatus,
        spawned_clear: bool,
    ) -> BoxFut<'_, Result<SessionEndWrite, HandlerError>> {
        Box::pin(async move {
            self.record(Call::WriteStatus(status, spawned_clear))?;
            Ok(self.written.unwrap_or(SessionEndWrite::Unchanged))
        })
    }

    fn attested_turns(&self) -> BoxFut<'_, Result<u32, HandlerError>> {
        Box::pin(async move {
            self.record(Call::AttestedTurns)?;
            Ok(5)
        })
    }

    fn workflow_cleanup_available(&self) -> Result<bool, HandlerError> {
        self.record(Call::WorkflowCleanupAvailable)?;
        Ok(self.workflow_cleanup)
    }

    fn live_terminal(&self) -> BoxFut<'_, Result<Option<SessionEndTerminal>, HandlerError>> {
        Box::pin(async move {
            self.record(Call::LiveTerminal)?;
            Ok(self.terminal)
        })
    }
}

fn delivery(reason: Value) -> HookEvent {
    let mut hook = event(HookEventType::SessionEnd);
    if !reason.is_null() {
        hook.data.insert("reason".into(), reason);
    }
    hook
}

fn allow() -> HookResponse {
    HookResponse {
        decision: HookDecision::Allow,
        ..HookResponse::default()
    }
}

macro_rules! assert_allow {
    ($label:expr, $hook:expr, $ports:expr, $calls:expr $(,)?) => {
        check_allow($label, $hook, $ports, $calls)
    };
}

async fn check_allow(label: &str, mut hook: HookEvent, ports: &RecordingPorts, calls: &[Call]) {
    let metadata = hook.metadata.clone();
    let data = hook.data.clone();
    let external_id = hook.session_id.clone();
    assert_eq!(session_end(&mut hook, ports).await, Ok(allow()), "{label}");
    assert_eq!(ports.trace(), calls, "{label}");
    assert_eq!(hook.metadata, metadata, "{label}");
    assert_eq!(hook.data, data, "{label}");
    assert_eq!(hook.session_id, external_id, "{label}");
}

fn ordinary_terminal() -> Vec<Call> {
    vec![
        step(MarkRecentlyHandled),
        Call::WriteStatus(Expired, false),
        step(EnqueueAutoLink { cwd: None }),
        step(UnbindEpicWorkspace),
        Call::WorkflowCleanupAvailable,
        step(DeleteStepInstances),
        step(UnregisterProcessor),
        step(ReleasePlanningLocks),
        Call::LiveTerminal,
    ]
}

fn ordinary_nonterminal(status: SessionEndStatus) -> Vec<Call> {
    vec![
        step(MarkRecentlyHandled),
        Call::WriteStatus(status, false),
        step(EnqueueAutoLink { cwd: None }),
        step(UnregisterProcessor),
        step(ReleasePlanningLocks),
    ]
}

#[tokio::test]
async fn session_end_acknowledges_an_unbound_exit() {
    let mut unverified = delivery(json!("exit"));
    unverified
        .metadata
        .insert("_platform_session_id".into(), json!(SEAT));
    assert_allow!(
        "unbound exit with a payload hint",
        unverified,
        &RecordingPorts::default(),
        &[],
    )
    .await;
}

#[tokio::test]
async fn session_end_suppresses_native_children_live_clis_and_wrong_sources() {
    for (label, native_child, live_cli, source) in [
        ("native child", true, false, SessionSource::Claude),
        ("verified live CLI", false, true, SessionSource::Claude),
        ("different provider", false, false, SessionSource::Codex),
    ] {
        let mut ports = RecordingPorts::owned();
        ports.seat().native_child = native_child;
        ports.seat().live_cli = live_cli;
        ports.seat().source = source;
        assert_allow!(label, delivery(json!("clear")), &ports, &[]).await;
    }
}

#[tokio::test]
async fn session_end_classifies_compact_idle_resume_and_unknown_reasons() {
    for (reason, session_type, prior, status) in [
        (json!("compact"), "terminal", "active", AwaitingHandoff),
        (json!("idle"), "web_chat", "active", Idle),
        (json!("idle"), "web_chat", "paused", Paused),
        (json!("idle"), "web_chat", "interrupted", Interrupted),
        (json!("idle"), "terminal", "active", Expired),
        (json!("resume"), "terminal", "active", Expired),
        (json!("other"), "terminal", "active", Expired),
        (json!("unknown"), "terminal", "active", Expired),
        (json!(42), "terminal", "active", Expired),
        (Value::Null, "terminal", "active", Expired),
    ] {
        let mut ports = RecordingPorts::owned();
        ports.seat().session_type = session_type.into();
        ports.seat().previous_status = Some(prior.into());
        let calls = if status == Expired {
            ordinary_terminal()
        } else {
            ordinary_nonterminal(status)
        };
        assert_allow!(
            &format!("{session_type} {prior} {reason}"),
            delivery(reason),
            &ports,
            &calls,
        )
        .await;
    }
}

#[tokio::test]
async fn session_end_operator_clear_resets_identity_before_autolink() {
    let ports = RecordingPorts::owned();
    let mut calls = ordinary_terminal();
    calls.insert(1, step(ResetOperatorIdentity));
    assert_allow!("operator clear", delivery(json!("clear")), &ports, &calls).await;
}

#[tokio::test]
async fn session_end_spawned_clear_cancels_without_successor_or_duplicate_termination() {
    let mut ports = RecordingPorts::owned();
    ports.seat().spawned = true;
    ports.seat().has_admitted_run = true;
    ports.seat().previous_status = Some("awaiting_handoff".into());
    let calls = [
        step(MarkRecentlyHandled),
        step(CancelSpawnedClear),
        Call::WriteStatus(Expired, true),
        step(EnqueueAutoLink { cwd: None }),
        Call::WorkflowCleanupAvailable,
        step(DeleteStepInstances),
        step(UnregisterProcessor),
        step(ReleasePlanningLocks),
    ];
    assert_allow!("spawned clear", delivery(json!("clear")), &ports, &calls).await;
}

#[tokio::test]
async fn session_end_settles_graceful_owner_jobs_and_leaves_other_ends_alone() {
    for reason in ["exit", "logout", "prompt_input_exit", "  ShUtDown  "] {
        let ports = RecordingPorts::owned();
        let mut calls = ordinary_terminal();
        calls.insert(1, step(SettleGracefulOwner));
        assert_allow!(reason, delivery(json!(reason)), &ports, &calls).await;
    }
    for reason in ["other", "resume"] {
        assert_allow!(
            reason,
            delivery(json!(reason)),
            &RecordingPorts::owned(),
            &ordinary_terminal(),
        )
        .await;
    }
    assert_allow!(
        "compact",
        delivery(json!("compact")),
        &RecordingPorts::owned(),
        &ordinary_nonterminal(AwaitingHandoff),
    )
    .await;
}

#[tokio::test]
async fn session_end_managed_completion_reads_attested_turns_only_for_remote_runs() {
    for (label, hub_local, fail, turns) in [
        ("local run", true, None, None),
        ("remote run", false, None, Some(5)),
        (
            "remote generation unavailable",
            false,
            Some(Call::AttestedTurns),
            Some(0),
        ),
    ] {
        let mut ports = RecordingPorts::owned();
        ports.seat().hub_local = hub_local;
        ports.seat().has_admitted_run = true;
        ports.fail = fail;
        let mut calls = ordinary_terminal();
        let complete = step(CompleteAdmittedRun {
            attested_turns: turns,
        });
        calls.insert(3, complete);
        if !hub_local {
            calls.insert(3, Call::AttestedTurns);
        }
        assert_allow!(label, delivery(json!("other")), &ports, &calls).await;
    }
}

#[tokio::test]
async fn session_end_preserves_awaiting_predecessors_and_skips_nonterminal_managed_cleanup() {
    let mut ports = RecordingPorts::owned();
    ports.seat().previous_status = Some("awaiting_handoff".into());
    ports.written = Some(SessionEndWrite::AwaitingHandoff);
    assert_allow!(
        "awaiting successor",
        delivery(json!("resume")),
        &ports,
        &ordinary_terminal(),
    )
    .await;

    let mut ports = RecordingPorts::owned();
    ports.seat().has_admitted_run = true;
    assert_allow!(
        "managed compact",
        delivery(json!("compact")),
        &ports,
        &ordinary_nonterminal(AwaitingHandoff),
    )
    .await;
    let mut ports = RecordingPorts::owned();
    ports.seat().has_admitted_run = true;
    ports.seat().session_type = "web_chat".into();
    assert_allow!(
        "managed idle chat",
        delivery(json!("idle")),
        &ports,
        &ordinary_nonterminal(Idle),
    )
    .await;

    let mut ports = RecordingPorts::owned();
    ports.workflow_cleanup = false;
    let mut calls = ordinary_terminal();
    calls.retain(|call| *call != step(DeleteStepInstances));
    assert_allow!(
        "workflow cleanup unavailable",
        delivery(json!("other")),
        &ports,
        &calls,
    )
    .await;
}

#[tokio::test]
async fn session_end_releases_only_reusable_gobby_panes_and_marks_other_rows_exited() {
    for (owned_by_gobby, has_agent_run, action) in [
        (true, false, ReleaseTerminal { terminal_id: PANE }),
        (true, true, MarkTerminalExited { terminal_id: PANE }),
        (false, false, MarkTerminalExited { terminal_id: PANE }),
        (false, true, MarkTerminalExited { terminal_id: PANE }),
    ] {
        let mut ports = RecordingPorts::owned();
        ports.terminal = Some(SessionEndTerminal {
            id: PANE,
            owned_by_gobby,
            has_agent_run,
        });
        let mut calls = ordinary_terminal();
        calls.push(step(action));
        assert_allow!(
            "terminal CAS action",
            delivery(json!("other")),
            &ports,
            &calls,
        )
        .await;
    }
    assert_allow!(
        "terminal row absent",
        delivery(json!("other")),
        &RecordingPorts::owned(),
        &ordinary_terminal(),
    )
    .await;
}

#[tokio::test]
async fn session_end_orders_all_graceful_exit_effects_and_preserves_the_response() {
    let mut ports = RecordingPorts::owned();
    ports.seat().has_admitted_run = true;
    ports.seat().hub_local = false;
    ports.terminal = Some(SessionEndTerminal {
        id: PANE,
        owned_by_gobby: true,
        has_agent_run: true,
    });
    let mut hook = delivery(json!("exit"));
    hook.data.insert("cwd".into(), json!("/recorded/checkout"));
    let calls = [
        step(MarkRecentlyHandled),
        step(SettleGracefulOwner),
        Call::WriteStatus(Expired, false),
        step(EnqueueAutoLink {
            cwd: Some("/recorded/checkout"),
        }),
        Call::AttestedTurns,
        step(CompleteAdmittedRun {
            attested_turns: Some(5),
        }),
        step(UnbindEpicWorkspace),
        Call::WorkflowCleanupAvailable,
        step(DeleteStepInstances),
        step(UnregisterProcessor),
        step(ReleasePlanningLocks),
        Call::LiveTerminal,
        step(MarkTerminalExited { terminal_id: PANE }),
    ];
    assert_allow!("full graceful exit", hook, &ports, &calls).await;
}

#[tokio::test]
async fn session_end_lets_the_status_write_decide_the_later_effects() {
    let run = step(CompleteAdmittedRun {
        attested_turns: None,
    });
    let mut whole = ordinary_terminal();
    whole.insert(3, run);
    let link = step(EnqueueAutoLink { cwd: None });
    let unlinked: Vec<Call> = (whole.iter().filter(|call| **call != link).cloned()).collect();
    let mut summarized = whole.clone();
    summarized.push(step(DispatchSummary));
    let outside = vec![
        step(MarkRecentlyHandled),
        Call::WriteStatus(Expired, false),
        step(UnregisterProcessor),
    ];
    let stopped = outside.clone();
    for (written, calls) in [
        (SessionEndWrite::Applied { expired: true }, summarized),
        (SessionEndWrite::Applied { expired: false }, whole.clone()),
        (SessionEndWrite::Unchanged, whole.clone()),
        (SessionEndWrite::AwaitingHandoff, whole),
        (SessionEndWrite::AlreadyTerminal, unlinked.clone()),
        (SessionEndWrite::NotFoundInScope, outside),
    ] {
        let mut ports = RecordingPorts::owned();
        ports.seat().has_admitted_run = true;
        ports.written = Some(written);
        let label = format!("{written:?}");
        assert_allow!(&label, delivery(json!("other")), &ports, &calls).await;
    }

    let mut ports = RecordingPorts::owned();
    ports.seat().has_admitted_run = true;
    ports.written = Some(SessionEndWrite::Applied { expired: true });
    ports.fail = Some(Call::WriteStatus(Expired, false));
    assert_allow!("failed write", delivery(json!("other")), &ports, &unlinked).await;

    let mut ports = RecordingPorts::owned();
    ports.seat().has_admitted_run = true;
    ports.written = Some(SessionEndWrite::TimedOut);
    let refused = session_end(&mut delivery(json!("other")), &ports).await;
    assert!(refused.is_err(), "a write that timed out ended the session");
    assert_eq!(ports.trace(), stopped);
}

#[tokio::test]
async fn session_end_continues_after_best_effort_errors_and_stops_after_clear_errors() {
    let mut expected = ordinary_terminal();
    expected.insert(1, step(SettleGracefulOwner));
    expected.insert(
        4,
        step(CompleteAdmittedRun {
            attested_turns: None,
        }),
    );
    expected.push(step(ReleaseTerminal { terminal_id: PANE }));
    for (index, effect) in expected.iter().enumerate() {
        let mut ports = RecordingPorts::owned();
        ports.seat().has_admitted_run = true;
        ports.terminal = Some(SessionEndTerminal {
            id: PANE,
            owned_by_gobby: true,
            has_agent_run: false,
        });
        ports.fail = Some(effect.clone());
        if index == 0 || *effect == Call::WorkflowCleanupAvailable {
            assert_eq!(
                session_end(&mut delivery(json!("exit")), &ports).await,
                Err(failure())
            );
            // The processor is unregistered before the error returns.
            let mut stopped = expected[..=index].to_vec();
            stopped.push(step(UnregisterProcessor));
            assert_eq!(ports.trace(), stopped);
        } else {
            let mut calls = expected.clone();
            if *effect == Call::LiveTerminal {
                calls.pop();
            } else if *effect == Call::WriteStatus(Expired, false) {
                // Nobody won the end, so nothing links its commits.
                calls.remove(index + 1);
            }
            assert_allow!(
                &format!("best-effort failure {effect:?}"),
                delivery(json!("exit")),
                &ports,
                &calls,
            )
            .await;
        }
    }
    for (spawned, effect) in [(false, ResetOperatorIdentity), (true, CancelSpawnedClear)] {
        let mut ports = RecordingPorts::owned();
        ports.seat().spawned = spawned;
        ports.seat().has_admitted_run = spawned;
        ports.fail = Some(step(effect));
        assert_eq!(
            session_end(&mut delivery(json!("clear")), &ports).await,
            Err(failure())
        );
        assert_eq!(
            ports.trace(),
            [
                step(MarkRecentlyHandled),
                step(effect),
                step(UnregisterProcessor)
            ]
        );
    }
}

fn recorded_delivery(payload: &Value) -> HookEvent {
    let mut hook = delivery(Value::Null);
    hook.data = payload.as_object().expect("recorded payload").clone();
    hook.session_id = payload["session_id"]
        .as_str()
        .expect("recorded external id")
        .into();
    hook
}

#[tokio::test]
async fn session_end_replays_the_recorded_admitted_bodies() {
    let files = [
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/contracts/pipeline/cases/handlers.json"
        )),
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/contracts/pipeline/cases/failures.json"
        )),
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/contracts/pipeline/cases/edge.json"
        )),
    ];
    let mut replayed = Vec::new();
    for file in files {
        let corpus: Value = serde_json::from_str(file).expect("recorded corpus");
        for row in corpus["cases"].as_array().expect("recorded cases") {
            let label = row["id"].as_str().expect("recorded case label");
            let failure_site = row["failing_collaborator"].as_str();
            let payload = if row["event_type"] == "session_end" {
                &row["payload"]
            } else if let Some(setup) = row["setup"]
                .as_array()
                .and_then(|steps| steps.iter().find(|step| step["hook_type"] == "session-end"))
            {
                &setup["payload"]
            } else {
                continue;
            };
            if failure_site == Some("get_machine_id") {
                let calls = row["expect"]["collaborator_calls"]
                    .as_array()
                    .expect("recorded trace");
                assert_eq!(calls.len(), 1, "ingress failed before invoking the body");
                assert_eq!(calls[0]["collaborator"], "get_machine_id");
                continue;
            }

            let mut ports = RecordingPorts::owned();
            let auto_link = step(EnqueueAutoLink {
                cwd: payload["cwd"].as_str(),
            });
            let mut calls = ordinary_terminal();
            calls[2] = auto_link.clone();
            calls.insert(1, step(SettleGracefulOwner));
            replayed.push(label.to_owned());
            ports.fail = match failure_site {
                Some("workflow_handler") => Some(Call::WorkflowCleanupAvailable),
                Some("task_manager") => Some(step(ReleasePlanningLocks)),
                Some("session_end_auto_link_worker") => Some(auto_link),
                Some("terminal_manager") => Some(Call::LiveTerminal),
                None => None,
                other => panic!("unmapped SessionEnd collaborator: {other:?}"),
            };

            let mut hook = recorded_delivery(payload);
            if failure_site == Some("workflow_handler") {
                let expected_reason = row["expect"]["response"]["reason"]
                    .as_str()
                    .expect("handler failure");
                assert!(expected_reason.starts_with("Handler error: workflow_handler.rule_engine"));
                assert_eq!(
                    session_end(&mut hook, &ports).await,
                    Err(failure()),
                    "{label}"
                );
                let failure_index = calls
                    .iter()
                    .position(|call| *call == Call::WorkflowCleanupAvailable)
                    .expect("workflow guard");
                let mut stopped = calls[..=failure_index].to_vec();
                stopped.push(step(UnregisterProcessor));
                assert_eq!(ports.trace(), stopped, "{label}");
            } else {
                assert_allow!(label, hook, &ports, &calls).await;
            }
        }
    }
    assert_eq!(
        replayed,
        [
            "claude-session-end",
            "failing-workflow-handler",
            "failing-task-manager",
            "failing-session-end-auto-link-worker",
            "failing-terminal-manager",
            "claude-session-start-system-message",
        ]
    );

    let drain: Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/contracts/v3/hooks_session_end_lock_label.json"
    )))
    .expect("drain record");
    let payload = &drain["request"]["body"]["input_data"];
    let mut ports = RecordingPorts::owned();
    ports.seat().has_admitted_run = true;
    let mut calls = ordinary_terminal();
    calls[2] = step(EnqueueAutoLink {
        cwd: payload["cwd"].as_str(),
    });
    calls.insert(
        3,
        step(CompleteAdmittedRun {
            attested_turns: None,
        }),
    );
    assert_allow!(
        "hooks_session_end_lock_label",
        recorded_delivery(payload),
        &ports,
        &calls,
    )
    .await;
}
