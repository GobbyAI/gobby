use std::cell::RefCell;
use std::collections::VecDeque;
use std::future::{Future, ready};
use std::time::Duration;

use uuid::Uuid;

use super::{FIRST, LOCAL_MACHINE, PROJECT, fixture::Fixture};

const TERMINAL: &str = "a3110000-0000-4000-8000-000000000016";
const OTHER_PROJECT: &str = "a3110000-0000-4000-8000-00000000002b";
const PRIVATE_CAPTURE_ERROR: &str = "private-capture-sentinel";

#[derive(Debug, PartialEq, Eq)]
struct Snapshot {
    text: &'static str,
    truncated: bool,
    dropped_bytes: Option<u64>,
    total_bytes: Option<u64>,
}

const WAITING: Snapshot = Snapshot {
    text: "waiting",
    truncated: false,
    dropped_bytes: None,
    total_bytes: None,
};
const READY: Snapshot = Snapshot {
    text: "ready",
    truncated: true,
    dropped_bytes: Some(15),
    total_bytes: Some(20),
};

type Capture = Result<Snapshot, &'static str>;
type Refusal = (&'static str, String);

struct Target {
    pane: Uuid,
    local_machine: Uuid,
    project: Uuid,
}

impl Target {
    fn first(project: &str) -> Self {
        Self {
            pane: id(FIRST),
            local_machine: id(LOCAL_MACHINE),
            project: id(project),
        }
    }
}

fn id(value: &str) -> Uuid {
    value.parse().unwrap()
}

struct Script {
    captures: RefCell<VecDeque<Capture>>,
    calls: RefCell<Vec<(Uuid, i64)>>,
    sleeps: RefCell<Vec<Duration>>,
}

impl Script {
    fn new(captures: impl IntoIterator<Item = Capture>) -> Self {
        Self {
            captures: RefCell::new(captures.into_iter().collect()),
            calls: RefCell::new(Vec::new()),
            sleeps: RefCell::new(Vec::new()),
        }
    }

    fn capture(&self, terminal: Uuid, lines: i64) -> Capture {
        self.calls.borrow_mut().push((terminal, lines));
        self.captures
            .borrow_mut()
            .pop_front()
            .expect("unexpected capture")
    }

    fn elapsed(&self) -> Duration {
        self.sleeps.borrow().iter().copied().sum()
    }

    fn sleep(&self, duration: Duration) {
        self.sleeps.borrow_mut().push(duration);
    }

    fn assert_calls(&self, lines: &[i64]) {
        let expected: Vec<_> = lines.iter().map(|lines| (id(TERMINAL), *lines)).collect();
        assert_eq!(*self.calls.borrow(), expected);
    }
}

#[derive(Debug, PartialEq, Eq)]
struct WaitResult {
    matched: bool,
    state: &'static str,
    snapshot: Option<Snapshot>,
}

// Test-side invocation boundary. Commit 7 connects it to workspace pane I/O.
fn read(
    _fixture: &Fixture,
    Target {
        pane: _pane,
        local_machine: _local_machine,
        project: _project,
    }: Target,
    _lines: Option<i64>,
    _capture: impl FnMut(Uuid, i64) -> Capture,
) -> impl Future<Output = Result<Snapshot, Refusal>> {
    ready(Err((
        "unavailable",
        "native pane read is not connected".into(),
    )))
}

fn wait(
    _fixture: &Fixture,
    Target {
        pane: _pane,
        local_machine: _local_machine,
        project: _project,
    }: Target,
    _options: (&str, f64, f64),
    _capture: impl FnMut(Uuid, i64) -> Capture,
    _elapsed: impl Fn() -> Duration,
    _sleep: impl FnMut(Duration),
) -> impl Future<Output = Result<WaitResult, Refusal>> {
    ready(Err((
        "unavailable",
        "native pane wait is not connected".into(),
    )))
}

async fn bounded<T>(call: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(10), call)
        .await
        .expect("pane I/O operation did not complete within the test bound")
}

async fn run_read(
    fixture: &Fixture,
    script: &Script,
    project: &str,
    lines: Option<i64>,
) -> Result<Snapshot, Refusal> {
    bounded(read(
        fixture,
        Target::first(project),
        lines,
        |terminal, lines| script.capture(terminal, lines),
    ))
    .await
}

async fn run_wait(
    fixture: &Fixture,
    script: &Script,
    pattern: &str,
    timeout: f64,
) -> Result<WaitResult, Refusal> {
    bounded(wait(
        fixture,
        Target::first(PROJECT),
        (pattern, timeout, 0.25),
        |terminal, lines| script.capture(terminal, lines),
        || script.elapsed(),
        |duration| script.sleep(duration),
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
            Ok(expected),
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
            result.as_ref().err().map(|error| error.0),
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
        Err(("terminal_failed", "Pane read failed".into()))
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
        Ok(WaitResult {
            matched: true,
            state: "matched",
            snapshot: Some(READY)
        }),
        "the initial capture can match even when the direct timeout is negative"
    );
    matching.assert_calls(&[200]);
    assert_eq!(matching.elapsed(), Duration::ZERO);

    let timeout = Script::new([Ok(WAITING), Ok(WAITING), Ok(WAITING)]);
    assert_eq!(
        run_wait(&fixture, &timeout, "^ready$", 0.375).await,
        Ok(WaitResult {
            matched: false,
            state: "timeout",
            snapshot: Some(WAITING)
        })
    );
    timeout.assert_calls(&[200; 3]);
    assert_eq!(
        *timeout.sleeps.borrow(),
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
        Err((
            "terminal_failed",
            "terminal capture failed three consecutive times".into()
        ))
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
        Ok(WaitResult {
            matched: false,
            state: "pane_lost",
            snapshot: Some(WAITING)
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
            result.as_ref().err().map(|error| error.0),
            Some("invalid_op"),
            "{result:?}"
        );
    }
    script.assert_calls(&[]);
    assert_eq!(script.elapsed(), Duration::ZERO);
    Ok(())
}
