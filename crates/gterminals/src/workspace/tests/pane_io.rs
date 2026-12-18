use std::collections::VecDeque;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Deserialize;
use uuid::Uuid;

use crate::repository::Terminal;
use crate::workspace::pane_io::{
    Matcher, PaneCapture, PaneCaptureError, PaneIoError, PaneSnapshot, PaneWaitOptions,
    PaneWaitResult, PaneWaitState, WorkspacePaneIo, admit_fallback_repeats,
};

use super::{FIRST, LOCAL_MACHINE, PROJECT, fixture::Fixture};

const TERMINAL: &str = "a3110000-0000-4000-8000-000000000016";
const OTHER_PROJECT: &str = "a3110000-0000-4000-8000-00000000002b";
const PRIVATE_CAPTURE_ERROR: &str = "private-capture-sentinel";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Snapshot<'a> {
    text: &'a str,
    truncated: bool,
    dropped_bytes: Option<u64>,
    total_bytes: Option<u64>,
}

const WAITING: Snapshot<'static> = Snapshot {
    text: "waiting",
    truncated: false,
    dropped_bytes: None,
    total_bytes: None,
};
const READY: Snapshot<'static> = Snapshot {
    text: "ready",
    truncated: true,
    dropped_bytes: Some(15),
    total_bytes: Some(20),
};

type Capture<'a> = Result<Snapshot<'a>, &'static str>;

impl From<Snapshot<'_>> for PaneSnapshot {
    fn from(snapshot: Snapshot<'_>) -> Self {
        Self {
            text: snapshot.text.into(),
            truncated: snapshot.truncated,
            dropped_bytes: snapshot.dropped_bytes,
            total_bytes: snapshot.total_bytes,
        }
    }
}

fn id(value: &str) -> Uuid {
    value.parse().unwrap()
}

struct Script<'a> {
    captures: Mutex<VecDeque<Capture<'a>>>,
    calls: Mutex<Vec<(Uuid, i64)>>,
    sleeps: Mutex<Vec<Duration>>,
}

impl<'a> Script<'a> {
    fn new(captures: impl IntoIterator<Item = Capture<'a>>) -> Self {
        Self {
            captures: Mutex::new(captures.into_iter().collect()),
            calls: Mutex::new(Vec::new()),
            sleeps: Mutex::new(Vec::new()),
        }
    }

    fn elapsed(&self) -> Duration {
        self.sleeps.lock().unwrap().iter().copied().sum()
    }

    fn sleep(&self, duration: Duration) {
        self.sleeps.lock().unwrap().push(duration);
    }

    fn assert_calls(&self, lines: &[i64]) {
        let expected: Vec<_> = lines.iter().map(|lines| (id(TERMINAL), *lines)).collect();
        assert_eq!(*self.calls.lock().unwrap(), expected);
    }
}

impl PaneCapture for Script<'_> {
    async fn capture(&self, terminal: Uuid, lines: i64) -> Result<PaneSnapshot, PaneCaptureError> {
        self.calls.lock().unwrap().push((terminal, lines));
        self.captures
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected capture")
            .map(PaneSnapshot::from)
            .map_err(|detail| PaneCaptureError::Failed(detail.into()))
    }
}

async fn bounded<T>(call: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(10), call)
        .await
        .expect("pane I/O operation did not complete within the test bound")
}

async fn run_read(
    fixture: &Fixture,
    script: &Script<'_>,
    project: &str,
    lines: Option<i64>,
) -> Result<PaneSnapshot, PaneIoError> {
    let io = WorkspacePaneIo {
        pool: &fixture.pool,
        local_machine: id(LOCAL_MACHINE),
        capture: script,
    };
    bounded(io.read(FIRST, lines, async |terminal: &Terminal| {
        terminal.project_id == id(project)
    }))
    .await
}

async fn run_wait(
    fixture: &Fixture,
    script: &Script<'_>,
    pattern: &str,
    timeout: f64,
) -> Result<PaneWaitResult, PaneIoError> {
    let io = WorkspacePaneIo {
        pool: &fixture.pool,
        local_machine: id(LOCAL_MACHINE),
        capture: script,
    };
    bounded(io.wait_with_clock(
        FIRST,
        PaneWaitOptions {
            pattern,
            timeout_seconds: timeout,
            poll_interval_seconds: 0.25,
        },
        async |terminal: &Terminal| terminal.project_id == id(PROJECT),
        || script.elapsed(),
        async |duration| script.sleep(duration),
    ))
    .await
}

#[tokio::test]
async fn pane_read_uses_requested_lines_for_admitted_terminal() -> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    let script = Script::new([Ok(READY), Ok(WAITING)]);
    for (lines, expected) in [(Some(7), READY), (None, WAITING)] {
        assert_eq!(
            run_read(&fixture, &script, PROJECT, lines).await,
            Ok(expected.into()),
            "pane read with {lines:?} lines"
        );
    }
    script.assert_calls(&[7, 50]);
    Ok(())
}

#[tokio::test]
async fn pane_read_refuses_invalid_lines_and_foreign_terminal_without_capture() -> anyhow::Result<()>
{
    let fixture = Fixture::new().await?;
    let script = Script::new([]);
    for (project, lines, code) in [
        (PROJECT, Some(0), "invalid_op"),
        (OTHER_PROJECT, None, "forbidden"),
    ] {
        let result = run_read(&fixture, &script, project, lines).await;
        assert_eq!(
            result.as_ref().err().map(|error| error.code),
            Some(code),
            "{result:?}"
        );
    }
    script.assert_calls(&[]);
    Ok(())
}

#[tokio::test]
async fn pane_io_failure_bodies_omit_internal_sentinel() -> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    let script = Script::new([Err(PRIVATE_CAPTURE_ERROR)]);
    assert_eq!(
        run_read(&fixture, &script, PROJECT, None).await,
        Err(PaneIoError {
            code: "terminal_failed",
            reason: "Pane read failed".into()
        })
    );
    script.assert_calls(&[50]);
    Ok(())
}

#[tokio::test]
async fn pane_wait_preserves_budgets_capture_and_terminal_loss() -> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    let matching = Script::new([Ok(READY)]);
    assert_eq!(
        run_wait(&fixture, &matching, "^ready$", -1.0).await,
        Ok(PaneWaitResult {
            matched: true,
            reason: PaneWaitState::Matched,
            snapshot: Some(READY.into())
        }),
        "the initial capture can match even when the direct timeout is negative"
    );
    matching.assert_calls(&[200]);
    assert_eq!(matching.elapsed(), Duration::ZERO);

    let timeout = Script::new([Ok(WAITING), Ok(WAITING), Ok(WAITING)]);
    assert_eq!(
        run_wait(&fixture, &timeout, "^ready$", 0.375).await,
        Ok(PaneWaitResult {
            matched: false,
            reason: PaneWaitState::Timeout,
            snapshot: Some(WAITING.into())
        })
    );
    timeout.assert_calls(&[200; 3]);
    assert_eq!(
        *timeout.sleeps.lock().unwrap(),
        [Duration::from_millis(250), Duration::from_millis(125)]
    );

    let intermittent = Script::new([
        Err(PRIVATE_CAPTURE_ERROR),
        Err(PRIVATE_CAPTURE_ERROR),
        Ok(WAITING),
        Err(PRIVATE_CAPTURE_ERROR),
        Err(PRIVATE_CAPTURE_ERROR),
        Err(PRIVATE_CAPTURE_ERROR),
    ]);
    assert_eq!(
        run_wait(&fixture, &intermittent, "^ready$", 5.0).await,
        Err(PaneIoError {
            code: "terminal_failed",
            reason: "terminal capture failed three consecutive times".into()
        })
    );
    intermittent.assert_calls(&[200; 6]);
    assert_eq!(intermittent.elapsed(), Duration::from_millis(1250));

    fixture
        .seed(&format!(
            "UPDATE terminals SET state = 'exited' WHERE id = '{TERMINAL}'"
        ))
        .await?;
    let lost = Script::new([Ok(WAITING)]);
    assert_eq!(
        run_wait(&fixture, &lost, "^ready$", 5.0).await,
        Ok(PaneWaitResult {
            matched: false,
            reason: PaneWaitState::PaneLost,
            snapshot: Some(WAITING.into())
        })
    );
    lost.assert_calls(&[200]);
    assert_eq!(lost.elapsed(), Duration::ZERO);
    Ok(())
}

#[tokio::test]
async fn pane_wait_rejects_invalid_inputs_without_capture() -> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    let script = Script::new([]);
    for (pattern, timeout) in [("(", 1.0), ("^ready$", f64::INFINITY)] {
        let result = run_wait(&fixture, &script, pattern, timeout).await;
        assert_eq!(
            result.as_ref().err().map(|error| error.code),
            Some("invalid_op"),
            "{result:?}"
        );
    }
    script.assert_calls(&[]);
    assert_eq!(script.elapsed(), Duration::ZERO);
    Ok(())
}

#[derive(Deserialize)]
struct WaitDialectCase {
    name: String,
    pattern: String,
    text: String,
    python_match: Option<bool>,
    native_refusal: Option<String>,
}

fn wait_dialect_cases() -> Vec<WaitDialectCase> {
    serde_json::from_str(include_str!("pane_wait_dialect.json")).unwrap()
}

#[tokio::test]
async fn pane_wait_regex_backtrack_budget_fails_closed() -> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    let script = Script::new([Ok(Snapshot {
        text: "abab",
        ..READY
    })]);
    let pattern = r"^(a|ab)\1$";
    // Use a zero test budget to exercise the engine's real error on tiny input.
    let regex = fancy_regex::RegexBuilder::new(pattern)
        .backtrack_limit(0)
        .build()?;
    let io = WorkspacePaneIo {
        pool: &fixture.pool,
        local_machine: id(LOCAL_MACHINE),
        capture: &script,
    };
    let result = bounded(io.poll_wait(
        id(TERMINAL),
        PaneWaitOptions {
            pattern,
            timeout_seconds: 5.0,
            poll_interval_seconds: 0.1,
        },
        Matcher::Fallback(Arc::new(regex)),
        || script.elapsed(),
        async |_| unreachable!("budget exhaustion ends the wait before another poll"),
        || std::future::ready(Ok(None)),
    ))
    .await;
    assert_eq!(
        result,
        Err(PaneIoError {
            code: "invalid_op",
            reason: "pattern execution exceeded its time budget".into(),
        })
    );
    script.assert_calls(&[200]);
    Ok(())
}

#[test]
fn pane_wait_fallback_repeat_admission_uses_saturating_budget() -> anyhow::Result<()> {
    let refused = || {
        Err(PaneIoError {
            code: "invalid_op",
            reason: "Invalid regular expression: repeat counts exceed the fallback budget".into(),
        })
    };
    for (pattern, admitted) in [
        // The locked parser refuses a repeat directly on a lookaround, so a group wraps it.
        (r"((?=a)){10}", true),
        (r"((?=a)){11}", false),
        (r"(((?=a)){5}){2}", true),
        (r"(((?=a)){4}){3}", false),
        (r"((?=a)){0,11}", false),
        (r"((?=a)){10,}", true),
        (r"((?=a)){11,}", false),
        (r"(((?=a)){4294967296}){4294967296}", false),
    ] {
        let tree = fancy_regex::Expr::parse_tree(pattern)?;
        let expected = if admitted { Ok(()) } else { refused() };
        assert_eq!(
            admit_fallback_repeats(&tree.expr, 10),
            expected,
            "{pattern}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn pane_wait_matches_python_dialect_and_preserves_snapshot() -> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    for case in wait_dialect_cases()
        .into_iter()
        .filter(|case| case.native_refusal.is_none())
    {
        let python_match = case
            .python_match
            .expect("supported case compiles in Python");
        let snapshot = Snapshot {
            text: &case.text,
            ..READY
        };
        let script = Script::new([Ok(snapshot)]);
        assert_eq!(
            run_wait(&fixture, &script, &case.pattern, 0.0).await,
            Ok(PaneWaitResult {
                matched: python_match,
                reason: if python_match {
                    PaneWaitState::Matched
                } else {
                    PaneWaitState::Timeout
                },
                snapshot: Some(snapshot.into()),
            }),
            "{}",
            case.name,
        );
        script.assert_calls(&[200]);
    }
    Ok(())
}

#[tokio::test]
async fn pane_wait_refuses_unsupported_dialect_before_capture() -> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    for case in wait_dialect_cases() {
        let Some(refusal) = case.native_refusal else {
            continue;
        };
        let script = Script::new([Ok(Snapshot {
            text: &case.text,
            ..READY
        })]);
        let result = run_wait(&fixture, &script, &case.pattern, 0.0).await;
        assert!(
            matches!(&result, Err(error) if error.code == "invalid_op" && error.reason.contains(&refusal)),
            "{} should refuse {refusal} at admission, got {result:?}",
            case.name,
        );
        script.assert_calls(&[]);
    }
    Ok(())
}
