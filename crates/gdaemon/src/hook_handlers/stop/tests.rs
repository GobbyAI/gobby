use std::sync::Mutex;

use gobby_workflows::event::{HookEventType, SessionSource};
use serde_json::{Value, json};

use super::*;
use crate::hook_handlers::test_support::event;

const SESSION: Uuid = Uuid::from_u128(1);
const GENERATION: i64 = 7;
const TURN_TIME: DateTime<Utc> = DateTime::UNIX_EPOCH;
const RESUME_PROMPT: &str = "The previous turn stopped because of a temporary provider API error. Continue the interrupted work.";

#[derive(Debug, PartialEq)]
enum Call {
    MirrorTargets,
    Complete(Option<String>),
    SuppressStatus,
    End(TurnDisposition, TurnEvidence),
    Submit(DateTime<Utc>),
    CloseWait(WaitResolution),
    Retire,
    Handoff(HookEventType),
    Echo,
    BlockComposer,
    Record(String, String, bool, u64, TurnEvidence),
    Schedule(RecoveryAttempt, Duration),
    Current,
    Wake(RecoveryAttempt, String, String),
    BlockRecovery(RecoveryAttempt),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FailedOperation {
    Mirror,
    End,
    Retire,
    Handoff,
    Record,
    Schedule,
    Wake,
}

struct RecordingPorts {
    calls: Mutex<Vec<Call>>,
    session: Option<Uuid>,
    lifecycle: bool,
    shutdown: bool,
    targets: MirrorTargets,
    queued_at: Option<DateTime<Utc>>,
    debug_echo: bool,
    failure: Option<FailedOperation>,
    transition: FailureTransition,
    current: Option<FailureState>,
    wake: WakeOutcome,
}

impl Default for RecordingPorts {
    fn default() -> Self {
        Self {
            calls: Mutex::default(),
            session: Some(SESSION),
            lifecycle: true,
            shutdown: false,
            targets: MirrorTargets::default(),
            queued_at: None,
            debug_echo: false,
            failure: None,
            transition: FailureTransition {
                applied: true,
                failure: Some(failure_state(1)),
            },
            current: Some(failure_state(1)),
            wake: WakeOutcome::Delivered,
        }
    }
}

impl RecordingPorts {
    fn record(&self, call: Call) {
        self.calls.lock().unwrap().push(call);
    }

    fn check_session(&self, session: Uuid) {
        assert_eq!(self.session, Some(session), "use the admitted session only");
    }

    fn effect<T: Send + 'static>(
        &self,
        operation: FailedOperation,
        value: T,
    ) -> BoxFut<'_, anyhow::Result<T>> {
        let failed = self.failure == Some(operation);
        Box::pin(async move {
            anyhow::ensure!(!failed, "synthetic host failure");
            Ok(value)
        })
    }
}

impl StopPorts for RecordingPorts {
    fn admitted_session(&self) -> Option<Uuid> {
        self.session
    }

    fn has_turn_lifecycle(&self) -> bool {
        self.lifecycle
    }

    fn suppress_stop_status(&self, session: Uuid) -> bool {
        self.check_session(session);
        self.record(Call::SuppressStatus);
        self.shutdown
    }

    fn mirror_targets(&self, session: Uuid) -> MirrorTargets {
        self.check_session(session);
        self.record(Call::MirrorTargets);
        self.targets
    }

    fn apply_stop_debug_echo(&self, response: &mut HookResponse) {
        self.record(Call::Echo);
        if self.debug_echo {
            response.system_message = Some("synthetic debug echo".into());
        }
    }

    fn complete_turn<'a>(
        &'a self,
        session: Uuid,
        expected: Option<&'a str>,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        self.check_session(session);
        self.record(Call::Complete(expected.map(str::to_owned)));
        self.effect(FailedOperation::Mirror, ())
    }

    fn end_turn(
        &self,
        session: Uuid,
        disposition: TurnDisposition,
        evidence: TurnEvidence,
    ) -> BoxFut<'_, anyhow::Result<EndTurn>> {
        self.check_session(session);
        self.record(Call::End(disposition, evidence));
        self.effect(
            FailedOperation::End,
            EndTurn {
                queued_prompt_started_at: self.queued_at,
            },
        )
    }

    fn record_queued_submit(
        &self,
        session: Uuid,
        started_at: DateTime<Utc>,
    ) -> BoxFut<'_, anyhow::Result<()>> {
        self.check_session(session);
        self.record(Call::Submit(started_at));
        Box::pin(async { Ok(()) })
    }

    fn close_composer_wait(
        &self,
        session: Uuid,
        resolution: WaitResolution,
    ) -> BoxFut<'_, anyhow::Result<()>> {
        self.check_session(session);
        self.record(Call::CloseWait(resolution));
        Box::pin(async { Ok(()) })
    }

    fn retire_hook_effects(&self, session: Uuid) -> BoxFut<'_, anyhow::Result<()>> {
        self.check_session(session);
        self.record(Call::Retire);
        self.effect(FailedOperation::Retire, ())
    }

    fn schedule_staged_handoff<'a>(
        &'a self,
        session: Uuid,
        event: &'a HookEvent,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        self.check_session(session);
        self.record(Call::Handoff(event.event_type));
        self.effect(FailedOperation::Handoff, ())
    }

    fn block_composer(&self, session: Uuid) -> BoxFut<'_, anyhow::Result<()>> {
        self.check_session(session);
        self.record(Call::BlockComposer);
        Box::pin(async { Ok(()) })
    }

    fn record_provider_failure<'a>(
        &'a self,
        session: Uuid,
        failure: ProviderFailure<'a>,
        evidence: TurnEvidence,
    ) -> BoxFut<'a, anyhow::Result<FailureTransition>> {
        self.check_session(session);
        self.record(Call::Record(
            failure.error_type.into(),
            failure.message.into(),
            failure.retryable,
            failure.max_resumes,
            evidence,
        ));
        self.effect(FailedOperation::Record, self.transition.clone())
    }

    fn schedule_recovery(
        &self,
        attempt: RecoveryAttempt,
        delay: Duration,
    ) -> BoxFut<'_, anyhow::Result<()>> {
        self.check_session(attempt.session);
        self.record(Call::Schedule(attempt, delay));
        self.effect(FailedOperation::Schedule, ())
    }

    fn current_provider_failure(
        &self,
        session: Uuid,
    ) -> BoxFut<'_, anyhow::Result<Option<FailureState>>> {
        self.check_session(session);
        self.record(Call::Current);
        let current = self.current.clone();
        Box::pin(async move { Ok(current) })
    }

    fn wake_provider_recovery<'a>(
        &'a self,
        attempt: RecoveryAttempt,
        error_type: &'a str,
        prompt: &'a str,
    ) -> BoxFut<'a, anyhow::Result<WakeOutcome>> {
        self.check_session(attempt.session);
        self.record(Call::Wake(attempt, error_type.into(), prompt.into()));
        self.effect(FailedOperation::Wake, self.wake)
    }

    fn block_provider_failure(&self, attempt: RecoveryAttempt) -> BoxFut<'_, anyhow::Result<()>> {
        self.check_session(attempt.session);
        self.record(Call::BlockRecovery(attempt));
        Box::pin(async { Ok(()) })
    }
}

fn attempt(attempts: u64) -> RecoveryAttempt {
    RecoveryAttempt {
        session: SESSION,
        generation: GENERATION,
        attempts,
    }
}

fn failure_state(attempts: u64) -> FailureState {
    FailureState {
        generation: GENERATION,
        attempts,
        terminal: true,
        error_type: "overloaded_error".into(),
    }
}

fn stop_event(disposition: TurnDisposition) -> HookEvent {
    let mut event = event(HookEventType::Stop);
    event.lifecycle.turn_disposition = disposition;
    event
        .data
        .insert("last_assistant_message".into(), json!("Done."));
    event.data.insert("stop_hook_active".into(), json!(false));
    event
}

fn interrupt_event() -> HookEvent {
    let mut event = event(HookEventType::Interrupt);
    event.source = SessionSource::Codex;
    event.lifecycle.provider_turn_key = Some("019a8c2e-turn-0002".into());
    event
}

fn failure_event(error: &str) -> HookEvent {
    let mut event = event(HookEventType::StopFailure);
    event.data.insert("error".into(), json!(error));
    event
}

fn evidence(source: SessionSource, key: Option<&str>) -> TurnEvidence {
    TurnEvidence {
        source: source.as_str().into(),
        generation: None,
        provider_turn_key: key.map(str::to_owned),
        request_id: None,
        cursor: None,
        event_time: TURN_TIME,
    }
}

fn end(disposition: TurnDisposition) -> Call {
    Call::End(disposition, evidence(SessionSource::Claude, None))
}

fn interrupted() -> Call {
    Call::End(
        TurnDisposition::UserInterrupted,
        evidence(SessionSource::Codex, Some("019a8c2e-turn-0002")),
    )
}

fn record(error: &str, message: &str, retryable: bool) -> Call {
    Call::Record(
        error.into(),
        message.into(),
        retryable,
        3,
        evidence(SessionSource::Claude, None),
    )
}

fn overload() -> Call {
    record("overloaded_error", "overloaded_error", true)
}

fn handoff() -> Call {
    Call::Handoff(HookEventType::Stop)
}

fn completion() -> Call {
    Call::Complete(Some("Done.".into()))
}

fn wake() -> Call {
    Call::Wake(attempt(1), "overloaded_error".into(), RESUME_PROMPT.into())
}

async fn expect_delivery(
    mut event: HookEvent,
    ports: RecordingPorts,
    expected: &[Call],
    response: HookResponse,
) {
    let result = match event.event_type {
        HookEventType::Stop => stop(&mut event, &ports).await,
        HookEventType::Interrupt => interrupt(&mut event, &ports).await,
        HookEventType::StopFailure => stop_failure(&mut event, &ports).await,
        kind => panic!("unexpected event {kind:?}"),
    };
    let actual = result.expect("native handler must answer this delivery");
    assert_eq!(actual, response);
    assert!(actual.context_parts.is_empty());
    assert_eq!(ports.calls.lock().unwrap().as_slice(), expected);
}

macro_rules! delivery_case {
    ($name:ident, $event:expr, $ports:expr, [$($call:expr),* $(,)?]) => {
        #[tokio::test]
        async fn $name() {
            expect_delivery($event, $ports, &[$($call),*], HookResponse::default()).await;
        }
    };
}

delivery_case!(
    recorded_stop_orders_completion_and_host_effects,
    stop_event(TurnDisposition::Completed),
    RecordingPorts {
        targets: MirrorTargets {
            telegram: true,
            voice: true
        },
        queued_at: Some(TURN_TIME),
        ..Default::default()
    },
    [
        Call::MirrorTargets,
        completion(),
        Call::SuppressStatus,
        end(TurnDisposition::Completed),
        Call::Submit(TURN_TIME),
        Call::CloseWait(WaitResolution::Resumed),
        Call::Retire,
        handoff(),
        Call::Echo
    ]
);

delivery_case!(
    stop_ignores_a_process_bound_subagent,
    {
        let mut event = stop_event(TurnDisposition::Completed);
        event
            .metadata
            .insert("_native_subagent_binding".into(), json!(true));
        event
    },
    RecordingPorts::default(),
    []
);

delivery_case!(
    stop_unbound_skips_all_session_effects,
    stop_event(TurnDisposition::Completed),
    RecordingPorts {
        session: None,
        ..Default::default()
    },
    [Call::Echo]
);

delivery_case!(
    unknown_stop_disposition_skips_lifecycle,
    stop_event(TurnDisposition::Unknown),
    RecordingPorts::default(),
    [Call::Retire, handoff(), Call::Echo]
);

delivery_case!(
    ordinary_non_user_stop_closes_wait_as_ambiguous,
    stop_event(TurnDisposition::EndedNonUser),
    RecordingPorts::default(),
    [
        Call::SuppressStatus,
        end(TurnDisposition::EndedNonUser),
        Call::CloseWait(WaitResolution::Ambiguous),
        Call::Retire,
        handoff(),
        Call::Echo
    ]
);

delivery_case!(
    stop_during_shutdown_keeps_non_lifecycle_effects,
    stop_event(TurnDisposition::Completed),
    RecordingPorts {
        shutdown: true,
        ..Default::default()
    },
    [
        Call::MirrorTargets,
        Call::SuppressStatus,
        Call::Retire,
        handoff(),
        Call::Echo
    ]
);

delivery_case!(
    stop_with_no_memory_target_does_not_mirror,
    stop_event(TurnDisposition::Completed),
    RecordingPorts::default(),
    [
        Call::MirrorTargets,
        Call::SuppressStatus,
        end(TurnDisposition::Completed),
        Call::CloseWait(WaitResolution::Resumed),
        Call::Retire,
        handoff(),
        Call::Echo
    ]
);

delivery_case!(
    stop_mirrors_a_telegram_attachment,
    stop_event(TurnDisposition::Completed),
    RecordingPorts {
        targets: MirrorTargets {
            telegram: true,
            voice: false
        },
        shutdown: true,
        ..Default::default()
    },
    [
        Call::MirrorTargets,
        completion(),
        Call::SuppressStatus,
        Call::Retire,
        handoff(),
        Call::Echo
    ]
);

delivery_case!(
    stop_mirrors_voice_without_a_text_preview,
    {
        let mut event = stop_event(TurnDisposition::Completed);
        event
            .data
            .insert("last_assistant_message".into(), json!(42));
        event
    },
    RecordingPorts {
        targets: MirrorTargets {
            telegram: false,
            voice: true
        },
        shutdown: true,
        ..Default::default()
    },
    [
        Call::MirrorTargets,
        Call::Complete(None),
        Call::SuppressStatus,
        Call::Retire,
        handoff(),
        Call::Echo
    ]
);

delivery_case!(
    stop_continues_after_mirror_failure,
    stop_event(TurnDisposition::Completed),
    RecordingPorts {
        targets: MirrorTargets {
            telegram: true,
            voice: false
        },
        shutdown: true,
        failure: Some(FailedOperation::Mirror),
        ..Default::default()
    },
    [
        Call::MirrorTargets,
        completion(),
        Call::SuppressStatus,
        Call::Retire,
        handoff(),
        Call::Echo
    ]
);

delivery_case!(
    stop_continues_after_receipt_retirement_failure,
    stop_event(TurnDisposition::Unknown),
    RecordingPorts {
        failure: Some(FailedOperation::Retire),
        ..Default::default()
    },
    [Call::Retire, handoff(), Call::Echo]
);

delivery_case!(
    stop_continues_after_staged_handoff_failure,
    stop_event(TurnDisposition::Unknown),
    RecordingPorts {
        failure: Some(FailedOperation::Handoff),
        ..Default::default()
    },
    [Call::Retire, handoff(), Call::Echo]
);

#[tokio::test]
async fn stop_applies_configured_debug_echo_after_host_effects() {
    expect_delivery(
        stop_event(TurnDisposition::Unknown),
        RecordingPorts {
            debug_echo: true,
            ..Default::default()
        },
        &[Call::Retire, handoff(), Call::Echo],
        HookResponse {
            system_message: Some("synthetic debug echo".into()),
            ..Default::default()
        },
    )
    .await;
}

delivery_case!(
    recorded_interrupt_ends_the_codex_turn_and_abandons_wait,
    interrupt_event(),
    RecordingPorts::default(),
    [interrupted(), Call::CloseWait(WaitResolution::Abandoned)]
);

delivery_case!(
    interrupt_does_not_record_an_adopted_prompt,
    interrupt_event(),
    RecordingPorts {
        queued_at: Some(TURN_TIME),
        ..Default::default()
    },
    [interrupted(), Call::CloseWait(WaitResolution::Abandoned)]
);

delivery_case!(
    interrupt_unbound_does_not_trust_provider_session_metadata,
    {
        let mut event = interrupt_event();
        event
            .metadata
            .insert("_platform_session_id".into(), json!(SESSION));
        event
    },
    RecordingPorts {
        session: None,
        ..Default::default()
    },
    []
);

delivery_case!(
    interrupt_without_lifecycle_leaves_composer_untouched,
    interrupt_event(),
    RecordingPorts {
        lifecycle: false,
        ..Default::default()
    },
    []
);

delivery_case!(
    interrupt_closes_composer_wait_after_reducer_failure,
    interrupt_event(),
    RecordingPorts {
        failure: Some(FailedOperation::End),
        ..Default::default()
    },
    [interrupted(), Call::CloseWait(WaitResolution::Abandoned)]
);

delivery_case!(
    recorded_stop_failure_records_overload_before_scheduling,
    failure_event("overloaded_error"),
    RecordingPorts::default(),
    [
        overload(),
        Call::Schedule(attempt(1), Duration::from_secs(1))
    ]
);

#[tokio::test]
async fn stop_failure_normalizes_provider_error_arguments() {
    for (error, details, expected_type, expected_message, retryable) in [
        (
            "",
            json!({"code":" upstream_503 ", "message":" HTTP 503: service   unavailable "}),
            "upstream_503",
            "HTTP 503: service unavailable",
            true,
        ),
        (
            "",
            json!({"type":"server_error", "retryable":false}),
            "server_error",
            "Provider error: server error",
            false,
        ),
        (
            "authorization",
            json!({"message":"Unauthorized 401", "retryable":true}),
            "authorization",
            "Unauthorized 401",
            false,
        ),
        (
            "",
            json!({"type":"disconnect", "message":"retry explicitly", "retryable":true}),
            "disconnect",
            "retry explicitly",
            true,
        ),
        (
            "unknown",
            json!(" provider   later "),
            "unknown",
            "provider later",
            false,
        ),
        ("", Value::Null, "unknown", "", false),
    ] {
        let mut event = failure_event(error);
        if !details.is_null() {
            event.data.insert("error_details".into(), details);
        }
        expect_delivery(
            event,
            RecordingPorts {
                transition: FailureTransition::default(),
                ..Default::default()
            },
            &[record(expected_type, expected_message, retryable)],
            HookResponse::default(),
        )
        .await;
    }
}

delivery_case!(
    stop_failure_unbound_does_not_record_or_schedule,
    failure_event("overloaded_error"),
    RecordingPorts {
        session: None,
        ..Default::default()
    },
    []
);

delivery_case!(
    stop_failure_without_lifecycle_does_not_record_or_schedule,
    failure_event("overloaded_error"),
    RecordingPorts {
        lifecycle: false,
        ..Default::default()
    },
    []
);

delivery_case!(
    claude_usage_limit_blocks_composer_before_recording,
    failure_event("rate_limit"),
    RecordingPorts::default(),
    [
        Call::BlockComposer,
        record(
            "usage_limit",
            "rate_limit Automatic input stays held until a prompt is submitted in the pane or gobby-sessions release_composer is called.",
            false
        )
    ]
);

delivery_case!(
    stop_failure_does_not_schedule_after_record_error,
    failure_event("overloaded_error"),
    RecordingPorts {
        failure: Some(FailedOperation::Record),
        ..Default::default()
    },
    [overload()]
);

delivery_case!(
    stop_failure_does_not_schedule_an_unapplied_transition,
    failure_event("overloaded_error"),
    RecordingPorts {
        transition: FailureTransition {
            applied: false,
            failure: Some(failure_state(1))
        },
        ..Default::default()
    },
    [overload()]
);

delivery_case!(
    stop_failure_does_not_schedule_without_a_failure_record,
    failure_event("overloaded_error"),
    RecordingPorts {
        transition: FailureTransition {
            applied: true,
            failure: None
        },
        ..Default::default()
    },
    [overload()]
);

delivery_case!(
    stop_failure_does_not_schedule_nonretryable_failure,
    failure_event("invalid_request"),
    RecordingPorts::default(),
    [record("invalid_request", "invalid_request", false)]
);

delivery_case!(
    stop_failure_exhausted_attempts_do_not_schedule_recovery,
    failure_event("overloaded_error"),
    RecordingPorts {
        transition: FailureTransition {
            applied: true,
            failure: Some(failure_state(4))
        },
        ..Default::default()
    },
    [overload()]
);

delivery_case!(
    stop_failure_scheduler_unavailable_blocks_the_exact_attempt,
    failure_event("overloaded_error"),
    RecordingPorts {
        failure: Some(FailedOperation::Schedule),
        ..Default::default()
    },
    [
        overload(),
        Call::Schedule(attempt(1), Duration::from_secs(1)),
        Call::BlockRecovery(attempt(1))
    ]
);

#[tokio::test]
async fn stop_failure_increases_delay_with_the_recorded_attempt() {
    for (attempts, seconds) in [(2, 2), (3, 4)] {
        expect_delivery(
            failure_event("overloaded_error"),
            RecordingPorts {
                transition: FailureTransition {
                    applied: true,
                    failure: Some(failure_state(attempts)),
                },
                ..Default::default()
            },
            &[
                overload(),
                Call::Schedule(attempt(attempts), Duration::from_secs(seconds)),
            ],
            HookResponse::default(),
        )
        .await;
    }
}

async fn expect_recovery(ports: RecordingPorts, expected: &[Call]) {
    resume_provider_failure(attempt(1), &ports)
        .await
        .expect("native recovery must handle the scheduled attempt");
    assert_eq!(ports.calls.lock().unwrap().as_slice(), expected);
}

#[tokio::test]
async fn stop_failure_stale_attempts_never_wake() {
    for current in [
        None,
        Some(FailureState {
            generation: GENERATION + 1,
            ..failure_state(1)
        }),
        Some(failure_state(2)),
        Some(FailureState {
            terminal: false,
            ..failure_state(1)
        }),
    ] {
        expect_recovery(
            RecordingPorts {
                current,
                ..Default::default()
            },
            &[Call::Current],
        )
        .await;
    }
    expect_recovery(
        RecordingPorts {
            session: Some(Uuid::from_u128(2)),
            ..Default::default()
        },
        &[],
    )
    .await;
}

#[tokio::test]
async fn stop_failure_lost_dispatcher_and_failed_wake_block_exact_attempt() {
    for (wake_outcome, failure) in [
        (WakeOutcome::Failed, None),
        (WakeOutcome::Delivered, Some(FailedOperation::Wake)),
    ] {
        expect_recovery(
            RecordingPorts {
                wake: wake_outcome,
                failure,
                ..Default::default()
            },
            &[Call::Current, wake(), Call::BlockRecovery(attempt(1))],
        )
        .await;
    }
}

#[tokio::test]
async fn stop_failure_session_active_skip_does_not_block() {
    expect_recovery(
        RecordingPorts {
            wake: WakeOutcome::SessionActive,
            ..Default::default()
        },
        &[Call::Current, wake()],
    )
    .await;
}

#[tokio::test]
async fn stop_failure_delivered_recovery_does_not_block() {
    expect_recovery(RecordingPorts::default(), &[Call::Current, wake()]).await;
}
