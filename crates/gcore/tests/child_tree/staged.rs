use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gobby_core::child::{
    CancelSignal, Capture, ChildError, Cleanup, LeaderExit, LinePredicate, RunOutcome, RunSpec,
    StageCause, StagedInput, run_staged,
};

use super::Case;

const FIRST: &[u8] = b"{\"request_id\":\"sample\"}\n";
const REST: &[u8] = b"remaining sample input\n";
const LIMIT: Duration = Duration::from_secs(15);

fn spec(case: &Case) -> RunSpec<'static> {
    RunSpec {
        child: case.spec([]),
        stdin: Some(FIRST.to_vec()),
        stdout: Capture::Uncapped,
        stderr: Capture::Head(256),
        leader_exit: LeaderExit::AwaitEof,
    }
}

fn stage(matches: LinePredicate) -> StagedInput {
    StagedInput {
        rest: REST.to_vec(),
        bound: LIMIT,
        line_limit: 256,
        matches,
    }
}

fn ready() -> StagedInput {
    stage(Arc::new(|line| line == b"ready\n"))
}

#[tokio::test]
async fn stage_delivers_rest_after_matching_line() {
    let case = Case::new(
        "launch *\nreply-json {\"request_id\":\"$request_id\"}\nstdout ready\nread-stdin\nexit 0\n",
    );
    let outcome = run_staged(
        spec(&case),
        ready(),
        Instant::now() + LIMIT,
        CancelSignal::new(),
    )
    .await;
    assert!(
        matches!(outcome, RunOutcome::Exited { code: 0, .. }),
        "{outcome:?}"
    );
    assert_eq!(case.record(1).stdin.as_deref(), Some(REST));
}

#[tokio::test]
async fn stage_stdout_ends_before_match() {
    let case = Case::new("launch *\nstdout other\nexit 0\n");
    let outcome = run_staged(
        spec(&case),
        ready(),
        Instant::now() + LIMIT,
        CancelSignal::new(),
    )
    .await;
    let RunOutcome::StageUnmet {
        cause,
        capture,
        cleanup,
    } = outcome
    else {
        panic!("expected stage failure, got {outcome:?}");
    };
    assert_eq!(cause, StageCause::StdoutEnded);
    assert_eq!(cleanup, Cleanup::Confirmed);
    assert_eq!(capture.stdout, b"other\n");
}

#[tokio::test]
async fn stage_bound_expires_before_run_deadline() {
    let case = Case::new("launch *\nstdout waiting\nread-stdin\nexit 0\n");
    let mut stage = ready();
    stage.bound = Duration::from_secs(2);
    let outcome = run_staged(
        spec(&case),
        stage,
        Instant::now() + LIMIT,
        CancelSignal::new(),
    )
    .await;
    let RunOutcome::StageUnmet {
        cause,
        capture,
        cleanup,
    } = outcome
    else {
        panic!("expected stage bound failure, got {outcome:?}");
    };
    assert_eq!(cause, StageCause::BoundExpired);
    assert_eq!(cleanup, Cleanup::Confirmed);
    assert_eq!(capture.stdout, b"waiting\n");
}

#[tokio::test]
async fn stage_cancel_wins_over_unmet_stdout() {
    let case = Case::new("launch *\nstdout waiting\nexit 0\n");
    let cancel = CancelSignal::new();
    let request_cancel = cancel.clone();
    let stage = stage(Arc::new(move |_| {
        request_cancel.cancel();
        false
    }));
    let outcome = run_staged(spec(&case), stage, Instant::now() + LIMIT, cancel).await;
    let RunOutcome::Cancelled { capture, cleanup } = outcome else {
        panic!("expected cancel, got {outcome:?}");
    };
    assert_eq!(cleanup, Cleanup::Confirmed);
    assert_eq!(capture.stdout, b"waiting\n");
}

#[tokio::test]
async fn stage_deadline_wins_during_wait() {
    let case = Case::new("launch *\nstdout waiting\nread-stdin\nexit 0\n");
    let outcome = run_staged(
        spec(&case),
        ready(),
        Instant::now() + Duration::from_secs(5),
        CancelSignal::new(),
    )
    .await;
    let RunOutcome::TimedOut { capture, cleanup } = outcome else {
        panic!("expected deadline, got {outcome:?}");
    };
    assert_eq!(cleanup, Cleanup::Confirmed);
    assert_eq!(capture.stdout, b"waiting\n");
}

#[tokio::test]
async fn stage_priority_when_cancel_deadline_and_bound_are_ready() {
    let case = Case::new("launch *\nexit 0\n");
    let cancel = CancelSignal::new();
    cancel.cancel();
    let mut stage = ready();
    stage.bound = Duration::ZERO;
    let outcome = run_staged(spec(&case), stage, Instant::now(), cancel).await;
    assert!(
        matches!(outcome, RunOutcome::Cancelled { .. }),
        "{outcome:?}"
    );
}

#[tokio::test]
async fn stage_priority_when_deadline_and_bound_are_ready() {
    let case = Case::new("launch *\nexit 0\n");
    let mut stage = ready();
    stage.bound = Duration::ZERO;
    let outcome = run_staged(spec(&case), stage, Instant::now(), CancelSignal::new()).await;
    assert!(
        matches!(outcome, RunOutcome::TimedOut { .. }),
        "{outcome:?}"
    );
}

#[tokio::test]
async fn stage_matches_before_capture_cap_trims_waited_lines() {
    let case = Case::new("launch *\nstdout first\nstdout ready\nstdout last\nread-stdin\nexit 0\n");
    let mut spec = spec(&case);
    spec.stdout = Capture::Head(8);
    let outcome = run_staged(spec, ready(), Instant::now() + LIMIT, CancelSignal::new()).await;
    let RunOutcome::Exited { code, capture, .. } = outcome else {
        panic!("expected exit, got {outcome:?}");
    };
    assert_eq!(code, 0);
    assert_eq!(capture.stdout, b"first\nre");
    assert_eq!(capture.stdout_total, 17);
    let record = case.record(1);
    assert_eq!(
        record.stdin.as_deref(),
        Some([FIRST, REST].concat().as_slice())
    );
}

#[tokio::test]
async fn stage_without_live_pipe_is_invalid() {
    let case = Case::new("launch *\nexit 0\n");
    let mut spec = spec(&case);
    spec.leader_exit = LeaderExit::Return;
    let outcome = run_staged(spec, ready(), Instant::now() + LIMIT, CancelSignal::new()).await;
    assert!(
        matches!(outcome, RunOutcome::SpawnFailed(ChildError::InvalidSpec)),
        "{outcome:?}"
    );
}

#[tokio::test]
async fn stage_without_first_chunk_is_invalid() {
    let case = Case::new("launch *\nexit 0\n");
    let mut spec = spec(&case);
    spec.stdin = None;
    let outcome = run_staged(spec, ready(), Instant::now() + LIMIT, CancelSignal::new()).await;
    assert!(
        matches!(outcome, RunOutcome::SpawnFailed(ChildError::InvalidSpec)),
        "{outcome:?}"
    );
}

#[tokio::test]
async fn stage_oversized_line_is_skipped_and_tap_disarms_after_match() {
    let oversized = format!("{}ready", "x".repeat(32 * 1024));
    let script = format!(
        "launch *\nstdout {oversized}\nstdout other\nstdout ready\nstdout after\nread-stdin\nexit 0\n"
    );
    let case = Case::new(&script);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let observed = seen.clone();
    let mut stage = stage(Arc::new(move |line| {
        observed.lock().expect("observed lines").push(line.to_vec());
        line == b"ready\n"
    }));
    stage.line_limit = 16;
    let mut spec = spec(&case);
    spec.stdout = Capture::Tail(18);
    let outcome = run_staged(spec, stage, Instant::now() + LIMIT, CancelSignal::new()).await;
    let RunOutcome::Exited { code, capture, .. } = outcome else {
        panic!("expected exit, got {outcome:?}");
    };
    assert_eq!(code, 0);
    assert_eq!(
        *seen.lock().expect("observed lines"),
        [b"other\n".to_vec(), b"ready\n".to_vec()]
    );
    assert_eq!(capture.stdout, b"other\nready\nafter\n");
    assert_eq!(capture.stdout_total, oversized.len() as u64 + 19);
}
