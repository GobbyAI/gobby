//! Dormant processor parity using local, synthetic transcripts and an in-memory owner.

mod support;

use std::collections::{HashMap, VecDeque};
use std::fmt::Debug;
use std::fs::{self, OpenOptions};
use std::future::{Future, poll_fn};
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::pin::Pin;
#[cfg(unix)]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

use chrono::SecondsFormat;
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::route_family::BoxFut;
use gobby_sessions::handoff_stage::{
    HandoffStageHost, HandoffTerminal, WebChatHandoff, set_handoff,
};
use gobby_sessions::processor::{
    Processor, ProcessorEvent, ProcessorHost, ProcessorSession, SessionFlushResult,
};
use gobby_sessions::tail_cursor::{
    CursorError, TailCursor, TranscriptTurnInterrupt, TurnObservation, TurnObserver,
    lifecycle_interrupt_from_lines,
};
use gobby_sessions::transcripts::index::get_or_build_index;
use gobby_sessions::transcripts::parser::CliFormat;
use gobby_sessions::turn_interrupt::TurnInterruptObserver;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

const PROCESSOR: &str =
    include_str!("../../../tests/contracts/sessions_transcripts/cases/processor.json");
const CURSOR: &str =
    include_str!("../../../tests/contracts/sessions_transcripts/cases/cursor.json");
const COMPACT: &str =
    include_str!("../../../tests/contracts/sessions_transcripts/cases/compact_boundary.json");
const CLAUDE_GOLDEN: &str =
    include_str!("../../../tests/contracts/sessions_transcripts/fixtures/claude-golden-path.jsonl");
const LOCAL: Uuid = Uuid::from_u128(1);
const SESSION: Uuid = Uuid::from_u128(20);

#[derive(Default)]
struct FakeHost {
    rows: Mutex<HashMap<Uuid, ProcessorSession>>,
    lookups: Mutex<VecDeque<oneshot::Receiver<()>>>,
    events: Mutex<Vec<ProcessorEvent>>,
    touch_failure: Mutex<Option<String>>,
    /// A rename to perform during the next touch, between a pass's read and its save.
    rename_on_touch: Mutex<Option<(PathBuf, PathBuf)>>,
    elapsed: Mutex<Duration>,
    sleeps: Mutex<Vec<Duration>>,
    omit_session_events: bool,
    ticks: Option<mpsc::UnboundedSender<oneshot::Sender<()>>>,
    /// The serving machine when it is not `LOCAL`.
    local: Option<Uuid>,
    /// The transcript folders when they are not the system's temporary folder.
    roots: Option<Vec<PathBuf>>,
}

impl FakeHost {
    fn own(&self, id: Uuid, path: Option<PathBuf>, source: &str) {
        self.rows.lock().unwrap().insert(
            id,
            ProcessorSession {
                machine_id: LOCAL,
                source: source.to_owned(),
                transcript_path: path,
            },
        );
    }

    fn suspend_lookup(&self) -> oneshot::Sender<()> {
        let (release, wait) = oneshot::channel();
        self.lookups.lock().unwrap().push_back(wait);
        release
    }

    fn take_events(&self) -> Vec<ProcessorEvent> {
        std::mem::take(&mut *self.events.lock().unwrap())
    }
}

impl ProcessorHost for FakeHost {
    fn local_machine(&self) -> Uuid {
        self.local.unwrap_or(LOCAL)
    }

    fn transcript_roots(&self) -> Vec<PathBuf> {
        self.roots
            .clone()
            .unwrap_or_else(|| vec![std::env::temp_dir()])
    }

    fn session(&self, id: Uuid) -> BoxFut<'_, Result<Option<ProcessorSession>, DomainError>> {
        Box::pin(async move {
            let gate = self.lookups.lock().unwrap().pop_front();
            if let Some(gate) = gate {
                gate.await.expect("the test releases each held lookup");
            }
            Ok(self
                .rows
                .lock()
                .unwrap()
                .get(&id)
                .map(|row| ProcessorSession {
                    machine_id: row.machine_id,
                    source: row.source.clone(),
                    transcript_path: row.transcript_path.clone(),
                }))
        })
    }

    fn observe(&self, event: ProcessorEvent) -> BoxFut<'_, Result<(), DomainError>> {
        Box::pin(async move {
            let touch = matches!(event, ProcessorEvent::Touch(_));
            if self.omit_session_events {
                return Ok(());
            }
            self.events.lock().unwrap().push(event);
            if touch && let Some((from, to)) = self.rename_on_touch.lock().unwrap().take() {
                fs::rename(from, to).unwrap();
            }
            if touch && let Some(error) = self.touch_failure.lock().unwrap().take() {
                return Err(DomainError::new(DomainErrorClass::Internal, error));
            }
            Ok(())
        })
    }

    fn now(&self) -> Duration {
        *self.elapsed.lock().unwrap()
    }

    fn sleep(&self, delay: Duration) -> BoxFut<'_, ()> {
        Box::pin(async move {
            if delay == Duration::from_secs(5)
                && let Some(ticks) = &self.ticks
            {
                let (release, wait) = oneshot::channel();
                if ticks.send(release).is_ok() && wait.await.is_ok() {
                    *self.elapsed.lock().unwrap() += delay;
                }
                return;
            }
            self.sleeps.lock().unwrap().push(delay);
            *self.elapsed.lock().unwrap() += delay;
        })
    }
}

fn observed<T: Debug>(result: Result<T, DomainError>, action: &str) -> T {
    assert!(
        result.is_ok(),
        "{action} expected a successful call, got {result:?}"
    );
    result.unwrap()
}

fn flush_result(flushed: bool, error: Option<&str>) -> SessionFlushResult {
    SessionFlushResult {
        flushed,
        error: error.map(str::to_owned),
    }
}

async fn poll_once<F: Future>(mut future: Pin<&mut F>) -> Poll<F::Output> {
    poll_fn(|cx| Poll::Ready(future.as_mut().poll(cx))).await
}

#[tokio::test]
async fn unregister_cancels_suspended_registration() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("pending.jsonl");
    let host = Arc::new(FakeHost::default());
    host.own(SESSION, Some(path.clone()), "claude");
    let release = host.suspend_lookup();
    let processor = Processor::new(host.clone(), dir.path().join("cache"));

    let mut registration = std::pin::pin!(processor.register(SESSION, &path, "claude"));
    let pending = poll_once(registration.as_mut()).await;
    assert!(
        pending.is_pending(),
        "register must await ownership: {pending:?}"
    );
    assert!(
        host.lookups.lock().unwrap().is_empty(),
        "the registration must reach the lookup"
    );
    processor.unregister(SESSION);
    release.send(()).unwrap();
    let _ = registration.await;
    assert!(processor.state(SESSION).is_none(), "unregister must win");
    assert_eq!(
        observed(processor.flush(SESSION).await, "flush after unregister"),
        flush_result(false, Some("session is not registered"))
    );
    assert!(host.take_events().is_empty());
}

#[tokio::test]
async fn later_registration_wins_in_either_lookup_order() {
    for later_finishes_first in [false, true] {
        let dir = TempDir::new().unwrap();
        let earlier_path = dir.path().join("earlier.jsonl");
        let later_path = dir.path().join("later.jsonl");
        let host = Arc::new(FakeHost::default());
        host.own(SESSION, Some(earlier_path.clone()), "claude");
        let first_release = host.suspend_lookup();
        let second_release = host.suspend_lookup();
        let processor = Processor::new(host.clone(), dir.path().join("cache"));
        let mut earlier = std::pin::pin!(processor.register(SESSION, &earlier_path, "claude"));
        let pending = poll_once(earlier.as_mut()).await;
        assert!(
            pending.is_pending(),
            "first register must await ownership: {pending:?}"
        );
        let mut later = std::pin::pin!(processor.register(SESSION, &later_path, "codex"));
        let pending = poll_once(later.as_mut()).await;
        assert!(
            pending.is_pending(),
            "second register must await ownership: {pending:?}"
        );
        assert!(
            host.lookups.lock().unwrap().is_empty(),
            "both lookups must be in flight"
        );

        if later_finishes_first {
            second_release.send(()).unwrap();
            observed(later.await, "later registration");
            first_release.send(()).unwrap();
            let _ = earlier.await;
        } else {
            first_release.send(()).unwrap();
            let _ = earlier.await;
            second_release.send(()).unwrap();
            observed(later.await, "later registration");
        }
        let state = processor
            .state(SESSION)
            .expect("later path remains registered");
        assert_eq!(
            state.transcript_path, later_path,
            "lookup order {later_finishes_first}"
        );
        assert_eq!(state.source, "codex");
    }
}

#[tokio::test]
async fn processor_lifecycle_matches_python() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("late.jsonl");
    let (tick_started, mut ticks) = mpsc::unbounded_channel();
    let host = Arc::new(FakeHost {
        ticks: Some(tick_started),
        ..FakeHost::default()
    });
    host.own(SESSION, Some(path.clone()), "claude");
    let processor = Processor::new(host, dir.path().join("cache"));
    processor.start().await;
    assert!(processor.is_running(), "start must make the processor live");
    processor.start().await;
    assert!(
        processor.is_running(),
        "repeated start must preserve the live processor"
    );

    observed(
        processor.register(SESSION, &path, "claude").await,
        "register missing transcript",
    );
    assert_eq!(processor.state(SESSION).unwrap().mirror_start_offset, 0);
    let tick = next_tick(&mut ticks).await;
    fs::write(&path, CLAUDE_GOLDEN).unwrap();
    observed(
        processor.register(SESSION, &path, "claude").await,
        "repeat same registration",
    );
    assert_eq!(processor.state(SESSION).unwrap().mirror_start_offset, 0);
    tick.send(()).expect("the live processor accepts a tick");
    let stopped_tick = next_tick(&mut ticks).await;
    assert_eq!(
        processor.state(SESSION).unwrap().byte_offset,
        Some(u64::try_from(CLAUDE_GOLDEN.len()).unwrap()),
        "one poll tick must consume the transcript without an explicit flush"
    );
    processor.stop().await;
    assert!(!processor.is_running(), "stop must drain the processor");
    let stopped_state = processor.state(SESSION);
    change_file(dir.path(), Some(&path), &json!({"append": CLAUDE_GOLDEN}));
    assert!(
        stopped_tick.send(()).is_err(),
        "stop must cancel the waiting poll tick"
    );
    assert_eq!(
        processor.state(SESSION),
        stopped_state,
        "a stopped poll must not advance"
    );
    assert!(
        ticks.try_recv().is_err(),
        "stop must leave no scheduled ticks"
    );
    processor.unregister(SESSION);
    assert!(processor.state(SESSION).is_none());
    assert_eq!(
        observed(processor.flush(SESSION).await, "flush after stop"),
        flush_result(false, Some("processor is stopped"))
    );
}

async fn next_tick(
    ticks: &mut mpsc::UnboundedReceiver<oneshot::Sender<()>>,
) -> oneshot::Sender<()> {
    tokio::time::timeout(Duration::from_secs(3), ticks.recv())
        .await
        .expect("the processor must schedule a five-second poll")
        .expect("the fake clock must stay connected")
}

/// A FIFO that records whether a reader opened it. It does not see a stat of the path.
/// Its watcher never blocks, and it frees any reader waiting in an open.
#[cfg(unix)]
struct OpenProbe {
    path: PathBuf,
    done: Arc<AtomicBool>,
    watcher: Option<std::thread::JoinHandle<bool>>,
}

#[cfg(unix)]
impl OpenProbe {
    fn new(path: PathBuf) -> Self {
        let made = std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .unwrap();
        assert!(made.success(), "mkfifo: {made}");
        let done = Arc::new(AtomicBool::new(false));
        let (fifo, finished) = (path.clone(), Arc::clone(&done));
        let watcher = std::thread::spawn(move || {
            let mut opened = false;
            loop {
                // Read first, so the last attempt frees every reader that was already waiting.
                let last = finished.load(Ordering::SeqCst);
                match OpenOptions::new()
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(&fifo)
                {
                    Ok(_) => opened = true,
                    // No reader has the FIFO open.
                    Err(error) if error.raw_os_error() == Some(libc::ENXIO) => {}
                    Err(error) => panic!("watch {}: {error}", fifo.display()),
                }
                if last {
                    return opened;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        Self {
            path,
            done,
            watcher: Some(watcher),
        }
    }

    fn opened(mut self) -> bool {
        self.done.store(true, Ordering::SeqCst);
        self.watcher.take().unwrap().join().unwrap()
    }
}

#[cfg(unix)]
impl Drop for OpenProbe {
    fn drop(&mut self) {
        self.done.store(true, Ordering::SeqCst);
        if let Some(watcher) = self.watcher.take() {
            let _ = watcher.join();
        }
    }
}

/// Only a session whose owner is exactly this machine has its transcript opened.
#[cfg(unix)]
#[tokio::test]
async fn processor_refuses_unowned_session_without_opening_transcript() {
    let remote = Uuid::from_u128(2);
    for (case, local, owner, class) in [
        (
            "remote owner",
            LOCAL,
            Some(remote),
            DomainErrorClass::Forbidden,
        ),
        ("unknown session", LOCAL, None, DomainErrorClass::Missing),
        (
            "no machine identity",
            Uuid::nil(),
            Some(Uuid::nil()),
            DomainErrorClass::Forbidden,
        ),
    ] {
        let dir = TempDir::new().unwrap();
        let probe = OpenProbe::new(dir.path().join("rollout.jsonl"));
        let path = probe.path.clone();
        let (tick_started, mut ticks) = mpsc::unbounded_channel();
        let host = Arc::new(FakeHost {
            ticks: Some(tick_started),
            local: Some(local),
            ..FakeHost::default()
        });
        if let Some(machine_id) = owner {
            host.rows.lock().unwrap().insert(
                SESSION,
                ProcessorSession {
                    machine_id,
                    source: "codex".to_owned(),
                    transcript_path: Some(path.clone()),
                },
            );
        }
        let processor = Processor::new(host.clone(), dir.path().join("cache"));

        let refusal = processor
            .register(SESSION, &path, "codex")
            .await
            .expect_err(case);
        assert_eq!(refusal.class(), class, "{case}: {refusal:?}");
        if case == "remote owner" {
            assert_eq!(
                refusal.message(),
                format!(
                    "Session {SESSION} belongs to remote machine {remote}; local machine is {LOCAL}"
                )
            );
        }
        assert!(processor.state(SESSION).is_none(), "{case}: registered");

        let reconciled = processor.reconcile_codex_transcript(SESSION).await;
        if owner.is_some() {
            assert_eq!(
                reconciled.expect_err(case).class(),
                class,
                "{case}: reconcile"
            );
        } else {
            assert_eq!(
                observed(reconciled, case),
                flush_result(false, Some("session is not registered as Codex"))
            );
        }
        assert_eq!(
            observed(processor.flush(SESSION).await, case),
            flush_result(false, Some("session is not registered"))
        );
        processor.start().await;
        next_tick(&mut ticks).await.send(()).unwrap();
        drop(next_tick(&mut ticks).await);
        processor.stop().await;
        assert!(host.take_events().is_empty(), "{case}: effects");
        assert!(!probe.opened(), "{case}: the transcript was opened");
    }
}

/// One session's unreadable transcript or failed pass leaves the others progressing.
#[tokio::test]
async fn processor_local_failure_does_not_stop_second_session() {
    let dir = TempDir::new().unwrap();
    let unreadable = dir.path().join("unreadable.jsonl");
    fs::create_dir(&unreadable).unwrap();
    let (tick_started, mut ticks) = mpsc::unbounded_channel();
    let host = Arc::new(FakeHost {
        ticks: Some(tick_started),
        touch_failure: Mutex::new(Some("synthetic touch failure".to_owned())),
        ..FakeHost::default()
    });
    let processor = Processor::new(host.clone(), dir.path().join("cache"));
    let broken = Uuid::from_u128(30);
    host.own(broken, Some(unreadable.clone()), "claude");
    observed(
        processor.register(broken, &unreadable, "claude").await,
        "register unreadable transcript",
    );
    let readable = [31, 32].map(Uuid::from_u128);
    for id in readable {
        let path = dir.path().join(format!("{id}.jsonl"));
        fs::write(&path, CLAUDE_GOLDEN).unwrap();
        host.own(id, Some(path.clone()), "claude");
        observed(
            processor.register(id, &path, "claude").await,
            "register readable transcript",
        );
    }
    let caught_up = || {
        let end = Some(u64::try_from(CLAUDE_GOLDEN.len()).unwrap());
        readable
            .iter()
            .filter(|id| processor.state(**id).unwrap().byte_offset == end)
            .count()
    };

    processor.start().await;
    let tick = next_tick(&mut ticks).await;
    assert_eq!(caught_up(), 1, "the failed touch holds back one session");
    tick.send(()).unwrap();
    drop(next_tick(&mut ticks).await);
    assert_eq!(caught_up(), 2, "the next poll retries the failed session");
    assert_eq!(processor.state(broken).unwrap().byte_offset, None);
    processor.stop().await;
}

/// Every saved index below `dir`, wherever its writer keeps it.
fn index_sidecars(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(index_sidecars(&path));
        } else if path.to_string_lossy().ends_with(".gobby-index.json") {
            found.push(path);
        }
    }
    found
}

#[tokio::test]
async fn sidecar_restart_recovers_offset_and_render_state() {
    for sidecar_case in ["missing", "corrupt"] {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("claude.jsonl");
        let cache = dir.path().join("cache");
        fs::write(&path, CLAUDE_GOLDEN).unwrap();
        let host = Arc::new(FakeHost::default());
        host.own(SESSION, Some(path.clone()), "claude");
        if sidecar_case == "corrupt" {
            let earlier = Processor::new(host.clone(), cache.clone());
            observed(
                earlier.register(SESSION, &path, "claude").await,
                sidecar_case,
            );
            assert!(observed(
                earlier.process(SESSION, false).await,
                sidecar_case
            ));
            let sidecars = index_sidecars(&cache);
            assert!(!sidecars.is_empty(), "the processor saved no index");
            for sidecar in sidecars {
                fs::write(sidecar, b"{invalid sidecar").unwrap();
            }
        }

        let processor = Processor::new(host.clone(), cache.clone());
        observed(
            processor.register(SESSION, &path, "claude").await,
            sidecar_case,
        );
        assert!(!processor.state(SESSION).unwrap().restored_render);
        assert_eq!(
            observed(processor.flush(SESSION).await, sidecar_case),
            flush_result(true, None)
        );
        let before = processor.state(SESSION).unwrap();
        assert_eq!(
            before.byte_offset,
            Some(u64::try_from(CLAUDE_GOLDEN.len()).unwrap())
        );
        assert!(
            before.current_group.is_some(),
            "{sidecar_case} must have render state"
        );
        drop(processor);

        let restarted = Processor::new(host.clone(), cache);
        observed(
            restarted.register(SESSION, &path, "claude").await,
            "register after restart",
        );
        let after = restarted.state(SESSION).unwrap();
        assert!(after.restored_render);
        assert_eq!(after.byte_offset, before.byte_offset);
        assert_eq!(after.message_index, before.message_index);
        assert_eq!(after.current_group, before.current_group);
        host.take_events();
        assert!(observed(
            restarted.process(SESSION, false).await,
            "unchanged tail"
        ));
        assert!(
            host.take_events().is_empty(),
            "unchanged tail must not replay effects"
        );
    }
}

/// A host whose session `path` belongs to, reading transcripts from `root` alone.
fn host_reading(root: &Path, path: &Path) -> Arc<FakeHost> {
    let host = Arc::new(FakeHost {
        roots: Some(vec![root.to_path_buf()]),
        ..FakeHost::default()
    });
    host.own(SESSION, Some(path.to_path_buf()), "claude");
    host
}

#[tokio::test]
async fn processor_reads_only_from_its_transcript_folders() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().join("root");
    fs::create_dir(&root).unwrap();
    let path = dir.path().join("claude.jsonl");
    fs::write(&path, CLAUDE_GOLDEN).unwrap();
    let golden = Some(u64::try_from(CLAUDE_GOLDEN.len()).unwrap());
    // The first host admits the transcript and leaves a saved index for the second.
    for (folder, expected) in [(dir.path(), golden), (root.as_path(), None)] {
        let host = host_reading(folder, &path);
        let processor = Processor::new(host.clone(), dir.path().join("cache"));
        observed(
            processor.register(SESSION, &path, "claude").await,
            "register",
        );
        observed(processor.process(SESSION, false).await, "process");
        let state = processor.state(SESSION).unwrap();
        assert_eq!(
            (state.byte_offset, host.take_events().is_empty()),
            (expected, expected.is_none()),
            "transcripts in {}",
            folder.display()
        );
    }
}

#[tokio::test]
async fn processor_reads_a_folder_created_after_registration() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("later/claude.jsonl");
    let host = host_reading(dir.path(), &path);
    let processor = Processor::new(host.clone(), dir.path().join("cache"));
    observed(
        processor.register(SESSION, &path, "claude").await,
        "register",
    );
    observed(processor.process(SESSION, false).await, "no folder yet");
    assert_eq!(processor.state(SESSION).unwrap().byte_offset, None);

    fs::create_dir(path.parent().unwrap()).unwrap();
    fs::write(&path, CLAUDE_GOLDEN).unwrap();
    observed(processor.process(SESSION, false).await, "process");
    assert_eq!(
        processor.state(SESSION).unwrap().byte_offset,
        Some(u64::try_from(CLAUDE_GOLDEN.len()).unwrap())
    );
}

#[cfg(unix)]
#[tokio::test]
async fn processor_checks_the_transcript_folder_on_every_pass() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().join("root");
    let folder = root.join("day");
    let other = dir.path().join("other");
    let path = folder.join("claude.jsonl");
    fs::create_dir_all(&folder).unwrap();
    fs::create_dir(&other).unwrap();
    fs::write(&path, CLAUDE_GOLDEN).unwrap();
    fs::write(other.join("claude.jsonl"), CLAUDE_GOLDEN.repeat(2)).unwrap();
    let golden = Some(u64::try_from(CLAUDE_GOLDEN.len()).unwrap());
    let host = host_reading(&root, &path);
    let processor = Processor::new(host.clone(), dir.path().join("cache"));
    observed(
        processor.register(SESSION, &path, "claude").await,
        "register",
    );
    observed(processor.process(SESSION, false).await, "first pass");
    assert_eq!(processor.state(SESSION).unwrap().byte_offset, golden);
    assert!(!host.take_events().is_empty(), "control");

    fs::rename(&folder, dir.path().join("moved")).unwrap();
    std::os::unix::fs::symlink(&other, &folder).unwrap();
    observed(processor.process(SESSION, false).await, "second pass");
    let state = processor.state(SESSION).unwrap();
    assert_eq!(
        (state.byte_offset, host.take_events()),
        (golden, Vec::new())
    );
}

#[cfg(unix)]
#[tokio::test]
async fn processor_saves_the_index_of_the_folder_its_pass_opened() {
    let dir = TempDir::new().unwrap();
    let folder = dir.path().join("day");
    let path = folder.join("claude.jsonl");
    let cache = dir.path().join("cache");
    fs::create_dir(&folder).unwrap();
    fs::write(&path, CLAUDE_GOLDEN).unwrap();
    let host = host_reading(dir.path(), &path);
    *host.rename_on_touch.lock().unwrap() = Some((folder, dir.path().join("moved")));
    let processor = Processor::new(host, cache.clone());
    observed(
        processor.register(SESSION, &path, "claude").await,
        "register",
    );
    observed(processor.process(SESSION, false).await, "process");
    assert!(!path.exists(), "the folder moved during the pass");
    assert_eq!(index_sidecars(&cache).len(), 1);
}

#[tokio::test]
async fn sidecar_never_covers_a_replacement_the_pass_did_not_read() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("claude.jsonl");
    let staged = dir.path().join("replacement.jsonl");
    let cache = dir.path().join("cache");
    let replacement = CLAUDE_GOLDEN.replace("widget", "gadget");
    assert_ne!(replacement, CLAUDE_GOLDEN);
    assert_eq!(replacement.len(), CLAUDE_GOLDEN.len());
    fs::write(&path, CLAUDE_GOLDEN).unwrap();
    fs::write(&staged, &replacement).unwrap();
    let host = Arc::new(FakeHost::default());
    host.own(SESSION, Some(path.clone()), "claude");
    *host.rename_on_touch.lock().unwrap() = Some((staged, path.clone()));

    let processor = Processor::new(host.clone(), cache.clone());
    observed(
        processor.register(SESSION, &path, "claude").await,
        "register",
    );
    assert!(observed(
        processor.process(SESSION, false).await,
        "process the original"
    ));
    assert_eq!(fs::read_to_string(&path).unwrap(), replacement);
    drop(processor);
    host.take_events();

    let restarted = Processor::new(host.clone(), cache);
    observed(
        restarted.register(SESSION, &path, "claude").await,
        "register after restart",
    );
    let resumed = restarted.state(SESSION).unwrap();
    assert!(!resumed.restored_render);
    assert_eq!(resumed.byte_offset, None);
    assert!(observed(
        restarted.process(SESSION, false).await,
        "process the replacement"
    ));
    assert!(
        host.take_events()
            .iter()
            .any(|event| matches!(event, ProcessorEvent::Touch(SESSION))),
        "the replacement's records must take effect after a restart"
    );
    assert_eq!(
        restarted.state(SESSION).unwrap().byte_offset,
        Some(u64::try_from(replacement.len()).unwrap())
    );
}

#[tokio::test]
async fn restart_applies_records_only_a_reader_has_indexed() {
    let appended = concat!(
        r#"{"type":"user","message":{"role":"user","content":"Run the widget job."}}"#,
        "\n",
        r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Done."}]}}"#,
        "\n",
    );
    for processed_before in [true, false] {
        let label = format!("processed before: {processed_before}");
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("claude.jsonl");
        let cache = dir.path().join("cache");
        fs::write(&path, CLAUDE_GOLDEN).unwrap();
        let host = Arc::new(FakeHost::default());
        host.own(SESSION, Some(path.clone()), "claude");
        if processed_before {
            let processor = Processor::new(host.clone(), cache.clone());
            observed(processor.register(SESSION, &path, "claude").await, &label);
            assert!(observed(processor.process(SESSION, false).await, &label));
        }
        fs::write(&path, format!("{CLAUDE_GOLDEN}{appended}")).unwrap();
        get_or_build_index(&path, &cache, CliFormat::Claude, &SESSION.to_string()).unwrap();
        host.take_events();

        let restarted = Processor::new(host.clone(), cache);
        observed(restarted.register(SESSION, &path, "claude").await, &label);
        assert_eq!(
            restarted.state(SESSION).unwrap().byte_offset,
            processed_before.then(|| u64::try_from(CLAUDE_GOLDEN.len()).unwrap()),
            "{label}: a reader's index must not move the processor"
        );
        assert!(observed(restarted.process(SESSION, false).await, &label));
        assert_eq!(
            host.take_events(),
            [
                ProcessorEvent::Revive(SESSION),
                ProcessorEvent::Touch(SESSION)
            ],
            "{label}: the unprocessed records must take effect"
        );

        let uninterrupted = Processor::new(host.clone(), dir.path().join("separate-cache"));
        observed(
            uninterrupted.register(SESSION, &path, "claude").await,
            &label,
        );
        assert!(observed(
            uninterrupted.process(SESSION, false).await,
            &label
        ));
        let (actual, expected) = (
            restarted.state(SESSION).unwrap(),
            uninterrupted.state(SESSION).unwrap(),
        );
        assert_eq!(actual.byte_offset, expected.byte_offset, "{label}");
        assert_eq!(actual.message_index, expected.message_index, "{label}");
        assert_eq!(actual.current_group, expected.current_group, "{label}");
    }
}

/// The cursors of the interrupted turns reported since the last call.
fn reported_interrupts(host: &FakeHost, source: &str) -> Vec<u64> {
    let expected_source = format!("{source}.transcript");
    host.take_events()
        .into_iter()
        .filter_map(|event| match event {
            ProcessorEvent::EndInterruptedTurn { source, cursor, .. } => {
                assert_eq!(source, expected_source);
                Some(cursor)
            }
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn unfinished_chunk_holds_its_interrupt_until_caught_up() {
    const CHUNK: usize = 8 * 1024 * 1024;
    const PARTIAL: &str = r#"{"type":"#;
    let claude = |text: &str| json!({"type": "user", "message": {"role": "user", "content": text}});
    let codex = |text: &str| {
        json!({"type": "response_item", "payload": {"type": "message", "role": "user",
            "content": [{"type": "input_text", "text": text}]}})
    };
    let codex_event = |kind: &str| json!({"type": "event_msg", "payload": {"type": kind}});
    let sources = [
        (
            "claude",
            claude(""),
            claude("[Request interrupted by user]"),
            claude("Carry on."),
            json!({"type": "assistant", "message": {"role": "assistant",
                "content": [{"type": "text", "text": "Late reply."}]}}),
        ),
        (
            "codex",
            codex(""),
            codex_event("turn_aborted"),
            codex_event("task_started"),
            codex("Late note."),
        ),
    ];
    for (source, empty, interrupt, resumed, unmarked) in sources {
        // The filler ends one byte short of the limit, so the interrupt is the chunk's last line.
        let fill = "x".repeat(CHUNK - 2 - empty.to_string().len());
        let filler = if source == "claude" {
            claude(&fill)
        } else {
            codex(&fill)
        };
        let chunk = format!("{filler}\n{interrupt}\n");
        assert_eq!(filler.to_string().len() + 1, CHUNK - 1);
        for (tail, interrupted) in [
            (format!("{resumed}\n{unmarked}\n"), false),
            (format!("{unmarked}\n"), true),
            (PARTIAL.to_owned(), true),
        ] {
            let label = format!("{source}, tail {tail}");
            let dir = TempDir::new().unwrap();
            let path = dir.path().join("transcript.jsonl");
            let cache = dir.path().join("cache");
            fs::write(&path, format!("{chunk}{tail}")).unwrap();
            let host = Arc::new(FakeHost::default());
            host.own(SESSION, Some(path.clone()), source);
            let processor = Processor::new(host.clone(), cache.clone());
            observed(processor.register(SESSION, &path, source).await, &label);

            assert!(
                !observed(processor.process(SESSION, false).await, &label),
                "{label}: the first pass must stop at the chunk limit"
            );
            assert_eq!(
                processor.state(SESSION).unwrap().byte_offset,
                Some(u64::try_from(chunk.len()).unwrap()),
                "{label}"
            );
            assert!(
                reported_interrupts(&host, source).is_empty(),
                "{label}: an unfinished chunk must not end the turn"
            );

            assert!(observed(processor.process(SESSION, false).await, &label));
            let read = chunk.len() + if tail == PARTIAL { 0 } else { tail.len() };
            let read = u64::try_from(read).unwrap();
            assert_eq!(
                reported_interrupts(&host, source),
                if interrupted { vec![read] } else { Vec::new() },
                "{label}"
            );
            assert!(observed(processor.process(SESSION, false).await, &label));
            assert!(
                host.take_events().is_empty(),
                "{label}: an unchanged transcript must repeat nothing"
            );
            if tail == PARTIAL {
                // A transcript that ends inside a record has no saved index to resume from.
                continue;
            }
            drop(processor);

            let restarted = Processor::new(host.clone(), cache);
            observed(restarted.register(SESSION, &path, source).await, &label);
            assert_eq!(
                restarted.state(SESSION).unwrap().byte_offset,
                Some(read),
                "{label}"
            );
            assert!(observed(restarted.process(SESSION, false).await, &label));
            assert!(
                host.take_events().is_empty(),
                "{label}: a restart after the replay must repeat nothing"
            );
        }
    }
}

#[tokio::test]
async fn interrupt_and_turn_settlement_match_python() {
    replay_processor(PROCESSOR, "processor_interrupt_reduction").await;
    replay_processor(PROCESSOR, "processor_complete_turn_outcomes").await;
}

fn fixture_case(document: &str, id: &str) -> Value {
    let document: Value = serde_json::from_str(document).unwrap();
    array(&document["cases"])
        .iter()
        .find(|case| case["id"] == id)
        .unwrap_or_else(|| panic!("missing fixture case {id}"))
        .clone()
}

fn array(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

fn string(value: &Value) -> &str {
    value.as_str().expect("fixture field must be a string")
}

fn fixture_path(root: &Path, name: &str) -> PathBuf {
    if name == "<fixture>" {
        root.join("claude-golden-path.jsonl")
    } else {
        let relative = Path::new(name);
        assert!(
            relative
                .components()
                .all(|part| matches!(part, std::path::Component::Normal(_))),
            "fixture path must stay beneath the scratch directory: {name}"
        );
        root.join(relative)
    }
}

fn prepare_files(root: &Path, files: &Value) {
    for file in array(files) {
        let path = fixture_path(root, string(&file["path"]));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, string(&file["text"])).unwrap();
    }
}

fn change_file(root: &Path, default_path: Option<&Path>, step: &Value) -> bool {
    let path = step["path"].as_str().map(|name| fixture_path(root, name));
    let path = path.as_deref().or(default_path);
    if let Some(text) = step["append"].as_str() {
        let mut file = OpenOptions::new().append(true).open(path.unwrap()).unwrap();
        file.write_all(text.as_bytes()).unwrap();
    } else if let Some(text) = step["replace"].as_str() {
        let path = path.unwrap();
        let replacement = path.with_extension("replacement");
        fs::write(&replacement, text).unwrap();
        fs::rename(replacement, path).unwrap();
    } else if let Some(length) = step["truncate"].as_u64() {
        OpenOptions::new()
            .write(true)
            .open(path.unwrap())
            .unwrap()
            .set_len(length)
            .unwrap();
    } else if step["remove"] == true {
        fs::remove_file(path.unwrap()).unwrap();
    } else {
        return false;
    }
    true
}

fn fixture_session(name: Option<&str>) -> Uuid {
    let suffix = match name.unwrap_or("synthetic-session") {
        "synthetic-session" => 0,
        "synthetic-missing" => 1,
        "synthetic-claude" => 2,
        "synthetic-unavailable" => 3,
        "synthetic-unknown" => 4,
        other => panic!("unknown fixture session {other}"),
    };
    Uuid::from_u128(SESSION.as_u128() + suffix)
}

fn processor_host(root: &Path, case: &Value, session_manager: bool) -> Arc<FakeHost> {
    let host = Arc::new(FakeHost {
        omit_session_events: !session_manager,
        ..FakeHost::default()
    });
    if session_manager && let Some(rows) = case["sessions"].as_object() {
        for (name, row) in rows {
            host.own(
                fixture_session(Some(name)),
                row["transcript"]
                    .as_str()
                    .map(|path| fixture_path(root, path)),
                string(&row["source"]),
            );
        }
    }
    host
}

fn check_progress(
    processor: &Processor,
    root: &Path,
    session_id: Uuid,
    expected: &Value,
    label: &str,
) {
    let actual = processor.state(session_id);
    let Some(path) = expected["registered_path"].as_str() else {
        assert!(
            actual.is_none(),
            "{label}: must be unregistered, got {actual:?}"
        );
        return;
    };
    let actual = actual.unwrap_or_else(|| panic!("{label}: expected registered state"));
    let relative = path
        .strip_prefix("<home>/")
        .or_else(|| path.strip_prefix("<fixtures>/"))
        .unwrap_or(path);
    assert_eq!(
        actual.transcript_path,
        fixture_path(root, relative),
        "{label}: path"
    );
    assert_eq!(json!(actual.source), expected["source"], "{label}: source");
    assert_eq!(
        json!(actual.byte_offset),
        expected["byte_offset"],
        "{label}: byte offset"
    );
    assert_eq!(
        json!(actual.message_index),
        expected["message_index"],
        "{label}: record index"
    );
    assert_eq!(
        json!(actual.mirror_start_offset),
        expected["mirror_start_offset"],
        "{label}: mirror floor"
    );
    assert_eq!(
        json!(actual.restored_render),
        expected["restored_render"],
        "{label}: hydrated"
    );
    assert_eq!(
        json!(actual.pending_turn_completion),
        expected["pending_turn_completion"],
        "{label}: completion pending"
    );
    let group = expected["current_group"]
        .as_str()
        .map(|group| group.replace("synthetic-session", &session_id.to_string()));
    assert_eq!(actual.current_group, group, "{label}: render group");
}

fn check_lifecycle_events(host: &FakeHost, expected: &Value, label: &str) {
    let events = host.take_events();
    let observed: Vec<_> = events
        .iter()
        .map(|event| match event {
            ProcessorEvent::Revive(id) => ("revive_expired_terminal_session", *id, None),
            ProcessorEvent::Touch(id) => ("touch", *id, None),
            ProcessorEvent::EndInterruptedTurn {
                session_id,
                source,
                cursor,
            } => ("end_turn", *session_id, Some((source.as_str(), *cursor))),
        })
        .collect();
    let expected: Vec<_> = array(expected)
        .iter()
        .filter_map(|call| {
            let method = string(&call["method"]);
            match method {
                "revive_expired_terminal_session" | "touch" => {
                    Some((method, fixture_session(call["args"][0].as_str()), None))
                }
                "end_turn" => {
                    assert_eq!(call["args"][1], "user_interrupted", "{label}");
                    let evidence = &call["args"][2];
                    Some((
                        method,
                        fixture_session(call["args"][0].as_str()),
                        Some((
                            string(&evidence["source"]),
                            evidence["cursor"].as_u64().unwrap(),
                        )),
                    ))
                }
                "get" | "broadcast" | "update_stats" => None,
                other => panic!("{label}: unsupported lifecycle call {other}"),
            }
        })
        .collect();
    assert_eq!(observed, expected, "{label}: lifecycle event trace");
}

async fn replay_processor(document: &str, id: &str) {
    let case = fixture_case(document, id);
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    prepare_files(root, &case["files"]);
    if case["fixture"] == "claude-golden-path" {
        fs::write(fixture_path(root, "<fixture>"), CLAUDE_GOLDEN).unwrap();
    }
    let cache = root.join("cache");
    let mut host = processor_host(root, &case, true);
    let mut processor = Processor::new(host.clone(), cache.clone());
    let steps = array(&case["steps"]);
    let expectations = array(&case["expect"]["steps"]);
    assert_eq!(steps.len(), expectations.len(), "{id}");
    for (index, (step, expected)) in steps.iter().zip(expectations).enumerate() {
        let label = format!("{id}, step {}", index + 1);
        assert_eq!(step, &expected["step"], "{label}: fixture input");
        let session_id = fixture_session(step["session_id"].as_str());
        let answer = if change_file(root, None, step) {
            Value::Null
        } else if let Some(path) = step["register"].as_str() {
            let path = fixture_path(root, path);
            let source = step["source"].as_str().unwrap_or("claude");
            host.own(session_id, Some(path.clone()), source);
            observed(processor.register(session_id, &path, source).await, &label);
            Value::Null
        } else if step["new_processor"].is_object() {
            host = processor_host(
                root,
                &case,
                step["new_processor"]["session_manager"] != false,
            );
            processor = Processor::new(host.clone(), cache.clone());
            Value::Null
        } else if step["process"].is_object() {
            json!(observed(
                processor
                    .process(session_id, step["process"]["at_eof"] == true)
                    .await,
                &label
            ))
        } else if step["flush"] == true {
            json!(observed(processor.flush(session_id).await, &label))
        } else if step["complete_turn"].is_object() {
            let text = step["complete_turn"]["expected_final_text"].as_str();
            json!(observed(
                processor.complete_turn(session_id, text).await,
                &label
            ))
        } else if step["reconcile"] == true {
            json!(observed(
                processor.reconcile_codex_transcript(session_id).await,
                &label
            ))
        } else if step["unregister"] == true {
            processor.unregister(session_id);
            Value::Null
        } else if step["stop"] == true {
            processor.stop().await;
            Value::Null
        } else if step["fail"].is_array() {
            assert_eq!(step["fail"][1], "touch", "{label}: failure target");
            *host.touch_failure.lock().unwrap() = Some(string(&step["fail"][2]).to_owned());
            Value::Null
        } else {
            panic!("{label}: unsupported processor fixture step {step}");
        };
        assert_eq!(answer, expected["answer"], "{label}: result");
        let sleeps = std::mem::take(&mut *host.sleeps.lock().unwrap());
        let expected_sleeps = &expected["sleeps"];
        if expected_sleeps.is_null() {
            assert!(sleeps.is_empty(), "{label}: unexpected sleeps {sleeps:?}");
        } else {
            assert_eq!(
                json!(sleeps.len()),
                expected_sleeps["count"],
                "{label}: sleep count"
            );
            assert_eq!(
                sleeps.iter().copied().sum::<Duration>(),
                Duration::from_secs_f64(expected_sleeps["seconds"].as_f64().unwrap()),
                "{label}: total sleep"
            );
            assert!(
                sleeps
                    .iter()
                    .all(|delay| *delay == Duration::from_millis(50)),
                "{label}: settlement poll interval"
            );
        }
        if expected["state"].is_object() {
            check_progress(&processor, root, session_id, &expected["state"], &label);
        }
        check_lifecycle_events(&host, &expected["calls"], &label);
    }
}

macro_rules! processor_cases {
    ($($case:ident),+ $(,)?) => {$(
        #[tokio::test]
        async fn $case() {
            replay_processor(PROCESSOR, stringify!($case)).await;
        }
    )+};
}

processor_cases!(
    processor_register_session_offsets,
    processor_register_hydrates_from_sidecar,
    processor_live_pass_claude_golden_path,
    processor_truncated_final_line,
    processor_reset_on_rewrite,
    processor_flush_outcomes,
    processor_unregister_and_reset,
);

#[tokio::test]
async fn compact_boundary_reconcile() {
    replay_processor(COMPACT, "compact_boundary_reconcile").await;
}

enum CursorSubject {
    Cursor(TailCursor),
    Observer(TurnObserver),
}

impl CursorSubject {
    fn open(scenario: &Value, path: Option<&Path>) -> Result<Option<Self>, CursorError> {
        if let Some(observer) = scenario["observer"].as_str() {
            let observation = match observer {
                "interrupt" => TurnObservation::Interrupt,
                "turn_settled" => TurnObservation::Settled,
                other => panic!("unknown observer {other}"),
            };
            TurnObserver::open(string(&scenario["source"]), path, observation)
                .map(|observer| observer.map(Self::Observer))
        } else {
            TailCursor::at_eof(path).map(|cursor| Some(Self::Cursor(cursor)))
        }
    }

    fn kind(&self) -> &str {
        match self {
            Self::Cursor(_) => "cursor",
            Self::Observer(_) => "observer",
        }
    }

    fn offset(&self) -> Option<u64> {
        match self {
            Self::Cursor(cursor) => Some(cursor.offset()),
            Self::Observer(observer) => observer.offset(),
        }
    }

    fn call(&mut self, source: &str, step: &Value) -> Result<Value, CursorError> {
        let call = string(&step["call"]);
        match self {
            Self::Cursor(cursor) => match call {
                "tail_records" => {
                    let max = step["max_bytes"]
                        .as_u64()
                        .map(|max| usize::try_from(max).unwrap());
                    cursor
                        .tail_records(max, step["required_key"].as_str())
                        .map(Value::Array)
                }
                "fresh_records" => cursor.fresh_records().map(Value::Array),
                "latest_queued_prompt" => cursor.latest_queued_prompt().map(|prompt| {
                    json!(
                        prompt
                            .map(|(id, at)| (id, at.to_rfc3339_opts(SecondsFormat::AutoSi, false)))
                    )
                }),
                "latest_local_command_at" => cursor
                    .latest_local_command_at()
                    .map(|at| json!(at.map(|at| at.to_rfc3339_opts(SecondsFormat::AutoSi, false)))),
                "saw_fresh_compacted" => cursor.saw_fresh_compacted(source).map(Value::Bool),
                other => panic!("unknown cursor call {other}"),
            },
            Self::Observer(observer) => Ok(match call {
                "observe" => json!(observer.observe()),
                "delivery_turn_recorded" => json!(observer.delivery_turn_recorded()),
                other => panic!("unknown observer call {other}"),
            }),
        }
    }
}

fn check_cursor_error(error: &CursorError, expected: &Value, label: &str) {
    assert_eq!(expected["error"], "TranscriptObservationError", "{label}");
    let message = string(&expected["message"]);
    let prefix = match error {
        CursorError::Unavailable => "Transcript cursor not available",
        CursorError::NoPath => "session has no transcript path",
        CursorError::Open(_) => "transcript is unavailable",
        CursorError::Read(_) => "transcript became unavailable",
        CursorError::Replaced => "transcript was replaced",
        CursorError::Truncated => "transcript was truncated",
    };
    assert!(
        message.starts_with(prefix),
        "{label}: expected {message}, got {error}"
    );
    if message.contains("No such file or directory") {
        assert!(
            matches!(error, CursorError::Open(io) | CursorError::Read(io) if io.kind() == std::io::ErrorKind::NotFound),
            "{label}: expected a missing file, got {error}"
        );
    }
}

fn replay_cursor(document: &str, id: &str) {
    let case = fixture_case(document, id);
    let source = case["cli_format"].as_str().unwrap_or("claude");
    let scenarios = array(&case["scenarios"]);
    let expected_scenarios = array(&case["expect"]["scenarios"]);
    assert_eq!(scenarios.len(), expected_scenarios.len(), "{id}");
    for (scenario, expected) in scenarios.iter().zip(expected_scenarios) {
        let label = format!("{id}/{}", string(&scenario["name"]));
        assert_eq!(scenario["name"], expected["name"], "{label}");
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        prepare_files(root, &scenario["files"]);
        let path = scenario["transcript"]
            .as_str()
            .map(|name| fixture_path(root, name));
        let mut subject = match CursorSubject::open(scenario, path.as_deref()) {
            Ok(Some(subject)) => {
                assert_eq!(
                    json!(subject.kind()),
                    expected["opened"],
                    "{label}: open outcome"
                );
                subject
            }
            Ok(None) => {
                assert!(
                    expected["opened"].is_null(),
                    "{label}: expected {}",
                    expected["opened"]
                );
                continue;
            }
            Err(error) => {
                assert!(
                    expected["opened"].is_object(),
                    "{label}: expected {}, got {error}",
                    expected["opened"]
                );
                check_cursor_error(&error, &expected["opened"], &label);
                continue;
            }
        };
        let steps = array(&scenario["steps"]);
        let answers = array(&expected["steps"]);
        assert_eq!(steps.len(), answers.len(), "{label}");
        for (step, expected) in steps.iter().zip(answers) {
            assert_eq!(step, &expected["step"], "{label}: fixture input");
            if change_file(root, path.as_deref(), step) {
                continue;
            }
            match subject.call(source, step) {
                Ok(answer) => assert_eq!(answer, expected["answer"], "{label}: {}", step["call"]),
                Err(error) => {
                    assert!(
                        expected["answer"].is_object(),
                        "{label}: expected {}, got {error}",
                        expected["answer"]
                    );
                    check_cursor_error(&error, &expected["answer"], &label);
                }
            }
            assert_eq!(
                json!(subject.offset()),
                expected["offset"],
                "{label}: cursor offset"
            );
        }
    }
}

macro_rules! cursor_cases {
    ($document:ident: $($case:ident),+ $(,)?) => {$(
        #[test]
        fn $case() {
            replay_cursor($document, stringify!($case));
        }
    )+};
}

cursor_cases!(CURSOR:
    cursor_tail_records_window,
    cursor_fresh_records_after_append,
    cursor_claude_queued_prompt,
    cursor_interrupt_observer_per_provider,
    cursor_turn_settled_observer_per_provider,
);

cursor_cases!(COMPACT:
    compact_boundary_codex_fresh_compacted,
    compact_boundary_droid_fresh_compacted,
);

#[test]
fn cursor_lifecycle_interrupt_from_lines() {
    let id = "cursor_lifecycle_interrupt_from_lines";
    let case = fixture_case(CURSOR, id);
    let queries = array(&case["queries"]);
    let answers = array(&case["expect"]["answers"]);
    assert_eq!(queries.len(), answers.len(), "{id}");
    for (index, (query, expected)) in queries.iter().zip(answers).enumerate() {
        assert_eq!(query, &expected["query"], "{id} query {}", index + 1);
        let lines: Vec<_> = array(&query["lines"])
            .iter()
            .map(|line| string(line).to_owned())
            .collect();
        let actual = lifecycle_interrupt_from_lines(query["source"].as_str(), &lines);
        assert_eq!(
            json!(actual),
            expected["interrupted"],
            "{id} query {}",
            index + 1
        );
    }
}

#[tokio::test]
async fn cursor_turn_interrupt_initiated() {
    let id = "cursor_turn_interrupt_initiated";
    let case = fixture_case(CURSOR, id);
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    prepare_files(root, &case["files"]);
    let queries = array(&case["queries"]);
    let answers = array(&case["expect"]["answers"]);
    assert_eq!(queries.len(), answers.len(), "{id}");
    for (index, (query, expected)) in queries.iter().zip(answers).enumerate() {
        assert_eq!(query, &expected["query"], "{id} query {}", index + 1);
        let path = query["transcript"]
            .as_str()
            .map(|name| fixture_path(root, name));
        let actual = TranscriptTurnInterrupt
            .turn_interrupt_initiated(query["source"].as_str(), path.as_deref())
            .await;
        assert_eq!(
            actual,
            Ok(expected["initiated"].as_bool().unwrap()),
            "{id} query {}",
            index + 1
        );
    }
}

struct HandoffHost(String);

impl HandoffStageHost for HandoffHost {
    fn terminal_target(&self, id: Uuid) -> BoxFut<'_, Result<HandoffTerminal, String>> {
        assert_eq!(id, support::SESSION);
        Box::pin(async {
            Ok(HandoffTerminal {
                backend: "native".into(),
                target: "fixture-pane".into(),
                live: true,
            })
        })
    }

    fn interrupt_observer_error(&self, id: Uuid, source: &str) -> Option<String> {
        assert_eq!(id, support::SESSION);
        assert_eq!(source, "codex");
        Some(self.0.clone())
    }

    fn revive_expired(&self, _id: Uuid) -> BoxFut<'_, Result<(), Value>> {
        unreachable!("active fixture cannot require revival")
    }

    fn staging_closed(&self, _machine: Uuid) -> bool {
        unreachable!("an observation refusal must precede staging")
    }

    fn web_chat_target(&self, _id: Uuid) -> Option<WebChatHandoff> {
        unreachable!("fixture is a terminal session")
    }

    fn dispatch_web_chat<'a>(
        &'a self,
        _target: Uuid,
        _session: Uuid,
        _attempt: &'a str,
        _handoff: Uuid,
    ) -> BoxFut<'a, Result<Value, String>> {
        unreachable!("fixture is a terminal session")
    }
}

#[test]
fn interrupt_observation_refusal_reaches_handoff() -> anyhow::Result<()> {
    let dir = TempDir::new()?;
    let path = dir.path().join("not-present.jsonl");
    let opened = TurnObserver::open("codex", Some(&path), TurnObservation::Interrupt);
    let refusal = match opened {
        Err(CursorError::Open(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            CursorError::Open(error).to_string()
        }
        Err(error) => panic!("expected the missing transcript refusal, got {error}"),
        Ok(_) => panic!("opened observer for a missing transcript"),
    };
    support::with_session("active", async |pool| {
        let answer = set_handoff(
            &pool,
            Some(support::SESSION),
            json!({"current_state": "Synthetic progress", "next_steps": ["Continue"]}),
            &HandoffHost(refusal.clone()),
        )
        .await?;
        assert_eq!(answer["error_code"], "interrupt_observation_unavailable");
        assert_eq!(answer["reason"], refusal);
        assert_eq!(answer["compacted"], false);
        assert_eq!(answer["continuation_pending"], false);
        Ok(())
    })
}
