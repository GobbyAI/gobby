use chrono::{DateTime, Utc};
use gobby_agents::runs::TerminalAction;
use gobby_daemon::node_commands::{CONTRACT_VERSION, TerminateBody, TerminateCause};
use gobby_daemon::nodes::terminate_verdict::{
    TerminationRun, TerminationSession, TerminationVerdict, classify_termination,
};
use uuid::{Uuid, uuid};

const RUN: Uuid = uuid!("96760000-0000-4000-8000-000000000001");
const CHILD: Uuid = uuid!("96760000-0000-4000-8000-000000000002");
const CHILD_EXTERNAL_ID: &str = "96760000-0000-4000-8000-000000000002";

fn time(seconds: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(1_700_000_000 + seconds, 0).unwrap()
}

fn body(cause: TerminateCause) -> TerminateBody {
    TerminateBody {
        v: CONTRACT_VERSION,
        run_id: RUN.to_string(),
        cause,
        detail: String::new(),
        pane_tail: String::new(),
        checkpoint: None,
    }
}

fn run() -> TerminationRun<'static> {
    TerminationRun {
        id: RUN,
        provider: "fixture-provider",
        model: None,
        agent_name: None,
        child_session_id: Some(CHILD),
        terminal_id: None,
        pid: None,
        started_at: Some(time(0)),
        timeout_seconds: Some(60.5),
        turns_used: 0,
        tool_calls_count: 0,
    }
}

fn session() -> TerminationSession<'static> {
    TerminationSession {
        id: CHILD,
        external_id: CHILD_EXTERNAL_ID,
        created_at: Some(time(0)),
        updated_at: Some(time(1)),
        last_activity: Some(time(0)),
        context_injected: false,
        message_count: 0,
        turn_count: 0,
        tool_call_count: 0,
        transcript_path: None,
        transcript_processed: false,
    }
}

fn end(action: TerminalAction, reason: impl Into<String>) -> TerminationVerdict {
    TerminationVerdict::End {
        action,
        reason: reason.into(),
    }
}

#[test]
fn doom_loop_uses_the_fixed_failure_reason() {
    let mut request = body(TerminateCause::DoomLoop);
    request.detail = "untrusted overrides have no effect".into();
    assert_eq!(
        classify_termination(&request, &run(), None, time(0), 90),
        end(
            TerminalAction::Fail,
            "doom loop: dismissed loop prompt 3+ times"
        )
    );
}

#[test]
fn provider_stall_redacts_detail_and_strips_the_pane() {
    let mut request = body(TerminateCause::ProviderStall);
    request.detail = "retry sk-ABCDEFGHIJKLMNOPQRSTUV".into();
    request.pane_tail = " \u{1c}sk-ABCDEFGHIJKLMNOPQRSTUV\n ".into();
    assert_eq!(
        classify_termination(&request, &run(), None, time(0), 90),
        end(
            TerminalAction::Fail,
            "Provider stall: retry sk-<redacted> (provider=fixture-provider)\n\nsk-<redacted>"
        )
    );
}

#[test]
fn elapsed_timeout_retains_the_last_two_thousand_characters() {
    let mut request = body(TerminateCause::Timeout);
    let retained = "界".repeat(2000);
    request.pane_tail = format!("discarded {retained}");
    assert_eq!(
        classify_termination(&request, &run(), None, time(61), 90),
        end(
            TerminalAction::Timeout,
            format!("Agent exceeded 60.5s timeout\n\n--- Last terminal output ---\n{retained}")
        )
    );
    let at_cutoff = DateTime::from_timestamp(1_700_000_060, 500_000_000).unwrap();
    assert_eq!(
        classify_termination(&request, &run(), None, at_cutoff, 90),
        TerminationVerdict::Retry
    );
    let no_start = TerminationRun {
        started_at: None,
        ..run()
    };
    assert_eq!(
        classify_termination(&request, &no_start, None, time(61), 90),
        TerminationVerdict::Retry
    );
    let no_budget = TerminationRun {
        timeout_seconds: Some(0.0),
        ..run()
    };
    assert_eq!(
        classify_termination(&request, &no_budget, None, time(61), 90),
        TerminationVerdict::Retry
    );
}

#[test]
fn visible_output_without_accounting_changes_timeout_to_failure() {
    let mut request = body(TerminateCause::Timeout);
    request.pane_tail = "bootstrap output sk-ABCDEFGHIJKLMNOPQRSTUV".into();
    assert_eq!(
        classify_termination(&request, &run(), Some(&session()), time(61), 90),
        end(
            TerminalAction::Fail,
            concat!(
                "Provider bootstrap/accounting stall: terminal output was visible but ",
                "Gobby session accounting stayed at zero after 61s ",
                "(provider=fixture-provider, model=unknown, agent=unknown, ",
                "run_id=96760000-0000-4000-8000-000000000001, ",
                "child_session_id=96760000-0000-4000-8000-000000000002, ",
                "terminal_id=none, pid=none, context_injected=False, ",
                "message_count=0, turn_count=0, tool_call_count=0, transcript_path=missing, ",
                "transcript_processed=False, session_created_at=2023-11-14T22:13:20+00:00, ",
                "session_updated_at=2023-11-14T22:13:21+00:00)\n\n",
                "--- Last terminal output ---\nbootstrap output sk-<redacted>"
            )
        )
    );
    let counted = TerminationSession {
        message_count: 1,
        ..session()
    };
    assert_eq!(
        classify_termination(&request, &run(), Some(&counted), time(61), 90),
        end(
            TerminalAction::Timeout,
            "Agent exceeded 60.5s timeout\n\n--- Last terminal output ---\nbootstrap output sk-<redacted>"
        )
    );
}

#[test]
fn init_timeout_uses_provisional_identity_and_activity() {
    let request = body(TerminateCause::InitTimeout);
    assert_eq!(
        classify_termination(&request, &run(), Some(&session()), time(90), 90),
        end(
            TerminalAction::Fail,
            "Provider connection timed out: agent never initialized after 90s (provider=fixture-provider)"
        )
    );
    let registered = TerminationSession {
        external_id: "provider-session",
        ..session()
    };
    let activated = TerminationSession {
        last_activity: Some(time(1)),
        ..session()
    };
    let injected = TerminationSession {
        context_injected: true,
        ..session()
    };
    for child in [&registered, &activated, &injected] {
        assert_eq!(
            classify_termination(&request, &run(), Some(child), time(90), 90),
            TerminationVerdict::DoNothing
        );
    }
    let counted = TerminationRun {
        tool_calls_count: 1,
        ..run()
    };
    assert_eq!(
        classify_termination(&request, &counted, Some(&session()), time(90), 90),
        TerminationVerdict::DoNothing
    );
    assert_eq!(
        classify_termination(&request, &run(), Some(&session()), time(89), 90),
        TerminationVerdict::Retry
    );
    let incomplete = TerminationSession {
        updated_at: None,
        ..session()
    };
    assert_eq!(
        classify_termination(&request, &run(), Some(&incomplete), time(90), 90),
        TerminationVerdict::Retry
    );
    assert_eq!(
        classify_termination(&request, &run(), None, time(90), 90),
        TerminationVerdict::Retry
    );
}
