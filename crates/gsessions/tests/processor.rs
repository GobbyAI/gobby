//! Dormant processor parity using local, synthetic transcripts and an in-memory owner.

#[path = "support/handoff_python.rs"]
mod python;
mod support;
#[path = "support/usage.rs"]
mod usage;

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fmt::Debug;
use std::fs::{self, OpenOptions};
use std::future::{Future, poll_fn};
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::pin::Pin;
#[cfg(unix)]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

use chrono::{DateTime, SecondsFormat, SubsecRound, TimeDelta, Utc};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::family::ConfigEpoch;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_sessions::handoff_stage::{
    HandoffStageHost, HandoffTerminal, WebChatHandoff, set_handoff,
};
use gobby_sessions::processor::{
    LiveLedger, Processor, ProcessorEvent, ProcessorHost, ProcessorSession, QuotaSignal,
    SessionFlushResult,
};
use gobby_sessions::tail_cursor::{
    CursorError, TailCursor, TurnObservation, TurnObserver, lifecycle_interrupt_from_lines,
};
use gobby_sessions::transcript_mirror::{
    Effect, MirrorError, MirrorStart, PassWaits, TranscriptMirror,
};
use gobby_sessions::transcript_processing::ModelWindows;
use gobby_sessions::transcripts::index::get_or_build_index;
use gobby_sessions::transcripts::parser::CliFormat;
use gobby_sessions::transcripts::paths::TranscriptFolders;
use serde_json::{Map, Value, json};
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
    ledger: Option<(Arc<Pool>, Windows)>,
    /// A separate pool for the first ledger request and a count of all requests.
    first_ledger: Option<(Pool, AtomicUsize)>,
    clock: Option<DateTime<Utc>>,
    /// Usage and quota in the order they arrive, in the recorded cases' form.
    effects: Mutex<Vec<Value>>,
    /// The source key and record offsets of each quota observation.
    quota: Mutex<Vec<(String, Vec<u64>)>>,
    /// The quota call to refuse once: `generation` or `observe`.
    quota_failure: Mutex<Option<&'static str>>,
    mirror: Option<FakeMirror>,
    mirror_trace: Option<Arc<Mutex<Vec<Value>>>>,
    fail_speech: bool,
    /// How far the wall clock has moved on.
    clock_ahead: Mutex<Option<TimeDelta>>,
}

/// Context windows keyed `provider/model`.
#[derive(Clone, Default)]
struct Windows(BTreeMap<String, i32>);

impl ModelWindows for Windows {
    fn context_window<'a>(&'a self, provider: &'a str, model: &'a str) -> BoxFut<'a, Option<i32>> {
        Box::pin(async move { self.0.get(&format!("{provider}/{model}")).copied() })
    }
}

impl FakeHost {
    fn refuse_quota(&self, call: &str) -> Result<(), DomainError> {
        let refused = self.quota_failure.lock().unwrap().take_if(|at| *at == call);
        refused.map_or(Ok(()), |at| {
            Err(DomainError::new(DomainErrorClass::Internal, at))
        })
    }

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
            if let Some(trace) = &self.mirror_trace
                && let Some(effect) = mirror_observation(&event)
            {
                trace.lock().unwrap().push(effect);
            }
            if self.fail_speech && matches!(event, ProcessorEvent::Speech { .. }) {
                return Err(DomainError::new(
                    DomainErrorClass::Internal,
                    "synthetic speech failure",
                ));
            }
            if self.omit_session_events {
                return Ok(());
            }
            if let ProcessorEvent::Usage(frame) = &event
                && frame["type"] == "token_event"
            {
                self.effects
                    .lock()
                    .unwrap()
                    .push(json!({"effect": "usage", "batch": [{
                        "input_tokens": frame["input_tokens"],
                        "output_tokens": frame["output_tokens"],
                        "cache_creation_tokens": frame["cache_creation_tokens"],
                        "cache_read_tokens": frame["cache_read_tokens"],
                    }]}));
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

    fn transcript_mirror(&self) -> Option<&dyn TranscriptMirror> {
        self.mirror
            .as_ref()
            .map(|mirror| mirror as &dyn TranscriptMirror)
    }

    fn ledger(&self) -> Option<LiveLedger<'_>> {
        let (pool, windows) = self.ledger.as_ref()?;
        let pool: &Pool = match &self.first_ledger {
            Some((first, requests)) if requests.fetch_add(1, Ordering::Relaxed) == 0 => first,
            _ => pool,
        };
        Some(LiveLedger { pool, windows })
    }

    fn wall_clock(&self) -> DateTime<Utc> {
        let now = self.clock.unwrap_or_else(Utc::now);
        self.clock_ahead
            .lock()
            .unwrap()
            .map_or(now, |ahead| now + ahead)
    }

    fn reads_quota(&self, provider: &str, signal: &QuotaSignal) -> bool {
        provider == "codex"
            && signal
                .record
                .get("payload")
                .is_some_and(|payload| payload["rate_limits"].is_object())
    }

    fn turn_generation(&self, _: Uuid) -> BoxFut<'_, Result<i64, DomainError>> {
        Box::pin(async { self.refuse_quota("generation").map(|()| 3) })
    }

    fn observe_quota<'a>(
        &'a self,
        provider: &'a str,
        source_key: String,
        signals: Vec<QuotaSignal>,
    ) -> BoxFut<'a, Result<(), DomainError>> {
        Box::pin(async move {
            self.refuse_quota("observe")?;
            let newest = signals.last().expect("an observation has a reading");
            let used = &newest.record["payload"]["rate_limits"]["primary"]["used_percent"];
            self.effects
                .lock()
                .unwrap()
                .push(json!({"effect": "quota", "provider": provider, "used": [used]}));
            let cursors = signals.iter().map(|signal| signal.cursor).collect();
            self.quota.lock().unwrap().push((source_key, cursors));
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
async fn liveness_retirement_only_removes_the_observed_registration() {
    let dir = TempDir::new().unwrap();
    let original = dir.path().join("original.jsonl");
    let replacement = dir.path().join("replacement.jsonl");
    let host = Arc::new(FakeHost::default());
    host.own(SESSION, Some(original.clone()), "claude");
    let processor = Processor::new(host.clone(), dir.path().join("cache"));
    assert!(processor.registration_snapshot(SESSION).is_none());
    processor
        .register(SESSION, &original, "claude")
        .await
        .unwrap();
    let snapshot = processor.registration_snapshot(SESSION).unwrap();

    host.own(SESSION, Some(replacement.clone()), "claude");
    processor
        .register(SESSION, &replacement, "claude")
        .await
        .unwrap();
    assert!(!processor.unregister_if_current(&snapshot));
    assert_eq!(
        processor.state(SESSION).unwrap().transcript_path,
        replacement
    );

    let current = processor.registration_snapshot(SESSION).unwrap();
    assert!(processor.unregister_if_current(&current));
    assert!(processor.state(SESSION).is_none());
    assert!(!processor.unregister_if_current(&current));
}

#[tokio::test]
async fn liveness_retirement_preserves_a_suspended_replacement() {
    let dir = TempDir::new().unwrap();
    let original = dir.path().join("original.jsonl");
    let replacement = dir.path().join("replacement.jsonl");
    let host = Arc::new(FakeHost::default());
    host.own(SESSION, Some(original.clone()), "claude");
    let processor = Processor::new(host.clone(), dir.path().join("cache"));
    processor
        .register(SESSION, &original, "claude")
        .await
        .unwrap();
    let snapshot = processor.registration_snapshot(SESSION).unwrap();

    host.own(SESSION, Some(replacement.clone()), "claude");
    let release = host.suspend_lookup();
    let mut registration = std::pin::pin!(processor.register(SESSION, &replacement, "claude"));
    assert!(poll_once(registration.as_mut()).await.is_pending());
    assert!(processor.unregister_if_current(&snapshot));
    assert!(processor.state(SESSION).is_none());
    release.send(()).unwrap();
    registration.await.unwrap();
    assert_eq!(
        processor.state(SESSION).unwrap().transcript_path,
        replacement
    );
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
    files_ending(dir, ".gobby-index.json")
}

fn files_ending(dir: &Path, suffix: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(files_ending(&path, suffix));
        } else if path.to_string_lossy().ends_with(suffix) {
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
            host.take_events()
                .into_iter()
                .filter(|event| !matches!(
                    event,
                    ProcessorEvent::Speech { .. } | ProcessorEvent::SessionMessage { .. }
                ))
                .collect::<Vec<_>>(),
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
    assert!(replay_processor(PROCESSOR, "processor_interrupt_reduction").await > 0);
    assert!(replay_processor(PROCESSOR, "processor_complete_turn_outcomes").await > 0);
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
    assert_eq!(json!(actual.stats), expected["stats"], "{label}: stats");
    assert_eq!(
        json!(actual.caught_up),
        expected["quota_caught_up"],
        "{label}: caught up"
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
        .filter_map(|event| {
            Some(match event {
                ProcessorEvent::Revive(id) => ("revive_expired_terminal_session", *id, None),
                ProcessorEvent::Touch(id) => ("touch", *id, None),
                ProcessorEvent::EndInterruptedTurn {
                    session_id,
                    source,
                    cursor,
                } => ("end_turn", *session_id, Some((source.as_str(), *cursor))),
                ProcessorEvent::Usage(frame) => {
                    panic!("{label}: a frame without a ledger: {frame}")
                }
                ProcessorEvent::SessionUpdated(_) | ProcessorEvent::ActivityLineChanged(_) => {
                    panic!("{label}: a session change without a ledger: {event:?}")
                }
                ProcessorEvent::Speech { .. } | ProcessorEvent::SessionMessage { .. } => {
                    return None;
                }
            })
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

async fn replay_processor(document: &str, id: &str) -> usize {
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
    steps.len()
}

macro_rules! processor_cases {
    ($($case:ident),+ $(,)?) => {$(
        #[tokio::test]
        async fn $case() {
            assert!(replay_processor(PROCESSOR, stringify!($case)).await > 0);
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
    assert!(replay_processor(COMPACT, "compact_boundary_reconcile").await > 0);
}

enum CursorSubject {
    Cursor(TailCursor),
    Observer(TurnObserver),
}

/// Every source's transcripts under `root`.
fn folders_at(root: &Path) -> TranscriptFolders {
    let mut config = ConfigEpoch::unpublished();
    let values = Arc::make_mut(&mut config.active_values);
    for source in ["claude", "codex", "droid", "grok", "agy"] {
        values.insert(
            format!("session_lifecycle.{source}_transcript_dir"),
            json!(root),
        );
    }
    TranscriptFolders::new(root, Some(&config))
}

impl CursorSubject {
    fn open(
        root: &Path,
        source: &str,
        scenario: &Value,
        path: Option<&Path>,
    ) -> Result<Option<Self>, CursorError> {
        let folders = folders_at(root);
        if let Some(observer) = scenario["observer"].as_str() {
            let observation = match observer {
                "interrupt" => TurnObservation::Interrupt,
                "turn_settled" => TurnObservation::Settled,
                other => panic!("unknown observer {other}"),
            };
            TurnObserver::open(&folders, string(&scenario["source"]), path, observation)
                .map(|observer| observer.map(Self::Observer))
        } else {
            TailCursor::at_eof(&folders, source, path).map(|cursor| Some(Self::Cursor(cursor)))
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
        CursorError::Refused => "transcript is outside its source's folder",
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
        let mut subject = match CursorSubject::open(root, source, scenario, path.as_deref()) {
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

/// Writes one JSON record per line, creating the file's folders.
#[cfg(unix)]
fn write_records(path: &Path, records: &[Value]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let lines: String = records.iter().map(|record| format!("{record}\n")).collect();
    fs::write(path, lines).unwrap();
}

#[cfg(unix)]
fn append_record(path: &Path, record: &Value) {
    let mut file = OpenOptions::new().append(true).open(path).unwrap();
    writeln!(file, "{record}").unwrap();
}

#[cfg(unix)]
#[test]
fn cursor_opens_only_a_transcript_of_its_sources_own_root() {
    let home = TempDir::new().unwrap();
    let folders = TranscriptFolders::new(home.path(), None);
    let projects = home.path().join(".claude/projects");
    let ordinary = projects.join("project/session.jsonl");
    let codex = home.path().join(".codex/sessions/rollout-session.jsonl");
    let outside = home.path().join("elsewhere/session.jsonl");
    for path in [&ordinary, &codex, &outside] {
        write_records(path, &[json!({"type": "user"})]);
    }
    let link = |target: &Path, name: &str| {
        let link = projects.join(name);
        std::os::unix::fs::symlink(target.parent().unwrap(), &link).unwrap();
        link.join("session.jsonl")
    };
    let (linked_in, linked_out) = (link(&ordinary, "in"), link(&outside, "out"));
    let droid = home.path().join(".factory/sessions");
    fs::create_dir(droid.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&projects, &droid).unwrap();
    let linked_root = droid.join("project/session.jsonl");
    assert!(linked_root.is_file(), "the root leads to a transcript");
    let cases = [
        ("an ordinary file", "claude", &ordinary, "opened"),
        ("a folder linked inside", "claude", &linked_in, "opened"),
        ("a folder linked out", "claude", &linked_out, "refused"),
        ("a file outside", "claude", &outside, "refused"),
        ("another source's root", "claude", &codex, "refused"),
        ("a source without its root", "grok", &ordinary, "refused"),
        ("an unknown source", "unknown", &ordinary, "refused"),
        ("a root that is a link", "droid", &linked_root, "refused"),
    ];
    let actual = cases.map(|(name, source, path, _)| {
        let outcome = match TailCursor::at_eof(&folders, source, Some(path)) {
            Ok(_) => "opened",
            Err(CursorError::Refused) => "refused",
            Err(_) => "another error",
        };
        (name, outcome)
    });
    assert_eq!(actual, cases.map(|(name, .., outcome)| (name, outcome)));
}

#[cfg(unix)]
#[test]
fn cursor_stays_in_the_folder_it_opened() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().join("root");
    let folder = root.join("day");
    let other = dir.path().join("other");
    let path = folder.join("session.jsonl");
    let record = |text: &str| json!({"type": "user", "text": text});
    write_records(&path, &[record("history")]);
    write_records(&other.join("session.jsonl"), &vec![record("foreign"); 8]);
    let mut cursor = TailCursor::at_eof(&folders_at(&root), "claude", Some(&path)).unwrap();
    append_record(&path, &record("appended"));

    fs::rename(&folder, dir.path().join("moved")).unwrap();
    std::os::unix::fs::symlink(&other, &folder).unwrap();
    let fresh = cursor.fresh_records().map_err(|error| error.to_string());
    let tail = cursor
        .tail_records(None, None)
        .map_err(|error| error.to_string());
    assert_eq!(
        (fresh, tail),
        (
            Ok(vec![record("appended")]),
            Ok(vec![record("history"), record("appended")])
        )
    );
}

/// Guard: a folder linked inside the root is read, and a changed file is still noticed there.
#[cfg(unix)]
#[test]
fn cursor_reads_a_folder_linked_inside_the_root_and_notices_a_changed_file() {
    let dir = TempDir::new().unwrap();
    let folder = dir.path().join("day");
    let file = folder.join("session.jsonl");
    write_records(&file, &[json!({"n": 1})]);
    let linked = dir.path().join("linked");
    std::os::unix::fs::symlink(&folder, &linked).unwrap();
    let path = linked.join("session.jsonl");
    let folders = folders_at(dir.path());
    let open = || TailCursor::at_eof(&folders, "claude", Some(&path)).unwrap();

    let mut cursor = open();
    append_record(&file, &json!({"n": 2}));
    assert_eq!(cursor.fresh_records().unwrap(), [json!({"n": 2})]);

    let replacement = folder.join("replacement");
    write_records(&replacement, &[json!({"n": 3}), json!({"n": 4})]);
    fs::rename(&replacement, &file).unwrap();
    assert!(matches!(cursor.fresh_records(), Err(CursorError::Replaced)));

    let mut cursor = open();
    OpenOptions::new()
        .write(true)
        .open(&file)
        .unwrap()
        .set_len(1)
        .unwrap();
    assert!(matches!(
        cursor.fresh_records(),
        Err(CursorError::Truncated)
    ));
}

#[cfg(unix)]
#[test]
fn grok_turns_come_only_from_the_transcripts_own_folder() {
    let home = TempDir::new().unwrap();
    let folders = TranscriptFolders::new(home.path(), None);
    let folder = home.path().join(".grok/sessions/project/session");
    let other = home.path().join("elsewhere");
    let path = folder.join("updates.jsonl");
    for (folder, turn) in [(&folder, "turn_started"), (&other, "turn_ended")] {
        write_records(&folder.join("updates.jsonl"), &[json!({})]);
        write_records(&folder.join("events.jsonl"), &[json!({"type": turn})]);
    }
    let open = || TurnObserver::open(&folders, "grok", Some(&path), TurnObservation::Settled);
    let mut observer = open().unwrap().expect("Grok records its turns");
    assert_eq!(observer.observe(), Some(false), "control");

    fs::rename(&folder, home.path().join("moved")).unwrap();
    std::os::unix::fs::symlink(&other, &folder).unwrap();
    let reopened = open().map(|observer| observer.is_some());
    assert_eq!(
        (
            observer.observe(),
            matches!(reopened, Err(CursorError::Refused))
        ),
        (Some(false), true),
        "the open observer's answer, then whether a new one is refused"
    );
}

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
    let opened = TurnObserver::open(
        &folders_at(dir.path()),
        "codex",
        Some(&path),
        TurnObservation::Interrupt,
    );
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

/// Python's processor over the same steps. It leaves one entry per step: the usage frames it
/// sent, every notice about the session in the order sent and the stored rows.
const PYTHON_LIVE: &str = r#"
import asyncio
import json
import os
import sys
import tempfile
from pathlib import Path

job = json.loads(sys.argv[1])
home = None if "home" in job else tempfile.TemporaryDirectory()
os.environ["GOBBY_HOME"] = str(Path(job["home"] if home is None else home.name).resolve())
os.environ["GOBBY_LOGGING_DIR"] = os.environ["GOBBY_HOME"]

from gobby.llm import context_windows
from gobby.providers.capabilities.resolve import ContextResolution, ContextSource
from gobby.sessions.processor import SessionMessageProcessor
from gobby.sessions.transcript_index_sidecar import discard_index_sidecar
from gobby.storage.hub.postgres import PostgresHubDatabase
from gobby.storage.sessions import SessionManager

session = os.environ["SES2_FIXTURE_SESSION"]
path = Path(job["path"])


class Windows:
    def resolve_context(self, provider, model, *, caller_override=None, route_override=None):
        if route_override:
            return ContextResolution(route_override, ContextSource.ROUTE_OVERRIDE)
        window = job["windows"].get(f"{provider}/{model}")
        source = ContextSource.UNKNOWN if window is None else ContextSource.PROVIDER_MATRIX
        return ContextResolution(window, source)


class Socket:
    def __init__(self):
        self.frames = []
        self.notices = []

    async def broadcast_token_event(self, payload):
        frame = json.loads(json.dumps(payload, default=lambda v: v.isoformat()))
        self.frames.append(frame)
        self.notices.append([frame["type"], frame.get("session_id")])

    def session_changed(self, event, session_id):
        self.notices.append([event, session_id])

    broadcast_session_usage_updated = broadcast_token_event

    async def broadcast(self, *args, **kwargs):
        pass


context_windows._get_capability_resolver = lambda db=None: Windows()
db = PostgresHubDatabase(os.environ["DATABASE_URL"])


def start(socket):
    manager = SessionManager(db)
    manager.register_session_change_listener(socket.session_changed)
    return SessionMessageProcessor(db, websocket_server=socket, session_manager=manager)


def read(query):
    with db.transaction() as conn:
        row = conn.execute(query.replace("$1", f"'{session}'")).fetchone()
        # The database layer hands a JSON column back as text.
        return json.loads(next(iter(row.values())))


async def main():
    socket = Socket()
    processor = start(socket)
    trace = []
    for step, *values in job["steps"]:
        if step == "register":
            processor.register_session(session, str(path), source=job["source"])
        elif step == "pass":
            await processor._process_session(session, str(path))
        elif step == "restart":
            processor = start(socket)
        elif step == "forget":
            discard_index_sidecar(str(path))
        elif step == "append":
            with (path.parent / values[0]).open("a") as transcript:
                transcript.write(values[1])
        elif step == "write":
            (path.parent / values[0]).write_text(values[1])
        else:
            with db.transaction() as conn:
                conn.execute(values[0])
        stored = {**read(job["state"]), **read(job["extra"])}
        trace.append({"frames": socket.frames, "notices": socket.notices, "stored": stored})
        socket.frames = []
        socket.notices = []
    return trace


try:
    db.open()
    print(json.dumps(asyncio.run(main())))
finally:
    db.close()
"#;

/// The columns only a live pass changes.
const LIVE_STATE: &str = "SELECT jsonb_build_object('effort', reasoning_effort,
    'status_line', status_line) FROM sessions WHERE id = $1";

const OPUS: &str = "claude-opus-4-8";

/// One session, its files and the steps both processors take. The first file is the transcript.
struct Live {
    source: &'static str,
    model: Option<&'static str>,
    context_window: Option<i32>,
    windows: BTreeMap<String, i32>,
    files: Vec<(&'static str, String)>,
    steps: Vec<Value>,
}

impl Live {
    fn claude(records: &[Value], steps: Vec<Value>) -> Self {
        Self {
            source: "claude",
            model: Some(OPUS),
            context_window: Some(200_000),
            windows: BTreeMap::new(),
            files: vec![("live.jsonl", usage::lines(records))],
            steps,
        }
    }

    fn write(&self, folder: &Path) -> anyhow::Result<PathBuf> {
        for (name, content) in &self.files {
            let path = folder.join(name);
            fs::create_dir_all(path.parent().unwrap())?;
            fs::write(path, content)?;
        }
        Ok(folder.join(self.files[0].0))
    }

    /// Starts the stored session over, without events, runs or totals.
    async fn store(&self, pool: &Pool) -> anyhow::Result<()> {
        let client = pool.get().await?;
        client
            .execute("DELETE FROM sessions WHERE id = $1", &[&support::SESSION])
            .await?;
        client
            .execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num,
                     status, model, context_window, last_activity)
                 VALUES ($1, 'fixture-session', $2, $3, $4, 9, 'active', $5, $6, '2020-01-01Z')",
                &[
                    &support::SESSION,
                    &support::MACHINE,
                    &self.source,
                    &support::PROJECT,
                    &self.model,
                    &self.context_window,
                ],
            )
            .await?;
        Ok(())
    }

    fn host(&self, pool: &Arc<Pool>, path: &Path) -> Arc<FakeHost> {
        let host = Arc::new(FakeHost {
            roots: Some(vec![path.parent().unwrap().to_path_buf()]),
            ledger: Some((pool.clone(), Windows(self.windows.clone()))),
            ..FakeHost::default()
        });
        host.own(support::SESSION, Some(path.to_path_buf()), self.source);
        host
    }

    async fn run(
        &self,
        pool: &Arc<Pool>,
        url: &str,
        path: &Path,
        steps: &[Value],
    ) -> anyhow::Result<Vec<Value>> {
        let cache = TempDir::new()?;
        let host = self.host(pool, path);
        let mut processor = Processor::new(host.clone(), cache.path().to_path_buf());
        let mut trace = Vec::new();
        for step in steps {
            let file = || path.with_file_name(string(&step[1]));
            match string(&step[0]) {
                "register" => {
                    let registered = processor.register(support::SESSION, path, self.source);
                    observed(registered.await, "register");
                }
                "pass" => {
                    observed(processor.process(support::SESSION, false).await, "pass");
                }
                "restart" => {
                    processor = Processor::new(host.clone(), cache.path().to_path_buf());
                }
                "forget" => {
                    for sidecar in index_sidecars(cache.path()) {
                        fs::remove_file(sidecar)?;
                    }
                }
                "append" => {
                    let mut file = OpenOptions::new().append(true).open(file())?;
                    file.write_all(string(&step[2]).as_bytes())?;
                }
                "write" => fs::write(file(), string(&step[2]))?,
                _ => as_owner(url, string(&step[1])).await?,
            }
            let events = host.take_events();
            let stored = stored(pool).await?;
            let (frames, notices) = (frames(&events), notices(&events));
            trace.push(json!({"frames": frames, "notices": notices, "stored": stored}));
        }
        Ok(trace)
    }

    /// [`Self::noticed`] without the notices.
    fn traces(&self) -> anyhow::Result<(Vec<Value>, Vec<Value>)> {
        let (python, ours) = self.noticed()?;
        let quiet = |trace: Vec<Value>| {
            let quiet = |mut entry: Value| {
                entry.as_object_mut().map(|entry| entry.remove("notices"));
                entry
            };
            trace.into_iter().map(quiet).collect()
        };
        Ok((quiet(python), quiet(ours)))
    }

    /// Both traces, Python's first. In between, a first start of our processor reads the
    /// transcript again over the rows that Python left.
    fn noticed(&self) -> anyhow::Result<(Vec<Value>, Vec<Value>)> {
        support::with_fixture("active", async |pool, url| {
            let pool = Arc::new(pool);
            let folder = TempDir::new()?;
            let path = self.write(&folder.path().canonicalize()?)?;
            self.store(&pool).await?;
            let python = python::run(
                url,
                PYTHON_LIVE,
                &json!({"path": path, "source": self.source, "windows": self.windows,
                    "steps": self.steps, "state": usage::STATE, "extra": LIVE_STATE}),
            )?;
            let python = array(&python).iter().cloned().map(undated).collect();

            let ledger = |state: &Value| {
                let totals = state["session"]["usage"].clone();
                [totals, state["events"].clone(), state["runs"].clone()]
            };
            let left = ledger(&stored(&pool).await?);
            // Two passes reach the end of every transcript here.
            let start = [json!(["register"]), json!(["pass"]), json!(["pass"])];
            let replay = self.run(&pool, url, &path, &start).await?;
            let announced = replay.iter().flat_map(frame_kinds);
            assert_eq!(
                announced.filter(|kind| *kind == "token_event").count(),
                0,
                "a first start announces no stored event again"
            );
            assert_eq!(
                ledger(&stored(&pool).await?),
                left,
                "a first start over Python's rows"
            );

            self.write(path.parent().unwrap())?;
            self.store(&pool).await?;
            let ours = self.run(&pool, url, &path, &self.steps).await?;
            Ok((python, ours.into_iter().map(undated).collect()))
        })
    }
}

/// A frame without an event of its own carries the time it was sent, which no two runs share.
fn undated(mut entry: Value) -> Value {
    let recent = Utc::now() - TimeDelta::hours(1);
    for frame in entry["frames"].as_array_mut().into_iter().flatten() {
        let sent = frame["updated_at"].as_str().map(str::to_owned);
        if sent.is_some_and(|sent| sent.parse::<DateTime<Utc>>().unwrap() > recent) {
            frame["updated_at"] = json!("when sent");
        }
    }
    entry
}

async fn stored(pool: &Pool) -> anyhow::Result<Value> {
    let mut state = usage::state(pool).await?;
    let client = pool.get().await?;
    let extra: Value = client
        .query_one(LIVE_STATE, &[&support::SESSION])
        .await?
        .get(0);
    for key in ["effort", "status_line"] {
        state[key] = extra[key].clone();
    }
    Ok(state)
}

fn frames(events: &[ProcessorEvent]) -> Vec<Value> {
    events
        .iter()
        .filter_map(|event| match event {
            ProcessorEvent::Usage(frame) => Some(frame.clone()),
            _ => None,
        })
        .collect()
}

/// The frames and session changes, named as Python sends them, in the order sent.
fn notices(events: &[ProcessorEvent]) -> Vec<Value> {
    events
        .iter()
        .filter_map(|event| match event {
            ProcessorEvent::Usage(frame) => Some(json!([frame["type"], frame["session_id"]])),
            ProcessorEvent::SessionUpdated(id) => Some(json!(["session_updated", id])),
            ProcessorEvent::ActivityLineChanged(id) => {
                Some(json!(["session_activity_line_changed", id]))
            }
            _ => None,
        })
        .collect()
}

/// How many notices of `kind` each step sent.
fn noticed(trace: &[Value], kind: &str) -> Vec<usize> {
    let count = |entry: &Value| {
        let notices = array(&entry["notices"]).iter();
        notices.filter(|notice| notice[0] == kind).count()
    };
    trace.iter().map(count).collect()
}

fn notice_kinds(entry: &Value) -> Vec<&str> {
    let notices = array(&entry["notices"]).iter();
    notices.map(|notice| string(&notice[0])).collect()
}

fn frame_kinds(entry: &Value) -> Vec<&str> {
    let frames = array(&entry["frames"]).iter();
    frames.map(|frame| string(&frame["type"])).collect()
}

fn event_ids(stored: &Value) -> Vec<&str> {
    let events = array(&stored["events"]).iter();
    events.map(|event| string(&event["message_id"])).collect()
}

/// The stored occupancy after each step.
fn occupancies(trace: &[Value]) -> Vec<Option<i64>> {
    let used = |entry: &Value| entry["stored"]["session"]["context"][0].as_i64();
    trace.iter().map(used).collect()
}

fn yesterday() -> DateTime<Utc> {
    (Utc::now() - TimeDelta::days(1)).trunc_subsecs(0)
}

fn user(id: &str, text: &str) -> Value {
    json!({"type": "user", "uuid": id, "timestamp": usage::stamp(yesterday()),
        "message": {"role": "user", "content": text}})
}

fn call(id: &str, input: i64, cached: i64) -> Value {
    let tokens = json!({"input_tokens": input, "output_tokens": 2,
        "cache_read_input_tokens": cached, "cache_creation_input_tokens": 3});
    usage::claude_call(id, yesterday(), OPUS, &format!("Text of {id}."), tokens)
}

fn append(record: &Value) -> Value {
    json!(["append", "live.jsonl", format!("{record}\n")])
}

/// The pool's role may change no schema, so a trigger needs the owner's connection.
async fn as_owner(url: &str, sql: &str) -> anyhow::Result<()> {
    let (url, sql) = (url.to_owned(), sql.to_owned());
    tokio::task::spawn_blocking(move || {
        Ok(connect_readwrite_without_grant(&url)?.batch_execute(&sql)?)
    })
    .await?
}

/// Makes the database refuse a write until [`allow`].
fn refuse(write: &str, when: &str) -> String {
    format!(
        "CREATE OR REPLACE FUNCTION refuse_write() RETURNS trigger LANGUAGE plpgsql AS
             $$ BEGIN RAISE EXCEPTION 'synthetic refusal'; END $$;
         CREATE TRIGGER refuse_write BEFORE {write} FOR EACH ROW WHEN ({when})
             EXECUTE FUNCTION refuse_write();"
    )
}

fn allow(table: &str) -> String {
    format!("DROP TRIGGER refuse_write ON {table};")
}

#[test]
fn live_claude_usage_matches_python() -> anyhow::Result<()> {
    let mut first = call("msg-1", 10, 5);
    first["effort"] = json!("high");
    let compacted = json!({"type": "system", "subtype": "compact_boundary", "uuid": "compact-1",
        "timestamp": usage::stamp(yesterday()), "content": "Conversation compacted",
        "compactMetadata": {"trigger": "auto", "postTokens": 50}});
    // The second record of msg-1 is stored no second time, yet it shows the newer occupancy.
    let live = Live::claude(
        &[user("user-1", "hi"), first, call("msg-1", 10, 40)],
        vec![
            json!(["register"]),
            json!(["pass"]),
            append(&call("msg-2", 20, 60)),
            json!(["pass"]),
            append(&compacted),
            json!(["pass"]),
        ],
    );
    let (python, ours) = live.traces()?;
    assert_eq!(event_ids(&python[5]["stored"]), ["msg-1", "msg-2"]);
    assert_eq!(python[1]["stored"]["effort"], "high");
    assert_eq!(
        occupancies(&python),
        [None, Some(53), Some(53), Some(83), Some(83), Some(50)]
    );
    assert_eq!(
        frame_kinds(&python[1]),
        ["token_event", "session_usage_updated"]
    );
    assert_eq!(ours, python);
    Ok(())
}

#[test]
fn live_codex_usage_matches_python() -> anyhow::Result<()> {
    let at = usage::stamp(yesterday());
    let call = |total: i64, input: i64| {
        json!({"timestamp": at, "type": "event_msg", "payload": {"type": "token_count", "info": {
            "model_context_window": 258_400,
            "total_token_usage": {"input_tokens": total, "output_tokens": 10},
            "last_token_usage": {"input_tokens": input, "cached_input_tokens": 400,
                "output_tokens": 10}}}})
    };
    let turn = json!({"timestamp": at, "type": "turn_context",
        "payload": {"model": "gpt-5.5", "effort": "medium"}});
    let live = Live {
        source: "codex",
        model: None,
        context_window: None,
        ..Live::claude(
            &[turn, call(1_000, 1_000)],
            vec![
                json!(["register"]),
                json!(["pass"]),
                append(&call(2_500, 1_500)),
                json!(["pass"]),
            ],
        )
    };
    let (python, ours) = live.traces()?;
    assert_eq!(python[3]["stored"]["session"]["context_window"], 258_400);
    assert_eq!(event_ids(&python[3]["stored"]).len(), 2);
    assert_eq!(ours, python);
    Ok(())
}

#[test]
fn grok_occupancy_keeps_the_peak_of_its_epoch() -> anyhow::Result<()> {
    let at = yesterday();
    let update = |id: &str, occupancy: i64, update: Value| {
        json!({"timestamp": at.timestamp(), "method": "_x.ai/session/update", "params": {
            "sessionId": "grok-session",
            "_meta": {"eventId": id, "modelId": "grok-4",
                "agentTimestampMs": at.timestamp_millis(), "totalTokens": occupancy},
            "update": update}})
    };
    let turn = |id: &str, occupancy| {
        let turn = json!({"sessionUpdate": "turn_completed", "prompt_id": id,
            "usage": {"inputTokens": 100, "outputTokens": 20, "modelCalls": 3}});
        update(id, occupancy, turn)
    };
    let compaction = json!({"sessionUpdate": "auto_compact_completed", "tokens_after": 100});
    let pass = || json!(["pass"]);
    let live = Live {
        source: "grok",
        model: Some("grok-4"),
        context_window: None,
        windows: BTreeMap::from([("grok/grok-4".to_owned(), 256_000)]),
        // The usage of a whole turn says nothing about the current occupancy.
        ..Live::claude(
            &[turn("turn-1", 0)],
            vec![
                json!(["register"]),
                pass(),
                append(&turn("turn-2", 900)),
                pass(),
                append(&turn("turn-3", 500)),
                pass(),
                append(&update("compact-1", 100, compaction)),
                pass(),
                append(&turn("turn-4", 300)),
                pass(),
            ],
        )
    };
    let (python, ours) = live.traces()?;
    let passes: Vec<_> = occupancies(&python)
        .into_iter()
        .skip(1)
        .step_by(2)
        .collect();
    assert_eq!(passes, [None, Some(900), Some(900), Some(100), Some(300)]);
    assert_eq!(ours, python);
    Ok(())
}

#[test]
fn droid_occupancy_is_only_what_droid_reports() -> anyhow::Result<()> {
    let message = |id: &str| {
        json!({"type": "message", "id": id, "timestamp": usage::stamp(yesterday()),
            "message": {"role": "assistant", "content": [{"type": "text", "text": "Done."}]}})
    };
    let settings = |input: i64, last_call: Value| {
        json!({"tokenUsage": {"inputTokens": input, "outputTokens": 7},
            "lastCallTokenUsage": last_call})
        .to_string()
    };
    let last_call = json!({"inputTokens": 30, "cacheReadTokens": 3});
    let mut live = Live {
        source: "droid",
        model: Some("claude-sonnet-5-5"),
        ..Live::claude(
            &[
                json!({"type": "session_start", "id": "droid-session"}),
                message("droid-1"),
            ],
            vec![
                json!(["register"]),
                json!(["pass"]),
                json!(["write", "live.settings.json", settings(95, last_call)]),
                append(&message("droid-2")),
                json!(["pass"]),
                json!(["write", "live.settings.json", settings(95, Value::Null)]),
                append(&message("droid-3")),
                json!(["pass"]),
            ],
        )
    };
    let first = ("live.settings.json", settings(70, Value::Null));
    live.files.push(first);
    let (python, ours) = live.traces()?;
    let used = occupancies(&python);
    // Nothing was stored before the first pass, so it records the whole total, once.
    let first = &python[1]["stored"];
    assert_eq!(event_ids(first), ["droid-1"]);
    assert_eq!(first["session"]["usage"], json!([70, 7, 0, 0]));
    // The last record carries no reading, so the known one stands.
    assert_eq!([used[1], used[4], used[7]], [None, Some(33), Some(33)]);
    assert_eq!(ours, python);
    Ok(())
}

#[test]
fn a_live_agy_pass_stores_counts_but_no_window() -> anyhow::Result<()> {
    let reply = json!({"step_index": 2, "source": "MODEL", "type": "PLANNER_RESPONSE",
        "status": "DONE", "created_at": usage::stamp(yesterday()), "content": "Done."});
    // The window is known, yet an AGY reply names no usage, model or window, so a live pass
    // leaves it to the read at the session's end.
    let live = Live {
        source: "agy",
        model: Some("claude-opus-4-6 (Thinking)"),
        context_window: None,
        windows: BTreeMap::from([("claude/claude-opus-4-6".to_owned(), 200_000)]),
        ..Live::claude(&[reply], vec![json!(["register"]), json!(["pass"])])
    };
    let (python, ours) = live.traces()?;
    let session = &python[1]["stored"]["session"];
    assert_eq!(session["context_window"], Value::Null);
    assert_eq!(session["counts"][0], 1);
    assert_eq!(ours, python);
    Ok(())
}

#[test]
fn a_batch_with_only_a_model_stores_only_the_model() -> anyhow::Result<()> {
    let mut reply = call("msg-1", 0, 0);
    reply["message"]["usage"] = Value::Null;
    let live = Live {
        model: None,
        ..Live::claude(&[reply], vec![json!(["register"]), json!(["pass"])])
    };
    let (python, ours) = live.traces()?;
    assert_eq!(python[1]["stored"]["session"]["model"], OPUS);
    assert_eq!(frame_kinds(&python[1]), [""; 0]);
    assert_eq!(ours, python);
    Ok(())
}

#[test]
fn a_second_read_announces_no_token_event() -> anyhow::Result<()> {
    let live = Live::claude(
        &[call("msg-1", 10, 5)],
        vec![
            json!(["register"]),
            json!(["pass"]),
            json!(["forget"]),
            json!(["restart"]),
            json!(["register"]),
            json!(["pass"]),
        ],
    );
    let (python, ours) = live.traces()?;
    assert_eq!(event_ids(&python[5]["stored"]), ["msg-1"]);
    assert_eq!(frame_kinds(&python[5]), ["session_usage_updated"]);
    assert_eq!(ours, python);
    Ok(())
}

#[test]
fn a_catch_up_shows_the_occupancy_at_the_tail() -> anyhow::Result<()> {
    let (mut first, mut last) = (call("msg-1", 10, 5), call("msg-2", 20, 60));
    first["effort"] = json!("low");
    last["effort"] = json!("high");
    let mut records = vec![first];
    records.extend((0..9).map(|n| user(&format!("filler-{n}"), &"x".repeat(1 << 20))));
    records.push(last);
    // One line longer than the first tail window, so the window has to widen.
    records.push(user("filler-9", &"x".repeat(700 << 10)));
    let live = Live::claude(
        &records,
        vec![json!(["register"]), json!(["pass"]), json!(["pass"])],
    );
    let (python, ours) = live.noticed()?;
    assert_eq!(event_ids(&python[1]["stored"]), ["msg-1"]);
    assert_eq!(python[1]["stored"]["effort"], "high");
    // The tail's effort is a change of its own, before the pass stores its text.
    assert_eq!(noticed(&python, "session_updated"), [0, 1, 0]);
    assert_eq!(occupancies(&python), [None, Some(83), Some(83)]);
    assert_eq!(event_ids(&python[2]["stored"]), ["msg-1", "msg-2"]);
    assert_eq!(ours, python);
    Ok(())
}

/// A reply whose text is that of msg-1.
fn same_text(id: &str) -> Value {
    let tokens = json!({"input_tokens": 30, "output_tokens": 2,
        "cache_read_input_tokens": 60, "cache_creation_input_tokens": 3});
    usage::claude_call(id, yesterday(), OPUS, "Text of msg-1.", tokens)
}

#[test]
fn a_pass_reports_only_an_activity_line_it_changed() -> anyhow::Result<()> {
    let status = format!(
        "UPDATE sessions SET status_line = 'Synthetic status' WHERE id = '{}'",
        support::SESSION
    );
    let live = Live::claude(
        &[call("msg-1", 10, 5)],
        vec![
            json!(["register"]),
            json!(["pass"]),
            append(&same_text("msg-2")),
            json!(["pass"]),
            json!(["sql", status]),
            append(&same_text("msg-3")),
            json!(["pass"]),
        ],
    );
    let (python, ours) = live.noticed()?;
    // The same text again changes nothing, unless a status line covers it.
    assert_eq!(
        noticed(&python, "session_activity_line_changed"),
        [0, 1, 0, 0, 0, 0, 1]
    );
    assert_eq!(noticed(&python, "session_updated"), [0; 7]);
    assert_eq!(ours, python);
    Ok(())
}

#[test]
fn a_restart_reports_the_activity_line_it_seeds() -> anyhow::Result<()> {
    let cleared = format!(
        "UPDATE sessions SET last_assistant_content = NULL WHERE id = '{}'",
        support::SESSION
    );
    let live = Live::claude(
        &[call("msg-1", 10, 5)],
        vec![
            json!(["register"]),
            json!(["pass"]),
            json!(["sql", cleared]),
            json!(["restart"]),
            json!(["register"]),
            json!(["pass"]),
        ],
    );
    let (python, ours) = live.noticed()?;
    assert_eq!(
        noticed(&python, "session_activity_line_changed"),
        [0, 1, 0, 0, 1, 0]
    );
    assert_eq!(ours, python);
    Ok(())
}

#[test]
fn a_pass_reports_only_an_effort_it_changed() -> anyhow::Result<()> {
    let effort = |mut record: Value, effort: &str| {
        record["effort"] = json!(effort);
        record
    };
    let live = Live::claude(
        &[effort(call("msg-1", 10, 5), "low")],
        vec![
            json!(["register"]),
            json!(["pass"]),
            append(&effort(call("msg-2", 20, 60), "low")),
            json!(["pass"]),
            append(&effort(call("msg-3", 30, 80), "high")),
            json!(["pass"]),
        ],
    );
    let (python, ours) = live.noticed()?;
    assert_eq!(noticed(&python, "session_updated"), [0, 1, 0, 0, 0, 1]);
    // The effort is stored with the usage, and the text after the frames.
    assert_eq!(
        notice_kinds(&python[1]),
        [
            "session_updated",
            "token_event",
            "session_usage_updated",
            "session_activity_line_changed"
        ]
    );
    assert_eq!(ours, python);
    Ok(())
}

#[test]
fn a_pass_reports_only_a_model_it_changed() -> anyhow::Result<()> {
    let unmetered = |id: &str| {
        let mut reply = call(id, 0, 0);
        reply["message"]["usage"] = Value::Null;
        reply
    };
    let live = Live {
        model: None,
        ..Live::claude(
            &[unmetered("msg-1")],
            vec![
                json!(["register"]),
                json!(["pass"]),
                append(&unmetered("msg-2")),
                json!(["pass"]),
            ],
        )
    };
    let (python, ours) = live.noticed()?;
    assert_eq!(python[1]["stored"]["session"]["model"], OPUS);
    assert_eq!(noticed(&python, "session_updated"), [0, 1, 0, 0]);
    assert_eq!(ours, python);
    Ok(())
}

#[test]
fn only_live_text_clears_a_status_line() -> anyhow::Result<()> {
    let status = format!(
        "UPDATE sessions SET status_line = 'Synthetic status' WHERE id = '{}'",
        support::SESSION
    );
    let live = Live::claude(
        &[call("msg-1", 10, 5)],
        vec![
            json!(["sql", status]),
            json!(["register"]),
            json!(["pass"]),
            append(&call("msg-2", 20, 60)),
            json!(["pass"]),
        ],
    );
    let (python, ours) = live.traces()?;
    assert_eq!(python[2]["stored"]["status_line"], "Synthetic status");
    assert_eq!(python[4]["stored"]["status_line"], Value::Null);
    assert_eq!(ours, python);
    Ok(())
}

#[test]
fn a_restart_and_a_replacement_rewrite_the_stored_counts() -> anyhow::Result<()> {
    let lost = format!(
        "UPDATE sessions SET message_count = 0, turn_count = 0 WHERE id = '{}'",
        support::SESSION
    );
    let live = Live::claude(
        &[user("user-1", "hi"), call("msg-1", 10, 5)],
        vec![
            json!(["register"]),
            json!(["pass"]),
            json!(["sql", lost]),
            json!(["restart"]),
            json!(["register"]),
            json!(["write", "live.jsonl", ""]),
            json!(["pass"]),
        ],
    );
    let (python, ours) = live.traces()?;
    let counts = |step: usize| &python[step]["stored"]["session"]["counts"];
    assert_eq!(counts(4), &json!([2, 1, 0]));
    assert_eq!(counts(6), &json!([0, 0, 0]));
    assert_eq!(ours, python);
    Ok(())
}

async fn poll_until_ledger<F: Future>(
    mut registration: Pin<&mut F>,
    requests: &AtomicUsize,
) -> Poll<F::Output> {
    let before = requests.load(Ordering::Relaxed);
    poll_fn(|cx| {
        let result = registration.as_mut().poll(cx);
        if result.is_ready() || requests.load(Ordering::Relaxed) != before {
            Poll::Ready(result)
        } else {
            Poll::Pending
        }
    })
    .await
}

#[test]
fn replaced_registration_never_overwrites_newer_counts() -> anyhow::Result<()> {
    let counts = support::with_fixture("active", async |pool, url| {
        let dir = TempDir::new()?;
        let cache = dir.path().join("cache");
        let first_path = dir.path().join("first.jsonl");
        let second_path = dir.path().join("second.jsonl");
        let mut tool_call = call("second-tool", 10, 0);
        tool_call["message"]["content"] = json!([
            {"type": "tool_use", "id": "read-example", "name": "Read",
                "input": {"file_path": "example.txt"}}
        ]);
        fs::write(
            &first_path,
            usage::lines(&[user("first-user", "First transcript")]),
        )?;
        fs::write(
            &second_path,
            usage::lines(&[
                user("second-user", "Second transcript"),
                tool_call,
                call("second-answer", 10, 0),
            ]),
        )?;

        let index_host = Arc::new(FakeHost {
            roots: Some(vec![dir.path().to_path_buf()]),
            ..FakeHost::default()
        });
        for path in [&first_path, &second_path] {
            index_host.own(support::SESSION, Some(path.clone()), "claude");
            let indexer = Processor::new(index_host.clone(), cache.clone());
            indexer.register(support::SESSION, path, "claude").await?;
            indexer.process(support::SESSION, false).await?;
        }

        let timeout = Duration::from_secs(10);
        let first_pool = Pool::build(
            url,
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-sessions-replaced-registration-fixture".into(),
                acquire_timeout: timeout,
            },
        )?;
        let host = Arc::new(FakeHost {
            roots: Some(vec![dir.path().to_path_buf()]),
            ledger: Some((Arc::new(pool), Windows::default())),
            first_ledger: Some((first_pool, AtomicUsize::new(0))),
            ..FakeHost::default()
        });
        let (first_pool, requests) = host.first_ledger.as_ref().expect("first ledger");
        let held = [first_pool.get().await?, first_pool.get().await?];
        host.own(support::SESSION, Some(first_path.clone()), "claude");
        let processor = Processor::new(host.clone(), cache);
        let mut first = std::pin::pin!(processor.register(support::SESSION, &first_path, "claude"));
        let first_result =
            tokio::time::timeout(timeout, poll_until_ledger(first.as_mut(), requests)).await?;

        host.own(support::SESSION, Some(second_path.clone()), "claude");
        let mut second =
            std::pin::pin!(processor.register(support::SESSION, &second_path, "claude"));
        let second_result =
            tokio::time::timeout(timeout, poll_until_ledger(second.as_mut(), requests)).await?;
        // Allow an independent second writer to finish once it has reached the ledger.
        let second_result = match second_result {
            Poll::Ready(result) => Poll::Ready(result),
            Poll::Pending => tokio::time::timeout(Duration::from_secs(1), second.as_mut())
                .await
                .map_or(Poll::Pending, Poll::Ready),
        };
        drop(held);

        match first_result {
            Poll::Ready(result) => result?,
            Poll::Pending => tokio::time::timeout(timeout, first.as_mut()).await??,
        }
        match second_result {
            Poll::Ready(result) => result?,
            Poll::Pending => tokio::time::timeout(timeout, second.as_mut()).await??,
        }
        let (pool, _) = host.ledger.as_ref().expect("normal ledger");
        Ok(usage::state(pool).await?["session"]["counts"].clone())
    })?;
    assert_eq!(counts, json!([3, 1, 1]));
    Ok(())
}

#[test]
fn reregistered_transcript_keeps_current_counts() -> anyhow::Result<()> {
    let counts = support::with_fixture("active", async |pool, url| {
        let dir = TempDir::new()?;
        let cache = dir.path().join("cache");
        let path = dir.path().join("live.jsonl");
        fs::write(&path, usage::lines(&[user("user-1", "Read the example")]))?;

        let timeout = Duration::from_secs(10);
        let first_pool = Pool::build(
            url,
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-sessions-replaced-registration-fixture".into(),
                acquire_timeout: timeout,
            },
        )?;
        let pool = Arc::new(pool);
        let host = Arc::new(FakeHost {
            roots: Some(vec![dir.path().to_path_buf()]),
            ledger: Some((pool.clone(), Windows::default())),
            first_ledger: Some((first_pool, AtomicUsize::new(0))),
            ..FakeHost::default()
        });
        host.own(support::SESSION, Some(path.clone()), "claude");
        let processor = Processor::new(host.clone(), cache.clone());
        processor
            .register(support::SESSION, &path, "claude")
            .await?;
        anyhow::ensure!(processor.process(support::SESSION, false).await?);
        anyhow::ensure!(
            !index_sidecars(&cache).is_empty(),
            "initial index was saved"
        );
        anyhow::ensure!(
            usage::state(&pool).await?["session"]["counts"] == json!([1, 0, 0]),
            "initial pass stored one message"
        );

        let mut tool_call = call("read-tool", 10, 0);
        tool_call["message"]["content"] = json!([
            {"type": "tool_use", "id": "read-example", "name": "Read",
                "input": {"file_path": "example.txt"}}
        ]);
        OpenOptions::new()
            .append(true)
            .open(&path)?
            .write_all(usage::lines(&[tool_call, call("read-answer", 10, 0)]).as_bytes())?;

        let (first_pool, requests) = host.first_ledger.as_ref().expect("first ledger");
        let held = [first_pool.get().await?, first_pool.get().await?];
        requests.store(0, Ordering::Relaxed);
        let mut pass = std::pin::pin!(processor.process(support::SESSION, false));
        anyhow::ensure!(
            tokio::time::timeout(timeout, poll_until_ledger(pass.as_mut(), requests))
                .await?
                .is_pending(),
            "appended pass waits for its ledger"
        );

        processor.unregister(support::SESSION);
        let mut register = std::pin::pin!(processor.register(support::SESSION, &path, "claude"));
        anyhow::ensure!(
            tokio::time::timeout(timeout, poll_until_ledger(register.as_mut(), requests))
                .await?
                .is_pending(),
            "registration waits for the pass to finish"
        );
        drop(held);
        anyhow::ensure!(tokio::time::timeout(timeout, pass.as_mut()).await??);
        anyhow::ensure!(
            usage::state(&pool).await?["session"]["counts"] == json!([3, 1, 1]),
            "appended pass stored current counts before registration finished"
        );
        tokio::time::timeout(timeout, register.as_mut()).await??;
        Ok(usage::state(&pool).await?["session"]["counts"].clone())
    })?;
    assert_eq!(counts, json!([3, 1, 1]));
    Ok(())
}

#[test]
fn subagent_usage_waits_for_a_pass_that_can_store_it() -> anyhow::Result<()> {
    const SUBAGENT: &str = "live/subagents/agent-a1.jsonl";
    let line = |id: &str| format!("{}\n", call(id, 100, 0));
    let mut live = Live::claude(
        &[call("msg-1", 10, 5)],
        vec![
            json!(["register"]),
            json!(["pass"]),
            json!([
                "sql",
                refuse(
                    "INSERT ON token_events",
                    "NEW.metadata ->> 'agent_id' IS NOT NULL"
                )
            ]),
            json!(["append", SUBAGENT, line("sub-2")]),
            json!(["pass"]),
            json!(["sql", allow("token_events")]),
            json!(["pass"]),
        ],
    );
    live.files.push((SUBAGENT, line("sub-1")));
    let (python, ours) = live.traces()?;
    let stored = |step: usize| {
        let mut ids = event_ids(&python[step]["stored"]);
        ids.sort_unstable();
        ids
    };
    assert_eq!(stored(1), ["msg-1", "sub-1"]);
    // The refused pass leaves sub-2 for the next one, although the parent is idle.
    assert_eq!(stored(4), ["msg-1", "sub-1"]);
    assert_eq!(stored(6), ["msg-1", "sub-1", "sub-2"]);
    assert_eq!(ours, python);
    Ok(())
}

#[cfg(unix)]
#[test]
fn linked_subagent_usage_resumes_from_the_previous_cursor() -> anyhow::Result<()> {
    const TARGET: &str = "prior/subagents/agent-origin.jsonl";
    let line = |id: &str| format!("{}\n", call(id, 100, 0));
    let mut live = Live::claude(
        &[call("parent", 10, 5)],
        vec![
            json!(["register"]),
            json!(["pass"]),
            json!([
                "sql",
                refuse("INSERT ON token_events", "NEW.message_id = 'child-first'")
            ]),
            json!(["append", TARGET, line("child-next")]),
            json!(["pass"]),
            json!(["pass"]),
        ],
    );
    live.files.push((TARGET, line("child-first")));
    support::with_fixture("active", async |pool, url| {
        let pool = Arc::new(pool);
        let folder = TempDir::new()?;
        let root = folder.path().canonicalize()?;
        let path = live.write(&root)?;
        let alias = root.join("live/subagents/agent-linked.jsonl");
        fs::create_dir_all(alias.parent().unwrap())?;
        std::os::unix::fs::symlink(root.join(TARGET), alias)?;
        live.store(&pool).await?;

        let trace = live.run(&pool, url, &path, &live.steps).await?;
        let ids = |step: usize| {
            let mut ids = event_ids(&trace[step]["stored"]);
            ids.sort_unstable();
            ids
        };
        assert_eq!(ids(1), ["child-first", "parent"]);
        // The insert guard makes a replay from byte zero fail the new event's batch.
        assert_eq!(ids(4), ["child-first", "child-next", "parent"]);
        assert_eq!(ids(5), ["child-first", "child-next", "parent"]);
        Ok(())
    })
}

#[cfg(unix)]
#[test]
fn linked_subagent_usage_refuses_an_outside_root_target() -> anyhow::Result<()> {
    let line = |id: &str| format!("{}\n", call(id, 100, 0));
    let mut live = Live::claude(
        &[call("parent", 10, 5)],
        vec![json!(["register"]), json!(["pass"])],
    );
    live.files
        .push(("live/subagents/agent-control.jsonl", line("child-control")));
    support::with_fixture("active", async |pool, url| {
        let pool = Arc::new(pool);
        let (folder, outside) = (TempDir::new()?, TempDir::new()?);
        let root = folder.path().canonicalize()?;
        let path = live.write(&root)?;
        let target = outside.path().join("agent-other.jsonl");
        fs::write(&target, line("child-outside"))?;
        let alias = root.join("live/subagents/agent-outside.jsonl");
        std::os::unix::fs::symlink(target, alias)?;
        live.store(&pool).await?;

        let trace = live.run(&pool, url, &path, &live.steps).await?;
        let mut ids = event_ids(&trace[1]["stored"]);
        ids.sort_unstable();
        assert_eq!(ids, ["child-control", "parent"]);
        Ok(())
    })
}

/// Runs one pass that fails and one that succeeds over the same lines. The first leaves no
/// progress, and the second leaves each event once. The database refuses a write between the
/// two statements, or without them the host refuses the touch.
fn retried(records: &[Value], refusal: Option<[String; 2]>) -> anyhow::Result<[Value; 2]> {
    let live = Live::claude(records, Vec::new());
    support::with_fixture("active", async |pool, url| {
        let pool = Arc::new(pool);
        let (folder, cache) = (TempDir::new()?, TempDir::new()?);
        let path = live.write(&folder.path().canonicalize()?)?;
        live.store(&pool).await?;
        let host = live.host(&pool, &path);
        let processor = Processor::new(host.clone(), cache.path().to_path_buf());
        let registered = processor.register(support::SESSION, &path, "claude").await;
        observed(registered, "register");
        if let Some([refuse, _]) = &refusal {
            as_owner(url, refuse).await?;
        } else {
            *host.touch_failure.lock().unwrap() = Some("synthetic touch failure".to_owned());
        }
        let refused = processor.process(support::SESSION, false).await;
        assert!(refused.is_err(), "the failed write fails the pass");
        let state = processor.state(support::SESSION).unwrap();
        assert_eq!(
            (state.byte_offset, state.stats, state.caught_up),
            (None, None, false)
        );
        let first = stored(&pool).await?;
        if let Some([_, allow]) = &refusal {
            as_owner(url, allow).await?;
        }
        observed(processor.process(support::SESSION, false).await, "retry");
        let state = processor.state(support::SESSION).unwrap();
        assert_eq!(state.byte_offset, Some(fs::metadata(&path)?.len()));
        Ok([first, stored(&pool).await?])
    })
}

#[test]
fn a_failed_usage_write_is_retried_without_repeats() -> anyhow::Result<()> {
    // The totals are written after the events, so the events are rolled back.
    let refusal = refuse("UPDATE ON sessions", "NEW.usage_input_tokens > 0");
    let [first, second] = retried(
        &[call("msg-1", 10, 5), call("msg-2", 20, 60)],
        Some([refusal, allow("sessions")]),
    )?;
    assert_eq!(event_ids(&first), [""; 0]);
    assert_eq!(event_ids(&second), ["msg-1", "msg-2"]);
    assert_eq!(second["session"]["usage"], json!([30, 4, 6, 65]));
    Ok(())
}

#[test]
fn a_failed_run_write_fails_the_pass() -> anyhow::Result<()> {
    let cost = json!({"type": "cost-state", "startTime": yesterday().timestamp_millis(),
        "totalCostUSD": 0.25, "totalDuration": 1_000, "totalAPIDuration": 40,
        "modelUsage": {OPUS: {"n": 1}}});
    let refusal = refuse("INSERT ON session_reported_usage", "true");
    let [first, second] = retried(
        &[call("msg-1", 10, 5), cost],
        Some([refusal, allow("session_reported_usage")]),
    )?;
    assert_eq!(array(&first["runs"]).len(), 0);
    assert_eq!(second["runs"][0]["cost"], "0.25");
    assert_eq!(event_ids(&second), ["msg-1"]);
    Ok(())
}

#[test]
fn a_failed_touch_is_retried_without_repeats() -> anyhow::Result<()> {
    let [_, second] = retried(&[call("msg-1", 10, 5)], None)?;
    assert_eq!(event_ids(&second), ["msg-1"]);
    assert_eq!(second["session"]["counts"], json!([1, 1, 0]));
    Ok(())
}

#[test]
fn processor_usage_and_quota_match_python() -> anyhow::Result<()> {
    let document = include_str!("../../../tests/contracts/sessions_3b/cases/processor.json");
    let document: Value = serde_json::from_str(document)?;
    let case = &document["processor.usage_and_quota_once_caught_up"];
    let (history, live) = (
        string(&case["request"]["history"]),
        string(&case["request"]["append_after_catch_up"]),
    );
    let session = Live {
        source: "codex",
        model: None,
        context_window: None,
        files: vec![("live.jsonl", history.to_owned())],
        ..Live::claude(&[], Vec::new())
    };
    support::with_session("active", async |pool| {
        let pool = Arc::new(pool);
        let (folder, cache) = (TempDir::new()?, TempDir::new()?);
        let path = session.write(&folder.path().canonicalize()?)?;
        session.store(&pool).await?;
        let mut host = session.host(&pool, &path);
        Arc::get_mut(&mut host).unwrap().clock = Some("2026-08-27T12:00:03Z".parse()?);
        let processor = Processor::new(host.clone(), cache.path().to_path_buf());
        let registered = processor.register(support::SESSION, &path, "codex").await;
        observed(registered, "register");
        let flush = async || {
            observed(processor.flush(support::SESSION).await, "flush");
            processor.state(support::SESSION).unwrap().caught_up
        };
        let caught_up = flush().await;
        let history_pass = json!({"effect": "history_pass", "caught_up": caught_up});
        host.effects.lock().unwrap().push(history_pass);
        OpenOptions::new()
            .append(true)
            .open(&path)?
            .write_all(live.as_bytes())?;
        flush().await;
        let caught_up = flush().await;
        assert_eq!(*host.effects.lock().unwrap(), array(&case["effects"]));
        assert_eq!(json!({"caught_up": caught_up}), case["response"]["body"]);
        Ok(())
    })
}

/// A registered, caught-up Codex transcript that is still empty.
async fn idle_codex(dir: &Path, now: DateTime<Utc>) -> (Arc<FakeHost>, Processor, PathBuf) {
    let path = dir.join("rollout.jsonl");
    fs::write(&path, "").unwrap();
    let host = Arc::new(FakeHost {
        clock: Some(now),
        ..FakeHost::default()
    });
    host.own(SESSION, Some(path.clone()), "codex");
    let processor = Processor::new(host.clone(), dir.join("cache"));
    observed(
        processor.register(SESSION, &path, "codex").await,
        "register",
    );
    observed(processor.process(SESSION, false).await, "empty pass");
    (host, processor, path)
}

fn quota_line(timestamp: &Value) -> String {
    let limits = json!({"primary": {"used_percent": 65.0}});
    let payload = json!({"type": "token_count", "rate_limits": limits});
    let record = json!({"timestamp": timestamp, "type": "event_msg", "payload": payload});
    format!("{record}\n")
}

#[tokio::test]
async fn quota_is_read_only_from_fresh_dated_records() {
    let (dir, now) = (TempDir::new().unwrap(), yesterday());
    let (host, processor, path) = idle_codex(dir.path(), now).await;
    let at = |seconds| json!(usage::stamp(now + TimeDelta::seconds(seconds)));
    let records = [
        quota_line(&at(-901)),
        quota_line(&at(-900)),
        quota_line(&json!(now.format("%Y-%m-%dT%H:%M:%S").to_string())),
        quota_line(&Value::Null),
        quota_line(&at(900)),
        quota_line(&at(901)),
        format!(
            "{}\n",
            json!({"timestamp": at(0), "type": "event_msg", "payload": {"type": "task_started"}})
        ),
    ];
    let offset = |index: usize| records[..index].concat().len() as u64;
    fs::write(&path, records.concat()).unwrap();
    observed(processor.process(SESSION, false).await, "quota pass");
    assert_eq!(
        *host.quota.lock().unwrap(),
        [(format!("{SESSION}:3"), vec![offset(1), offset(4)])]
    );
}

#[tokio::test]
async fn a_failed_quota_call_changes_nothing_else() {
    for call in ["generation", "observe"] {
        let (dir, now) = (TempDir::new().unwrap(), yesterday());
        let (host, processor, path) = idle_codex(dir.path(), now).await;
        *host.quota_failure.lock().unwrap() = Some(call);
        let line = quota_line(&json!(usage::stamp(now)));
        fs::write(&path, &line).unwrap();
        observed(processor.process(SESSION, false).await, call);
        assert_eq!(*host.quota_failure.lock().unwrap(), None, "{call} was made");
        assert_eq!(*host.quota.lock().unwrap(), [], "{call}");
        let state = processor.state(SESSION).unwrap();
        assert_eq!(state.byte_offset, Some(line.len() as u64), "{call}");
        assert!(
            host.take_events().contains(&ProcessorEvent::Touch(SESSION)),
            "{call}: the rest of the pass runs"
        );
    }
}

#[tokio::test]
async fn a_replaced_transcript_is_history_until_it_is_read_again() {
    let (dir, now) = (TempDir::new().unwrap(), yesterday());
    let (host, processor, path) = idle_codex(dir.path(), now).await;
    let line = quota_line(&json!(usage::stamp(now)));
    fs::write(&path, line.repeat(3)).unwrap();
    observed(processor.process(SESSION, false).await, "live pass");
    fs::write(&path, &line).unwrap();
    observed(processor.process(SESSION, false).await, "replacement");
    fs::write(&path, line.repeat(2)).unwrap();
    observed(processor.process(SESSION, false).await, "live again");
    let length = line.len() as u64;
    let key = format!("{SESSION}:3");
    assert_eq!(
        *host.quota.lock().unwrap(),
        [
            (key.clone(), vec![0, length, 2 * length]),
            (key, vec![length])
        ]
    );
}

#[derive(Default)]
struct FakeMirror {
    trace: Arc<Mutex<Vec<Value>>>,
    start: Mutex<Option<MirrorStart>>,
    /// The start cannot be read yet, as before a restarted daemon knows its chats.
    start_unknown: Mutex<bool>,
    delivery: HashMap<String, Result<bool, MirrorError>>,
    fail_mirror: Option<String>,
    fail_hold: Option<String>,
    /// Messages that can be neither mirrored nor held, with the hold's answer.
    stuck: Mutex<HashMap<String, MirrorError>>,
    /// A message whose delivery never answers, and the signal that it was asked for.
    unanswered: Mutex<Option<String>>,
    asked: tokio::sync::Notify,
    /// How many more sends, holds and ledger retries do not reach the owner.
    refusing: Arc<AtomicUsize>,
    /// The start read never answers.
    start_silent: Mutex<bool>,
    /// What the pass had waited before each call. Every call adds 1 ms.
    waits: Arc<Mutex<Vec<Duration>>>,
}

impl FakeMirror {
    fn record(&self, call: Value) {
        let waits = PassWaits::current();
        self.waits.lock().unwrap().push(waits.spent());
        waits.add(Duration::from_millis(1));
        self.trace.lock().unwrap().push(call);
    }

    fn admit(&self) -> Result<(), MirrorError> {
        let fewer = |left: usize| left.checked_sub(1);
        match self
            .refusing
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, fewer)
        {
            Ok(_) => Err(MirrorError::SeamUnavailable),
            Err(_) => Ok(()),
        }
    }
}

impl TranscriptMirror for FakeMirror {
    fn mirror_session_message<'a>(
        &'a self,
        session_id: &'a str,
        message_id: &'a str,
        content: &'a str,
        metadata: Option<&'a Map<String, Value>>,
    ) -> Effect<'a, ()> {
        Box::pin(async move {
            self.record(json!(["mirror", session_id, message_id, content, metadata]));
            let unanswered = self.unanswered.lock().unwrap().as_deref() == Some(message_id);
            if unanswered {
                self.asked.notify_one();
                std::future::pending::<()>().await;
            }
            if self.stuck.lock().unwrap().contains_key(message_id) {
                return Err(MirrorError::Failed("synthetic delivery failure".into()));
            }
            self.admit()?;
            mirror_result(&self.fail_mirror, message_id)
        })
    }

    fn retry_transcript_deliveries<'a>(&'a self, session_id: &'a str) -> Effect<'a, ()> {
        Box::pin(async move {
            self.record(json!(["retry", session_id]));
            self.admit()
        })
    }

    fn transcript_mirror_start_offset<'a>(
        &'a self,
        session_id: &'a str,
    ) -> Effect<'a, Option<MirrorStart>> {
        Box::pin(async move {
            self.record(json!(["floor", session_id]));
            let silent = *self.start_silent.lock().unwrap();
            if silent {
                std::future::pending::<()>().await;
            }
            if *self.start_unknown.lock().unwrap() {
                return Err(MirrorError::SeamUnavailable);
            }
            Ok(*self.start.lock().unwrap())
        })
    }

    fn hold_transcript_message<'a>(
        &'a self,
        session_id: &'a str,
        message_id: &'a str,
        content: &'a str,
        metadata: &'a Map<String, Value>,
    ) -> Effect<'a, ()> {
        Box::pin(async move {
            self.record(json!(["hold", session_id, message_id, content, metadata]));
            if let Some(error) = self.stuck.lock().unwrap().get(message_id) {
                return Err(error.clone());
            }
            self.admit()?;
            mirror_result(&self.fail_hold, message_id)
        })
    }

    fn get_transcript_delivery<'a>(
        &'a self,
        session_id: &'a str,
        message_id: &'a str,
    ) -> Effect<'a, bool> {
        Box::pin(async move {
            self.record(json!(["lookup", session_id, message_id]));
            self.delivery.get(message_id).cloned().unwrap_or(Ok(false))
        })
    }
}

/// The start of an attachment made when the transcript held `offset` bytes.
fn attached_at(offset: usize) -> Option<MirrorStart> {
    Some(MirrorStart {
        offset: u64::try_from(offset).unwrap(),
        expired: false,
        kept_for: TimeDelta::days(30),
    })
}

fn mirror_result(failure: &Option<String>, key: &str) -> Result<(), MirrorError> {
    if failure.as_deref() == Some(key) {
        return Err(MirrorError::Failed("synthetic delivery failure".into()));
    }
    Ok(())
}

fn mirror_observation(event: &ProcessorEvent) -> Option<Value> {
    let (label, session_id, message, complete) = match event {
        ProcessorEvent::Touch(session_id) => return Some(json!(["touch", session_id])),
        ProcessorEvent::Speech {
            session_id,
            message,
            complete,
        } => ("speech", session_id, message, complete),
        ProcessorEvent::SessionMessage {
            session_id,
            message,
            complete,
        } => ("broadcast", session_id, message, complete),
        _ => return None,
    };
    // Only assistant groups take part in the transcript mirror.
    (message["role"] == "assistant").then(|| json!([label, session_id, message["id"], complete]))
}

struct MirrorFixture {
    dir: TempDir,
    path: PathBuf,
    host: Arc<FakeHost>,
}

impl MirrorFixture {
    fn new(history: &str, mirror: Option<FakeMirror>, fail_speech: bool) -> Self {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("claude.jsonl");
        fs::write(&path, history).unwrap();
        let host = Arc::new(FakeHost {
            mirror_trace: Some(
                mirror
                    .as_ref()
                    .map(|mirror| mirror.trace.clone())
                    .unwrap_or_default(),
            ),
            mirror,
            fail_speech,
            roots: Some(vec![dir.path().to_path_buf()]),
            ..FakeHost::default()
        });
        host.own(SESSION, Some(path.clone()), "claude");
        Self { dir, path, host }
    }

    async fn register(&self) -> Processor {
        let processor = Processor::new(self.host.clone(), self.dir.path().join("cache"));
        observed(
            processor.register(SESSION, &self.path, "claude").await,
            "register mirror fixture",
        );
        processor
    }

    fn append(&self, text: &str) {
        OpenOptions::new()
            .append(true)
            .open(&self.path)
            .unwrap()
            .write_all(text.as_bytes())
            .unwrap();
    }

    fn take_trace(&self) -> Vec<Value> {
        std::mem::take(&mut *self.host.mirror_trace.as_ref().unwrap().lock().unwrap())
    }

    /// A session attached to its chat when the transcript held `history`.
    fn attached(history: &str) -> Self {
        let mirror = FakeMirror {
            start: Mutex::new(attached_at(history.len())),
            ..FakeMirror::default()
        };
        Self::new(history, Some(mirror), false)
    }

    fn mirror(&self) -> &FakeMirror {
        self.host.mirror.as_ref().unwrap()
    }

    /// The chat is attached anew, at the transcript's present size.
    fn attach_now(&self) {
        *self.mirror().start.lock().unwrap() = attached_at(self.size());
    }

    fn know_start(&self, known: bool) {
        *self.mirror().start_unknown.lock().unwrap() = !known;
    }

    fn expire_start(&self) {
        let mut start = self.mirror().start.lock().unwrap();
        start.as_mut().unwrap().expired = true;
    }

    fn stick(&self, id: &str, answer: MirrorError) {
        let mut stuck = self.mirror().stuck.lock().unwrap();
        stuck.insert(assistant_id(id), answer);
    }

    fn unstick(&self) {
        self.mirror().stuck.lock().unwrap().clear();
    }

    fn size(&self) -> usize {
        usize::try_from(fs::metadata(&self.path).unwrap().len()).unwrap()
    }

    fn cache(&self) -> PathBuf {
        self.dir.path().join("cache")
    }

    /// The mirror and hold calls of two passes, which reach the end of every transcript here.
    async fn poll(&self, processor: &Processor) -> Vec<Value> {
        self.take_trace();
        for _ in 0..2 {
            observed(processor.process(SESSION, false).await, "poll");
        }
        let trace = self.take_trace();
        mirror_block_calls(&trace).into_iter().cloned().collect()
    }

    /// Two passes that cannot read the start: each fails, sends nothing and moves nothing.
    async fn poll_without_start(&self, processor: &Processor) {
        self.know_start(false);
        self.take_trace();
        fs::create_dir_all(self.cache()).unwrap();
        let files = || -> Vec<_> {
            let paths = position_files(&self.cache()).into_iter();
            paths.map(|path| fs::read(path).unwrap()).collect()
        };
        let (state, saved) = (processor.state(SESSION), files());
        for _ in 0..2 {
            let pass = processor.process(SESSION, false).await;
            assert!(pass.is_err(), "a pass without a start fails: {pass:?}");
        }
        assert!(mirror_block_calls(&self.take_trace()).is_empty());
        assert_eq!(processor.state(SESSION), state);
        assert_eq!(files(), saved, "the saved position");
        self.know_start(true);
    }

    /// The offset of the saved mirror position.
    fn position(&self) -> usize {
        let files = position_files(&self.cache());
        assert_eq!(files.len(), 1, "one saved mirror position");
        let saved: Value = serde_json::from_slice(&fs::read(&files[0]).unwrap()).unwrap();
        usize::try_from(saved["offset"].as_u64().unwrap()).unwrap()
    }
}

fn mirror_record(role: &str, id: &str, texts: &[&str]) -> String {
    let mut content = Vec::new();
    for (index, text) in texts.iter().enumerate() {
        if role == "assistant" && index != 0 {
            // Consecutive text merges unless a tool chain separates it.
            content.push(json!({
                "type": "tool_use",
                "id": format!("{id}-read-{index}"),
                "name": "Read",
                "input": {"file_path": "notes.txt"},
            }));
        }
        content.push(json!({"type":"text","text":text}));
    }
    format!(
        "{}\n",
        json!({
            "type": role,
            "timestamp": "2026-01-02T03:04:05Z",
            "message": {"id":id,"role":role,"content":content},
        })
    )
}

fn assistant_id(native_id: &str) -> String {
    format!("{SESSION}-assistant-{native_id}")
}

fn block_call(op: &str, id: &str, key: &str, index: usize, text: &str) -> Value {
    json!([op, SESSION, key, text, {"transcript_turn_id":id,"transcript_block_index":index}])
}

fn mirror_block_calls(trace: &[Value]) -> Vec<&Value> {
    trace
        .iter()
        .filter(|call| matches!(call[0].as_str(), Some("mirror" | "hold")))
        .collect()
}

#[tokio::test]
async fn processor_mirror_retries_ordered_blocks() {
    let id = assistant_id("three");
    let first = format!("{id}#0");
    let second = format!("{id}#1");
    let retry = json!(["retry", SESSION]);
    for fail_second in [false, true] {
        let fixture = MirrorFixture::new(
            "",
            Some(FakeMirror {
                fail_mirror: fail_second.then(|| second.clone()),
                ..FakeMirror::default()
            }),
            false,
        );
        let processor = fixture.register().await;
        fixture.append(&mirror_record(
            "assistant",
            "three",
            &["first", " \t", "second", "third"],
        ));
        fixture.append(&mirror_record("user", "close", &["Next question"]));
        assert!(observed(
            processor.process(SESSION, false).await,
            "process three blocks"
        ));
        let trace = fixture.take_trace();
        let tail_op = if fail_second { "hold" } else { "mirror" };
        let mut expected = vec![
            block_call("mirror", &id, &first, 0, "first"),
            block_call("mirror", &id, &second, 1, "second"),
        ];
        if fail_second {
            expected.push(block_call("hold", &id, &second, 1, "second"));
        }
        expected.push(block_call(tail_op, &id, &id, 2, "third"));
        assert_eq!(
            mirror_block_calls(&trace),
            expected.iter().collect::<Vec<_>>()
        );
        assert!(
            trace
                .iter()
                .take_while(|call| **call != json!(["touch", SESSION]))
                .any(|call| *call == retry),
            "retry precedes transcript activity and stats"
        );
        assert_eq!(
            trace.iter().filter(|call| **call == retry).count(),
            1,
            "retry once per pass"
        );
        assert!(
            trace.contains(&json!(["touch", SESSION])),
            "live records reached stats processing"
        );
        assert!(observed(
            processor.process(SESSION, false).await,
            "idle delivery retry"
        ));
        assert_eq!(fixture.take_trace(), std::slice::from_ref(&retry));
    }

    let older = mirror_record("assistant", "history", &["Before registration"])
        + &mirror_record("user", "historical-question", &["Question"]);
    let between = mirror_record("assistant", "between", &["Between floors"])
        + &mirror_record("user", "next-question", &["Next"]);
    // Exercise both sides of max(registration floor, attachment floor).
    for start in [None, attached_at(older.len() + between.len())] {
        let fixture = MirrorFixture::new(
            &older,
            Some(FakeMirror {
                start: Mutex::new(start),
                ..FakeMirror::default()
            }),
            false,
        );
        let processor = fixture.register().await;
        fixture.append(&between);
        fixture.append(&mirror_record("assistant", "new", &["After both floors"]));
        fixture.append(&mirror_record("user", "close-new", &["Continue"]));
        fixture.take_trace();
        assert!(observed(
            processor.process(SESSION, false).await,
            "process across floors"
        ));
        let id = assistant_id("new");
        let mut expected = Vec::new();
        if start.is_none() {
            let id = assistant_id("between");
            expected.push(block_call("mirror", &id, &id, 0, "Between floors"));
        }
        expected.push(block_call("mirror", &id, &id, 0, "After both floors"));
        assert_eq!(
            mirror_block_calls(&fixture.take_trace()),
            expected.iter().collect::<Vec<_>>()
        );
    }

    let fixture = MirrorFixture::new(
        "",
        Some(FakeMirror {
            start: Mutex::new(attached_at(usize::MAX)),
            ..FakeMirror::default()
        }),
        false,
    );
    let processor = fixture.register().await;
    fixture.append(&mirror_record(
        "assistant",
        "confirmed",
        &["Whole turn", "Final line"],
    ));
    assert_eq!(
        observed(
            processor.complete_turn(SESSION, Some("Final line")).await,
            "confirm whole turn"
        ),
        flush_result(true, None)
    );
    let id = assistant_id("confirmed");
    assert_eq!(
        mirror_block_calls(&fixture.take_trace()),
        [
            &block_call("mirror", &id, &format!("{id}#0"), 0, "Whole turn"),
            &block_call("mirror", &id, &id, 1, "Final line"),
        ]
    );

    let restored = assistant_id("restored");
    for lookup in [
        Ok(true),
        Ok(false),
        Err(MirrorError::Failed("synthetic lookup failure".into())),
    ] {
        let delivered = lookup == Ok(true);
        let fixture = MirrorFixture::new(
            "",
            Some(FakeMirror {
                delivery: HashMap::from([(restored.clone(), lookup)]),
                ..FakeMirror::default()
            }),
            false,
        );
        let earlier = fixture.register().await;
        fixture.append(&mirror_record(
            "assistant",
            "restored",
            &["Unfinished on shutdown"],
        ));
        assert!(observed(
            earlier.process(SESSION, false).await,
            "persist open group"
        ));
        drop(earlier);
        let restarted = fixture.register().await;
        let state = restarted.state(SESSION).unwrap();
        assert!(state.restored_render);
        assert_eq!(state.current_group.as_deref(), Some(restored.as_str()));
        fixture.take_trace();
        fixture.append(&mirror_record(
            "user",
            "close-restored",
            &["Continue after restart"],
        ));
        assert!(observed(
            restarted.process(SESSION, false).await,
            "close restored group"
        ));
        let trace = fixture.take_trace();
        assert_eq!(
            trace
                .iter()
                .filter(|call| call[0] == "lookup")
                .collect::<Vec<_>>(),
            [&json!(["lookup", SESSION, restored])]
        );
        assert!(mirror_block_calls(&trace).is_empty());
        let frames: Vec<_> = trace
            .into_iter()
            .filter(|call| matches!(call[0].as_str(), Some("speech" | "broadcast")))
            .collect();
        let expected = if delivered {
            vec![]
        } else {
            vec![
                json!(["speech", SESSION, restored, true]),
                json!(["broadcast", SESSION, restored, true]),
            ]
        };
        assert_eq!(
            frames, expected,
            "delivery lookup decides whether the restored group survives"
        );
    }
}

#[tokio::test]
async fn processor_speech_precedes_broadcast() {
    let closed = assistant_id("closed");
    let open = assistant_id("open");
    for (mirror, fail_speech, fail_mirror) in [
        (true, false, false),
        (false, false, false),
        (true, true, false),
        (true, false, true),
    ] {
        let fixture = MirrorFixture::new(
            "",
            mirror.then(|| FakeMirror {
                fail_mirror: fail_mirror.then(|| closed.clone()),
                ..FakeMirror::default()
            }),
            fail_speech,
        );
        let processor = fixture.register().await;
        fixture.append(&mirror_record("assistant", "closed", &["Answer"]));
        fixture.append(&mirror_record("user", "question", &["Question"]));
        fixture.append(&mirror_record("assistant", "open", &["Next answer"]));
        assert!(observed(
            processor.process(SESSION, false).await,
            "publish closed and open groups"
        ));
        let trace = fixture.take_trace();
        if !mirror {
            assert!(
                !trace
                    .iter()
                    .any(|call| matches!(call[0].as_str(), Some("retry" | "floor" | "lookup")))
            );
        }
        let mut expected = Vec::new();
        if mirror {
            expected.push(block_call("mirror", &closed, &closed, 0, "Answer"));
        }
        if fail_mirror {
            expected.push(block_call("hold", &closed, &closed, 0, "Answer"));
        }
        expected.extend([
            json!(["speech", SESSION, closed, true]),
            json!(["broadcast", SESSION, closed, true]),
            json!(["speech", SESSION, open, false]),
            json!(["broadcast", SESSION, open, false]),
        ]);
        let ordered: Vec<_> = trace
            .into_iter()
            .filter(|call| {
                matches!(
                    call[0].as_str(),
                    Some("mirror" | "hold" | "speech" | "broadcast")
                )
            })
            .collect();
        assert_eq!(ordered, expected, "mirror, speech and broadcast ordering");
        if fail_mirror {
            fixture.append(&mirror_record("user", "close-open", &["Later question"]));
            assert!(observed(
                processor.process(SESSION, false).await,
                "mirror a later message"
            ));
            assert_eq!(
                mirror_block_calls(&fixture.take_trace()),
                [&block_call("mirror", &open, &open, 0, "Next answer")]
            );
        }
    }
}

#[tokio::test]
async fn processor_mirror_hold_failure_stops_later_holds() {
    let id = assistant_id("held");
    let first = format!("{id}#0");
    let second = format!("{id}#1");
    let fixture = MirrorFixture::new(
        "",
        Some(FakeMirror {
            fail_mirror: Some(first.clone()),
            fail_hold: Some(second.clone()),
            ..FakeMirror::default()
        }),
        false,
    );
    let processor = fixture.register().await;
    fixture.append(&mirror_record(
        "assistant",
        "held",
        &["first", "second", "third"],
    ));
    fixture.append(&mirror_record("user", "close-held", &["Continue"]));
    assert!(observed(
        processor.process(SESSION, false).await,
        "hold failure leaves pass successful"
    ));
    let ordered: Vec<_> = fixture
        .take_trace()
        .into_iter()
        .filter(|call| {
            matches!(
                call[0].as_str(),
                Some("mirror" | "hold" | "speech" | "broadcast")
            )
        })
        .collect();
    assert_eq!(
        ordered,
        [
            block_call("mirror", &id, &first, 0, "first"),
            block_call("hold", &id, &first, 0, "first"),
            block_call("hold", &id, &second, 1, "second"),
            json!(["speech", SESSION, id, true]),
            json!(["broadcast", SESSION, id, true]),
        ]
    );
}

/// The sends and holds of a trace, and the ledger retries between them.
fn delivery_calls(trace: Vec<Value>) -> Vec<Value> {
    trace
        .into_iter()
        .filter(|call| matches!(call[0].as_str(), Some("mirror" | "hold" | "retry")))
        .collect()
}

/// A reply whose send and hold both missed the owner is kept. The next pass sends it once,
/// after the ledger retry, and needs no new transcript line for that.
#[tokio::test]
async fn a_reply_refused_twice_is_sent_once_by_the_next_pass() {
    let mirror = FakeMirror::default();
    let refusing = mirror.refusing.clone();
    let fixture = MirrorFixture::new("", Some(mirror), false);
    let processor = fixture.register().await;
    let id = assistant_id("kept");
    let first = format!("{id}#0");
    let pass = async |label: &str| {
        observed(processor.process(SESSION, false).await, label);
        delivery_calls(fixture.take_trace())
    };

    refusing.store(usize::MAX, Ordering::SeqCst);
    fixture.append(&mirror_record("assistant", "kept", &["first", "second"]));
    fixture.append(&mirror_record("user", "close-kept", &["Continue"]));
    let retry = json!(["retry", SESSION]);
    assert_eq!(
        pass("the owner refuses everything").await,
        [
            retry.clone(),
            block_call("mirror", &id, &first, 0, "first"),
            block_call("hold", &id, &first, 0, "first"),
        ]
    );

    refusing.store(0, Ordering::SeqCst);
    assert_eq!(
        pass("the owner answers again").await,
        [
            retry.clone(),
            block_call("mirror", &id, &first, 0, "first"),
            block_call("mirror", &id, &id, 1, "second"),
        ]
    );
    assert_eq!(pass("nothing is left").await, [retry]);
}

/// A later reply waits behind one that did not reach the owner, also when the owner can be
/// reached again before the pass ends. So the chat gets both in transcript order.
#[tokio::test]
async fn a_later_reply_does_not_overtake_a_kept_one() {
    let mirror = FakeMirror::default();
    let refusing = mirror.refusing.clone();
    let fixture = MirrorFixture::new("", Some(mirror), false);
    let processor = fixture.register().await;
    let earlier = assistant_id("earlier");
    let retry = json!(["retry", SESSION]);
    let refused = [
        retry.clone(),
        sent("earlier"),
        block_call("hold", &earlier, &earlier, 0, "Text of earlier"),
    ];

    for (id, label) in [
        ("earlier", "the owner is away"),
        ("later", "the owner comes back in mid-pass"),
    ] {
        refusing.store(refused.len(), Ordering::SeqCst);
        fixture.append(&reply(id));
        observed(processor.process(SESSION, false).await, label);
        assert_eq!(delivery_calls(fixture.take_trace()), refused, "{label}");
    }

    observed(processor.process(SESSION, false).await, "an answered pass");
    assert_eq!(
        delivery_calls(fixture.take_trace()),
        [retry, sent("earlier"), sent("later")]
    );
}

/// Control: a reply kept for one attachment never reaches a chat attached after it.
#[tokio::test]
async fn a_kept_reply_does_not_reach_a_later_attachment() {
    let history = mirror_record("assistant", "history", &["Before the first chat"])
        + &mirror_record("user", "history-question", &["Question"]);
    let start = history.len();
    let id = assistant_id("old");
    for (kept_under, attached_later, delivered) in [(0, None, false), (start, Some(start), true)] {
        let mirror = FakeMirror::default();
        let refusing = mirror.refusing.clone();
        let fixture = MirrorFixture::new(&history, Some(mirror), false);
        let processor = fixture.register().await;
        *fixture.mirror().start.lock().unwrap() = attached_at(kept_under);
        // Two passes reach the end of the history.
        for _ in 0..2 {
            observed(processor.process(SESSION, false).await, "history");
        }
        fixture.take_trace();

        refusing.store(usize::MAX, Ordering::SeqCst);
        fixture.append(&mirror_record("assistant", "old", &["for the first chat"]));
        fixture.append(&mirror_record("user", "close-old", &["Continue"]));
        observed(processor.process(SESSION, false).await, "a refused pass");
        let hold = block_call("hold", &id, &id, 0, "for the first chat");
        assert!(fixture.take_trace().contains(&hold), "the hold was refused");

        let end = usize::try_from(fs::metadata(&fixture.path).unwrap().len()).unwrap();
        *fixture.mirror().start.lock().unwrap() = attached_at(attached_later.unwrap_or(end));
        refusing.store(0, Ordering::SeqCst);
        let retry = json!(["retry", SESSION]);
        let first = if delivered {
            let send = block_call("mirror", &id, &id, 0, "for the first chat");
            vec![retry.clone(), send]
        } else {
            vec![retry.clone()]
        };
        for (label, expected) in [("first pass", first), ("second pass", vec![retry])] {
            observed(processor.process(SESSION, false).await, label);
            assert_eq!(
                delivery_calls(fixture.take_trace()),
                expected,
                "{label}, kept under {kept_under}, attached later at {attached_later:?}"
            );
        }
    }
}

/// Every mirror call of a pass sees the waits of the calls before it, and the next pass
/// starts without them.
#[tokio::test]
async fn the_mirror_calls_of_one_pass_share_their_waits() {
    let mirror = FakeMirror::default();
    let waits = mirror.waits.clone();
    let fixture = MirrorFixture::new("", Some(mirror), false);
    let processor = fixture.register().await;
    for id in ["one", "two"] {
        fixture.append(&mirror_record("assistant", id, &["first", "second"]));
        fixture.append(&mirror_record(
            "user",
            &format!("close-{id}"),
            &["Continue"],
        ));
        waits.lock().unwrap().clear();
        observed(processor.process(SESSION, false).await, "a pass");
        let seen = std::mem::take(&mut *waits.lock().unwrap());
        assert!(seen.len() >= 4, "recovery, floor and both blocks: {seen:?}");
        let each_after_the_last: Vec<_> =
            (0..seen.len() as u64).map(Duration::from_millis).collect();
        assert_eq!(seen, each_after_the_last);
    }
}

/// Ruling 1e3ff273's replay proof for the mirror's delivery rows: a first start mirrors
/// nothing already written, a later message is mirrored once, and a restart mirrors it
/// again neither from the processor's index nor without one.
#[tokio::test]
async fn first_start_replay_mirrors_each_message_once() {
    let history = mirror_record("assistant", "history", &["Before the first start"])
        + &mirror_record("user", "history-question", &["Question"]);
    let fixture = MirrorFixture::new(&history, Some(FakeMirror::default()), false);
    let passes = async |processor: &Processor, label: &str| {
        // Two passes reach the end of every transcript here.
        for _ in 0..2 {
            assert!(observed(processor.process(SESSION, false).await, label));
        }
        fixture.take_trace()
    };

    let first = fixture.register().await;
    let trace = passes(&first, "first start").await;
    assert!(
        mirror_block_calls(&trace).is_empty(),
        "a first start mirrors nothing already written"
    );

    let id = assistant_id("live");
    fixture.append(&mirror_record(
        "assistant",
        "live",
        &["After the first start"],
    ));
    fixture.append(&mirror_record("user", "live-question", &["Next"]));
    let trace = passes(&first, "live message").await;
    assert_eq!(
        mirror_block_calls(&trace),
        [&block_call("mirror", &id, &id, 0, "After the first start")]
    );
    drop(first);

    let restored = fixture.register().await;
    let trace = passes(&restored, "restart from the index").await;
    assert!(
        mirror_block_calls(&trace).is_empty(),
        "a restart from the index mirrors nothing again"
    );
    assert!(
        !trace.iter().any(|call| call[0] == "broadcast"),
        "a restart from the index announces nothing again"
    );
    drop(restored);

    let unindexed = Processor::new(fixture.host.clone(), fixture.dir.path().join("lost-cache"));
    observed(
        unindexed.register(SESSION, &fixture.path, "claude").await,
        "register without an index",
    );
    let trace = passes(&unindexed, "restart without an index").await;
    assert!(
        mirror_block_calls(&trace).is_empty(),
        "a restart without an index mirrors nothing again"
    );
}

/// Every file of the saved indexes below `dir`: each base and the journal and checkpoint
/// beside it. A save that extends an index appends to its journal and rewrites its checkpoint,
/// and rewrites the base only once the journal outgrows it.
fn index_files(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for base in index_sidecars(dir) {
        for suffix in ["", ".journal", ".checkpoint"] {
            let mut name = base.clone().into_os_string();
            name.push(suffix);
            let path = PathBuf::from(name);
            if path.is_file() {
                found.push(path);
            }
        }
    }
    found
}

/// The files of the saved indexes below `dir` with their contents, in path order.
fn index_snapshot(dir: &Path) -> anyhow::Result<Vec<(PathBuf, Vec<u8>)>> {
    let mut saved = Vec::new();
    for path in index_files(dir) {
        let bytes = fs::read(&path)?;
        saved.push((path, bytes));
    }
    saved.sort();
    Ok(saved)
}

/// Puts back the index files of `saved`, as if every save after it was lost.
fn rewind_index(dir: &Path, saved: &[(PathBuf, Vec<u8>)]) -> anyhow::Result<()> {
    for path in index_files(dir) {
        if !saved.iter().any(|(kept, _)| *kept == path) {
            fs::remove_file(path)?;
        }
    }
    for (path, bytes) in saved {
        fs::write(path, bytes)?;
    }
    Ok(())
}

#[test]
fn first_native_replay_with_python_index() -> anyhow::Result<()> {
    let live = Live::claude(
        &[
            call("msg-1", 10, 5),
            user("question-2", "Next"),
            call("msg-2", 20, 6),
        ],
        Vec::new(),
    );
    support::with_fixture("active", async |pool, url| {
        let pool = Arc::new(pool);
        let folder = TempDir::new()?;
        let root = folder.path().canonicalize()?;
        let path = live.write(&root)?;
        let bytes = fs::metadata(&path)?.len();
        let home = root.join("python-home");
        fs::create_dir(&home)?;
        let cache = home.join("cache/transcript-indexes");
        live.store(&pool).await?;
        python::run(
            url,
            PYTHON_LIVE,
            &json!({"path": path, "home": home, "source": live.source,
                "windows": live.windows, "steps": [["register"], ["pass"]],
                "state": usage::STATE, "extra": LIVE_STATE}),
        )?;
        let sidecars = index_sidecars(&cache);
        assert_eq!(sidecars.len(), 1, "Python saved one transcript index");
        assert_eq!(sidecars[0].parent(), Some(cache.as_path()));
        assert!(fs::metadata(&sidecars[0])?.len() > 0);
        assert!(!cache.join("processor").exists());
        let before = stored(&pool).await?;
        assert_eq!(event_ids(&before), ["msg-1", "msg-2"]);

        let mut host = live.host(&pool, &path);
        Arc::get_mut(&mut host).unwrap().mirror = Some(FakeMirror::default());
        let processor = Processor::new(host.clone(), cache);
        let session = support::SESSION;
        observed(
            processor.register(session, &path, "claude").await,
            "register",
        );
        let registered = processor.state(session).unwrap();
        assert_eq!(registered.byte_offset, None, "starts from byte zero");
        assert_eq!(registered.mirror_start_offset, bytes);
        assert!(!registered.restored_render);
        assert!(registered.current_group.is_none());

        assert!(observed(processor.process(session, false).await, "replay"));
        let replayed = processor.state(session).unwrap();
        assert_eq!(replayed.byte_offset, Some(bytes));
        assert_eq!(
            replayed.current_group,
            Some(format!("{session}-assistant-msg-2"))
        );
        {
            let trace = host.mirror.as_ref().unwrap().trace.lock().unwrap();
            assert!(mirror_block_calls(&trace).is_empty());
        }
        assert!(
            !frames(&host.take_events())
                .iter()
                .any(|frame| frame["type"] == "token_event")
        );
        assert_eq!(event_ids(&stored(&pool).await?), ["msg-1", "msg-2"]);
        Ok(())
    })
}

/// A pass whose effects committed but whose index save was lost, because the process stopped
/// in between, restarts from the older saved index and reads the rest of the transcript again.
/// It announces no stored token event again and leaves every stored usage row, total and count
/// as the committed pass left them.
#[test]
fn stale_index_replay_repeats_no_token_event() -> anyhow::Result<()> {
    let live = Live::claude(&[call("msg-1", 10, 5)], Vec::new());
    support::with_fixture("active", async |pool, _url| {
        let pool = Arc::new(pool);
        let (folder, cache) = (TempDir::new()?, TempDir::new()?);
        let path = live.write(&folder.path().canonicalize()?)?;
        live.store(&pool).await?;
        let host = live.host(&pool, &path);
        // Two passes reach the end of every transcript here.
        let passes = async |processor: &Processor, label: &str| {
            for _ in 0..2 {
                observed(processor.process(support::SESSION, false).await, label);
            }
        };

        let first = Processor::new(host.clone(), cache.path().to_path_buf());
        observed(
            first.register(support::SESSION, &path, "claude").await,
            "register",
        );
        passes(&first, "first pass").await;
        let saved = index_snapshot(cache.path())?;
        assert!(!saved.is_empty(), "the first pass saved an index");

        let more = usage::lines(&[user("question-2", "Next"), call("msg-2", 20, 60)]);
        OpenOptions::new()
            .append(true)
            .open(&path)?
            .write_all(more.as_bytes())?;
        passes(&first, "committed pass").await;
        drop(first);
        host.take_events();
        let committed = stored(&pool).await?;
        assert_eq!(event_ids(&committed), ["msg-1", "msg-2"]);
        assert_ne!(
            index_snapshot(cache.path())?,
            saved,
            "the committed pass saved a newer index"
        );

        rewind_index(cache.path(), &saved)?;
        let restarted = Processor::new(host.clone(), cache.path().to_path_buf());
        let registered = restarted.register(support::SESSION, &path, "claude").await;
        observed(registered, "register after the lost save");
        passes(&restarted, "replay from the older index").await;
        let events = host.take_events();
        let announced = frames(&events);
        assert!(
            !announced.iter().any(|frame| frame["type"] == "token_event"),
            "a replay from the older index announces no stored event again"
        );
        assert_eq!(
            stored(&pool).await?,
            committed,
            "a replay from the older index changes no stored usage"
        );
        Ok(())
    })
}

/// The same lost save over the transcript mirror: a restart from the older index mirrors
/// nothing the committed pass already mirrored.
#[tokio::test]
async fn stale_index_replay_mirrors_nothing_again() {
    let history = mirror_record("assistant", "history", &["Before the first start"])
        + &mirror_record("user", "history-question", &["Question"]);
    let fixture = MirrorFixture::attached(&history);
    let cache = fixture.dir.path().join("cache");
    let passes = async |processor: &Processor, label: &str| {
        // Two passes reach the end of every transcript here.
        for _ in 0..2 {
            assert!(observed(processor.process(SESSION, false).await, label));
        }
        fixture.take_trace()
    };

    let first = fixture.register().await;
    passes(&first, "first start").await;
    let saved = index_snapshot(&cache).unwrap();
    assert!(!saved.is_empty(), "the first start saved an index");

    let id = assistant_id("live");
    fixture.append(&mirror_record(
        "assistant",
        "live",
        &["After the first start"],
    ));
    fixture.append(&mirror_record("user", "live-question", &["Next"]));
    let trace = passes(&first, "committed pass").await;
    assert_eq!(
        mirror_block_calls(&trace),
        [&block_call("mirror", &id, &id, 0, "After the first start")]
    );
    drop(first);
    assert_ne!(
        index_snapshot(&cache).unwrap(),
        saved,
        "the committed pass saved a newer index"
    );

    rewind_index(&cache, &saved).unwrap();
    let restarted = fixture.register().await;
    let trace = passes(&restarted, "replay from the older index").await;
    assert!(
        mirror_block_calls(&trace).is_empty(),
        "a replay from the older index mirrors nothing again"
    );
}

/// A record the CLI hides from its transcript view. `promptSource` "system" marks a prompt
/// that starts a new turn; other hidden records are common inside one.
fn hidden_record(prompt_source: Option<&str>) -> String {
    let mut record = json!({
        "type": "user",
        "isMeta": true,
        "timestamp": "2026-01-02T03:04:05Z",
        "message": {"role": "user", "content": "Hidden text"},
    });
    if let Some(source) = prompt_source {
        record["promptSource"] = source.into();
    }
    format!("{record}\n")
}

/// The second half of a turn. With `after_tool` a tool call comes first, so its text cannot
/// merge with the text before it.
fn second_half(after_tool: bool) -> String {
    let text = mirror_record("assistant", "second", &["Second half"]);
    if !after_tool {
        return text;
    }
    let call = json!({
        "type": "assistant",
        "timestamp": "2026-01-02T03:04:05Z",
        "message": {"id": "second", "role": "assistant", "content": [
            {"type": "tool_use", "id": "second-read", "name": "Read",
             "input": {"file_path": "notes.txt"}},
        ]},
    });
    format!("{call}\n{text}")
}

/// A reader told of every turn end and one that only polls send the same texts under the
/// same keys, so the second delivery of each is recognised and nothing is refused.
#[tokio::test]
async fn hidden_system_prompt_ends_the_mirrored_turn_for_both_readers() {
    let first = mirror_record("assistant", "first", &["Opening", "First half"]);
    let hidden = hidden_record(Some("system"));
    let user = mirror_record("user", "question", &["Next"]);
    let (first_id, second_id) = (assistant_id("first"), assistant_id("second"));
    let expected = [
        block_call("mirror", &first_id, &format!("{first_id}#0"), 0, "Opening"),
        block_call("mirror", &first_id, &first_id, 1, "First half"),
        block_call("mirror", &second_id, &second_id, 0, "Second half"),
    ];
    for after_tool in [true, false] {
        let second = second_half(after_tool);

        let fixture = MirrorFixture::new("", Some(FakeMirror::default()), false);
        let told = fixture.register().await;
        for (records, text) in [
            (first.clone(), "First half"),
            (format!("{hidden}{second}"), "Second half"),
        ] {
            fixture.append(&records);
            assert_eq!(
                observed(told.complete_turn(SESSION, Some(text)).await, "turn end"),
                flush_result(true, None)
            );
        }
        fixture.append(&user);
        assert!(observed(told.process(SESSION, false).await, "user message"));
        assert_eq!(
            mirror_block_calls(&fixture.take_trace()),
            expected.iter().collect::<Vec<_>>(),
            "told of turn ends, after_tool={after_tool}"
        );

        let fixture = MirrorFixture::new("", Some(FakeMirror::default()), false);
        let polling = fixture.register().await;
        for records in [&first, &hidden, &second, &user] {
            fixture.append(records);
            assert!(observed(polling.process(SESSION, false).await, "poll"));
        }
        assert_eq!(
            mirror_block_calls(&fixture.take_trace()),
            expected.iter().collect::<Vec<_>>(),
            "polling only, after_tool={after_tool}"
        );
    }
}

#[tokio::test]
async fn other_hidden_records_stay_inside_the_mirrored_turn() {
    let id = assistant_id("first");
    for source in [None, Some("queued")] {
        let fixture = MirrorFixture::new("", Some(FakeMirror::default()), false);
        let processor = fixture.register().await;
        for records in [
            mirror_record("assistant", "first", &["First half"]),
            hidden_record(source),
            second_half(true),
            mirror_record("user", "question", &["Next"]),
        ] {
            fixture.append(&records);
            assert!(observed(processor.process(SESSION, false).await, "poll"));
        }
        assert_eq!(
            mirror_block_calls(&fixture.take_trace()),
            [
                &block_call("mirror", &id, &format!("{id}#0"), 0, "First half"),
                &block_call("mirror", &id, &id, 1, "Second half"),
            ],
            "promptSource={source:?}"
        );
    }
}

/// A restart between the halves sends only the second one, under its own key, whether or not
/// the first one's delivery row is found. Without a hidden prompt the delivery row of the
/// finished turn's last text still ends the restored group.
#[tokio::test]
async fn restart_after_a_finished_turn_mirrors_only_the_next_one() {
    let (first_id, second_id) = (assistant_id("first"), assistant_id("second"));
    for (hidden, delivered) in [(false, true), (true, true), (true, false)] {
        let fixture = MirrorFixture::new(
            "",
            Some(FakeMirror {
                delivery: HashMap::from([(first_id.clone(), Ok(delivered))]),
                ..FakeMirror::default()
            }),
            false,
        );
        let earlier = fixture.register().await;
        fixture.append(&mirror_record("assistant", "first", &["First half"]));
        observed(
            earlier.complete_turn(SESSION, Some("First half")).await,
            "turn end",
        );
        if hidden {
            fixture.append(&hidden_record(Some("system")));
            assert!(observed(earlier.process(SESSION, false).await, "hidden"));
        }
        drop(earlier);
        fixture.take_trace();

        let restarted = fixture.register().await;
        for records in [
            second_half(true),
            mirror_record("user", "question", &["Next"]),
        ] {
            fixture.append(&records);
            assert!(observed(restarted.process(SESSION, false).await, "poll"));
        }
        let trace = fixture.take_trace();
        if !hidden {
            assert!(
                trace.contains(&json!(["lookup", SESSION, first_id])),
                "the delivery check asks for the last text's key"
            );
        }
        assert_eq!(
            mirror_block_calls(&trace),
            [&block_call(
                "mirror",
                &second_id,
                &second_id,
                0,
                "Second half"
            )],
            "hidden={hidden}, delivered={delivered}"
        );
        drop(restarted);

        let unindexed = Processor::new(fixture.host.clone(), fixture.dir.path().join("lost"));
        observed(
            unindexed.register(SESSION, &fixture.path, "claude").await,
            "register without an index",
        );
        for _ in 0..2 {
            assert!(observed(unindexed.process(SESSION, false).await, "replay"));
        }
        assert!(
            mirror_block_calls(&fixture.take_trace()).is_empty(),
            "a new index sends nothing already written"
        );
    }
}

/// An index saved before indexes recorded that a hidden prompt closed the last group is
/// discarded and built again. The replay sends nothing twice, and the next half goes out once.
#[tokio::test]
async fn an_index_of_the_older_version_is_rebuilt_without_sending_again() {
    let fixture = MirrorFixture::new("", Some(FakeMirror::default()), false);
    let cache = fixture.dir.path().join("cache");
    let earlier = fixture.register().await;
    fixture.append(&mirror_record("assistant", "first", &["First half"]));
    assert_eq!(
        observed(
            earlier.complete_turn(SESSION, Some("First half")).await,
            "turn end"
        ),
        flush_result(true, None)
    );
    fixture.take_trace();
    fixture.append(&hidden_record(Some("system")));
    assert!(observed(earlier.process(SESSION, false).await, "hidden"));
    assert!(
        !fixture.take_trace().contains(&json!(["touch", SESSION])),
        "a hidden prompt is no activity"
    );
    drop(earlier);

    let bases = index_sidecars(&cache);
    assert!(!bases.is_empty(), "the earlier processor saved an index");
    let read = |path: &Path| -> Value { serde_json::from_slice(&fs::read(path).unwrap()).unwrap() };
    for base in &bases {
        let mut checkpoint = base.clone().into_os_string();
        checkpoint.push(".checkpoint");
        for path in [base.clone(), PathBuf::from(checkpoint)] {
            let mut payload = read(&path);
            payload["schema_version"] = 6.into();
            fs::write(&path, payload.to_string()).unwrap();
        }
    }

    let restarted = fixture.register().await;
    for _ in 0..2 {
        assert!(observed(restarted.process(SESSION, false).await, "replay"));
    }
    assert!(
        mirror_block_calls(&fixture.take_trace()).is_empty(),
        "the replay sends nothing again"
    );
    for base in &bases {
        assert_ne!(read(base)["schema_version"], 6, "the index is rebuilt");
    }

    fixture.append(&second_half(true));
    fixture.append(&mirror_record("user", "question", &["Next"]));
    assert!(observed(restarted.process(SESSION, false).await, "next"));
    let id = assistant_id("second");
    assert_eq!(
        mirror_block_calls(&fixture.take_trace()),
        [&block_call("mirror", &id, &id, 0, "Second half")]
    );
    let events = format!("{:?}", fixture.host.take_events());
    assert!(events.contains("Second half"), "the web chat gets the text");
    assert!(
        !events.contains("Hidden text"),
        "the hidden prompt reaches no event"
    );
}

// The saved mirror position: a restart loses no reply of an attached chat and sends no old one.

/// The saved mirror positions below `dir`. A held reply keeps the index itself back.
fn position_files(dir: &Path) -> Vec<PathBuf> {
    files_ending(dir, ".gobby-index.json.mirror")
}

/// Makes every saved position below `dir` unusable in the way `case` names.
fn spoil_positions(dir: &Path, case: &str) {
    for path in position_files(dir) {
        let mut saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        match case {
            "missing" => {
                fs::remove_file(&path).unwrap();
                continue;
            }
            "corrupt" => {
                fs::write(&path, "{").unwrap();
                continue;
            }
            "of another file" => saved["inode"] = json!(0),
            "beyond the end" => saved["offset"] = json!(u64::MAX),
            _ => panic!("unknown case {case}"),
        }
        fs::write(&path, saved.to_string()).unwrap();
    }
}

const SPOILED: [&str; 4] = ["missing", "corrupt", "of another file", "beyond the end"];

/// An assistant reply that the next question closes.
fn reply(id: &str) -> String {
    mirror_record("assistant", id, &[&format!("Text of {id}")])
        + &mirror_record("user", &format!("{id}-question"), &["Next"])
}

/// The call that mirrors `reply(id)`.
fn sent(id: &str) -> Value {
    let key = assistant_id(id);
    block_call("mirror", &key, &key, 0, &format!("Text of {id}"))
}

/// A record that continues the open assistant group with a new text block.
fn tool_then_text(id: &str, text: &str) -> String {
    format!(
        "{}\n",
        json!({
            "type": "assistant",
            "timestamp": "2026-01-02T03:04:05Z",
            "message": {"id": id, "role": "assistant", "content": [
                {"type": "tool_use", "id": format!("{id}-read"), "name": "Read",
                 "input": {"file_path": "notes.txt"}},
                {"type": "text", "text": text},
            ]},
        })
    )
}

#[tokio::test]
async fn text_written_while_no_processor_runs_is_mirrored_once() {
    let fixture = MirrorFixture::attached(&reply("history"));
    let first = fixture.register().await;
    assert!(fixture.poll(&first).await.is_empty());
    drop(first);

    fixture.append(&reply("down"));
    let restarted = fixture.register().await;
    assert_eq!(fixture.poll(&restarted).await, [sent("down")]);
    drop(restarted);

    let again = fixture.register().await;
    assert!(fixture.poll(&again).await.is_empty());
}

/// The mirror calls of one turn of two records, with or without a restart between them.
async fn turn_across(restart: bool) -> Vec<Value> {
    let fixture = MirrorFixture::attached(&reply("history"));
    let mut processor = fixture.register().await;
    fixture.append(&mirror_record("assistant", "open", &["First half"]));
    let mut calls = fixture.poll(&processor).await;
    if restart {
        drop(processor);
        processor = fixture.register().await;
    }
    fixture.append(&tool_then_text("rest", "Second half"));
    fixture.append(&mirror_record("user", "close", &["Next"]));
    calls.extend(fixture.poll(&processor).await);
    calls
}

#[tokio::test]
async fn an_open_reply_keeps_its_texts_and_keys_across_a_restart() {
    let whole = turn_across(false).await;
    let texts: Vec<_> = whole.iter().map(|call| call[3].clone()).collect();
    assert_eq!(texts, ["First half", "Second half"]);
    assert_eq!(turn_across(true).await, whole);
}

#[tokio::test]
async fn a_partly_delivered_reply_keeps_its_keys_across_a_restart() {
    let one_record = mirror_record("assistant", "parts", &["One", "Two", "Three"]);
    let three_records = mirror_record("assistant", "parts", &["One"])
        + &tool_then_text("two", "Two")
        + &tool_then_text("three", "Three");
    let id = assistant_id("parts");
    let middle = format!("{id}#1");
    let whole = [
        block_call("mirror", &id, &format!("{id}#0"), 0, "One"),
        block_call("mirror", &id, &middle, 1, "Two"),
        block_call("mirror", &id, &id, 2, "Three"),
    ];
    for (label, records) in [("one record", one_record), ("three records", three_records)] {
        let fixture = MirrorFixture::attached(&reply("history"));
        let failure = MirrorError::Failed("synthetic hold failure".into());
        let stuck = &fixture.mirror().stuck;
        stuck.lock().unwrap().insert(middle.clone(), failure);
        let first = fixture.register().await;
        fixture.append(&records);
        fixture.append(&mirror_record("user", "close", &["Next"]));
        let calls = fixture.poll(&first).await;
        assert!(calls.contains(&whole[0]), "{label}: first text");
        drop(first);

        fixture.unstick();
        let restarted = fixture.register().await;
        let calls = fixture.poll(&restarted).await;
        assert!(calls.contains(&whole[1]), "{label}: stuck text");
        for call in &calls {
            assert!(whole.contains(call), "{label}: changed call {call}");
        }
        assert!(fixture.poll(&restarted).await.is_empty(), "{label}");
    }
}

#[tokio::test]
async fn a_reply_that_cannot_be_handed_over_is_kept_until_it_can() {
    for restart in [false, true] {
        let history = reply("history");
        let fixture = MirrorFixture::attached(&history);
        fixture.stick("stuck", MirrorError::Failed("hold failure".into()));
        let mut processor = fixture.register().await;
        fixture.append(&reply("stuck"));
        for _ in 0..3 {
            let calls = fixture.poll(&processor).await;
            assert!(calls.contains(&sent("stuck")), "each pass tries it again");
        }
        fixture.append(&reply("later"));
        let mut calls = fixture.poll(&processor).await;
        calls.extend(fixture.poll(&processor).await);
        let later = calls.iter().filter(|call| **call == sent("later")).count();
        assert_eq!(later, 1, "a later reply arrives, once");
        assert_eq!(fixture.position(), history.len());

        if restart {
            drop(processor);
            processor = fixture.register().await;
            let calls = fixture.poll(&processor).await;
            assert!(calls.contains(&sent("stuck")), "the index stays before it");
        }
        fixture.unstick();
        let calls = fixture.poll(&processor).await;
        assert!(calls.contains(&sent("stuck")), "restart: {restart}");
        assert_eq!(fixture.position(), fixture.size());
        assert!(fixture.poll(&processor).await.is_empty());
    }
}

/// A session's end drops a flush that takes too long. The replies the flush had read stay due.
#[tokio::test]
async fn a_dropped_pass_loses_no_reply() {
    let fixture = MirrorFixture::attached(&reply("history"));
    let processor = fixture.register().await;
    fixture.append(&(reply("slow") + &reply("later")));
    *fixture.mirror().unanswered.lock().unwrap() = Some(assistant_id("slow"));
    for pass in ["reading", "retrying"] {
        tokio::select! {
            result = processor.process(SESSION, false) => panic!("{pass}: {result:?}"),
            () = fixture.mirror().asked.notified() => {}
        }
    }

    *fixture.mirror().unanswered.lock().unwrap() = None;
    assert_eq!(
        fixture.poll(&processor).await,
        [sent("slow"), sent("later")]
    );
    assert_eq!(fixture.position(), fixture.size());
    assert!(fixture.poll(&processor).await.is_empty());
}

/// A registration asks the mirror's owner nothing, so a silent owner holds up no hook.
#[tokio::test]
async fn a_registration_does_not_wait_for_the_start() {
    let fixture = MirrorFixture::attached(&reply("history"));
    *fixture.mirror().start_silent.lock().unwrap() = true;
    let registration = tokio::time::timeout(Duration::from_secs(5), fixture.register()).await;
    assert!(
        registration.is_ok(),
        "the registration waited for the start"
    );
}

/// Passes that cannot read the start leave everything to the first one that can, for the first
/// pass of a registration and for a later one.
#[tokio::test]
async fn a_pass_without_a_start_moves_nothing() {
    for first_pass in [true, false] {
        let fixture = MirrorFixture::attached(&reply("history"));
        let processor = fixture.register().await;
        if !first_pass {
            fixture.poll(&processor).await;
        }
        fixture.append(&reply("live"));
        fixture.poll_without_start(&processor).await;
        assert_eq!(fixture.poll(&processor).await, [sent("live")]);
        assert_eq!(fixture.position(), fixture.size());
        assert!(fixture.poll(&processor).await.is_empty());
    }
}

/// Control: the first pass takes the start of an attachment made after the registration.
#[tokio::test]
async fn an_attachment_before_the_first_pass_gets_no_earlier_text() {
    let fixture = MirrorFixture::new(&reply("history"), Some(FakeMirror::default()), false);
    let processor = fixture.register().await;
    fixture.append(&reply("earlier"));
    fixture.attach_now();
    fixture.append(&reply("later"));
    assert_eq!(fixture.poll(&processor).await, [sent("later")]);
}

/// A reply that no pass could read without the start holds the saved position at its own
/// beginning once it cannot be handed over.
#[tokio::test]
async fn a_reply_read_before_the_start_is_known_survives_a_second_restart() {
    let history = reply("history");
    let fixture = MirrorFixture::attached(&history);
    let first = fixture.register().await;
    fixture.poll(&first).await;
    drop(first);

    fixture.append(&reply("down"));
    let second = fixture.register().await;
    fixture.poll_without_start(&second).await;
    fixture.stick("down", MirrorError::Failed("hold failure".into()));
    assert!(fixture.poll(&second).await.contains(&sent("down")));
    assert_eq!(fixture.position(), history.len());
    drop(second);

    fixture.unstick();
    let third = fixture.register().await;
    assert_eq!(fixture.poll(&third).await, [sent("down")]);
}

/// A turn cannot complete without the start, and its reply belongs to the chat it was written
/// for.
#[tokio::test]
async fn a_chat_attached_while_the_start_is_unknown_gets_no_earlier_reply() {
    let fixture = MirrorFixture::attached(&reply("history"));
    drop(fixture.register().await);
    fixture.append(&mirror_record("assistant", "before", &["Text of before"]));
    fixture.know_start(false);
    let processor = fixture.register().await;
    let turn_end = processor.complete_turn(SESSION, Some("Text of before"));
    let turn_end = turn_end.await;
    assert!(turn_end.is_err(), "the turn stays open: {turn_end:?}");
    // Ends the reply before the attachment. Otherwise the later reply would be merged into it
    // and take its place in the transcript, which is before the start.
    fixture.append(&mirror_record("user", "close-before", &["Continue"]));
    fixture.attach_now();
    fixture.know_start(true);
    fixture.append(&reply("after"));
    assert_eq!(fixture.poll(&processor).await, [sent("after")]);
}

#[tokio::test]
async fn a_refused_reply_is_passed() {
    let fixture = MirrorFixture::attached(&reply("history"));
    fixture.stick("refused", MirrorError::Refused);
    let first = fixture.register().await;
    fixture.append(&reply("refused"));
    let calls = fixture.poll(&first).await;
    let tried = calls.iter().filter(|call| **call == sent("refused"));
    assert_eq!(tried.count(), 1, "a final refusal is not tried again");
    assert_eq!(fixture.position(), fixture.size());

    fixture.append(&reply("later"));
    assert_eq!(fixture.poll(&first).await, [sent("later")]);
    drop(first);
    let restarted = fixture.register().await;
    assert!(fixture.poll(&restarted).await.is_empty());
}

/// The rows of later replies are deleted after the retention time, and with them the proof that
/// they were sent. A reply that is still stuck then is given up before anything is replayed.
#[tokio::test]
async fn a_reply_stuck_for_the_whole_retention_time_is_given_up() {
    let failed = || MirrorError::Failed("hold failure".into());
    for (restart, answer, passed) in [
        (false, failed(), true),
        (true, failed(), true),
        // The chat's channel never comes up, so the reply after it waits as well.
        (false, MirrorError::SeamUnavailable, false),
        (true, MirrorError::SeamUnavailable, false),
    ] {
        let fixture = MirrorFixture::attached(&reply("history"));
        fixture.stick("stuck", answer);
        let mut processor = fixture.register().await;
        fixture.append(&reply("stuck"));
        fixture.append(&reply("later"));
        let calls = fixture.poll(&processor).await;
        assert_eq!(calls.contains(&sent("later")), passed);

        let later = |days| *fixture.host.clock_ahead.lock().unwrap() = Some(TimeDelta::days(days));
        later(29);
        let calls = fixture.poll(&processor).await;
        assert!(calls.contains(&sent("stuck")), "it is tried until then");
        assert!(!calls.contains(&sent("later")), "sent before or waiting");
        later(30);
        fixture.expire_start();
        if restart {
            drop(processor);
            fixture.unstick();
            processor = fixture.register().await;
            let calls = fixture.poll(&processor).await;
            assert!(calls.is_empty(), "nothing is replayed after the limit");
        } else {
            fixture.poll(&processor).await;
            fixture.unstick();
            assert!(fixture.poll(&processor).await.is_empty());
        }
        assert_eq!(fixture.position(), fixture.size(), "restart: {restart}");
        fixture.append(&reply("after"));
        assert_eq!(fixture.poll(&processor).await, [sent("after")]);
    }
}

#[tokio::test]
async fn a_crash_before_the_save_repeats_the_same_call() {
    let fixture = MirrorFixture::attached(&reply("history"));
    let first = fixture.register().await;
    fixture.poll(&first).await;
    let index = index_snapshot(&fixture.cache()).unwrap();
    let positions: Vec<_> = position_files(&fixture.cache())
        .into_iter()
        .map(|path| (path.clone(), fs::read(path).unwrap()))
        .collect();
    fixture.append(&reply("live"));
    assert_eq!(fixture.poll(&first).await, [sent("live")]);
    drop(first);

    rewind_index(&fixture.cache(), &index).unwrap();
    for (path, bytes) in positions {
        fs::write(path, bytes).unwrap();
    }
    let restarted = fixture.register().await;
    assert_eq!(fixture.poll(&restarted).await, [sent("live")]);
}

/// An attachment starts at the transcript's present size, whatever was saved before it: with a
/// pass between the attachment and the restart, without one, and beside an older position.
#[tokio::test]
async fn an_attachment_sends_no_earlier_text_after_a_restart() {
    for case in ["a pass ran", "no pass ran", "an older position"] {
        let fixture = MirrorFixture::attached(&reply("history"));
        let first = fixture.register().await;
        if case == "an older position" {
            fixture.poll(&first).await;
        }
        fixture.append(&reply("earlier"));
        fixture.attach_now();
        if case == "a pass ran" {
            assert!(fixture.poll(&first).await.is_empty(), "{case}");
        }
        drop(first);
        fixture.append(&reply("later"));
        let restarted = fixture.register().await;
        assert_eq!(fixture.poll(&restarted).await, [sent("later")], "{case}");
    }
}

#[tokio::test]
async fn an_attachment_to_an_empty_transcript_starts_at_its_beginning() {
    let fixture = MirrorFixture::attached("");
    drop(fixture.register().await);
    fixture.append(&reply("first"));
    let restarted = fixture.register().await;
    assert_eq!(fixture.poll(&restarted).await, [sent("first")]);
}

#[tokio::test]
async fn an_unusable_position_falls_back_to_the_attachment() {
    for case in SPOILED {
        let fixture = MirrorFixture::attached(&reply("history"));
        let first = fixture.register().await;
        fixture.poll(&first).await;
        drop(first);
        fixture.append(&reply("down"));
        spoil_positions(&fixture.cache(), case);
        let restarted = fixture.register().await;
        assert_eq!(fixture.poll(&restarted).await, [sent("down")], "{case}");
    }
}

/// Without a start that proves what the chat may see, the mirror begins at the file's end.
#[tokio::test]
async fn an_unproven_start_mirrors_nothing_old() {
    let expired = SPOILED.map(|case| (case, true));
    for (case, start) in expired
        .into_iter()
        .chain([("missing", false), ("kept", false)])
    {
        let fixture = MirrorFixture::attached(&reply("history"));
        let first = fixture.register().await;
        fixture.poll(&first).await;
        drop(first);
        fixture.append(&reply("down"));
        if case != "kept" {
            spoil_positions(&fixture.cache(), case);
        }
        if start {
            fixture.expire_start();
        } else {
            *fixture.mirror().start.lock().unwrap() = None;
        }
        let label = format!("position {case}, start {start}");
        let restarted = fixture.register().await;
        assert!(fixture.poll(&restarted).await.is_empty(), "{label}");
        fixture.append(&reply("after"));
        assert_eq!(fixture.poll(&restarted).await, [sent("after")], "{label}");
    }
}

#[tokio::test]
async fn a_shortened_transcript_drops_the_position() {
    let fixture = MirrorFixture::attached("");
    let first = fixture.register().await;
    fixture.append(&reply("one"));
    fixture.append(&reply("two"));
    fixture.poll(&first).await;
    fs::write(&fixture.path, reply("new")).unwrap();
    assert!(
        fixture.poll(&first).await.is_empty(),
        "a replaced transcript is history"
    );
    drop(first);
    let restarted = fixture.register().await;
    assert!(fixture.poll(&restarted).await.is_empty());
    fixture.append(&reply("after"));
    assert_eq!(fixture.poll(&restarted).await, [sent("after")]);
}

#[tokio::test]
async fn a_held_reply_is_handed_over() {
    let id = assistant_id("held");
    let mirror = FakeMirror {
        start: Mutex::new(attached_at(0)),
        fail_mirror: Some(id.clone()),
        ..FakeMirror::default()
    };
    let fixture = MirrorFixture::new("", Some(mirror), false);
    let first = fixture.register().await;
    fixture.append(&reply("held"));
    let hold = block_call("hold", &id, &id, 0, "Text of held");
    assert_eq!(fixture.poll(&first).await, [sent("held"), hold]);
    drop(first);
    let restarted = fixture.register().await;
    assert!(
        fixture.poll(&restarted).await.is_empty(),
        "the store retries it"
    );
}

#[tokio::test]
async fn a_later_attachment_gets_nothing_from_before_it() {
    let fixture = MirrorFixture::new(&reply("history"), Some(FakeMirror::default()), false);
    let first = fixture.register().await;
    fixture.append(&reply("unattached"));
    fixture.poll(&first).await;
    drop(first);
    fixture.attach_now();
    let restarted = fixture.register().await;
    assert!(fixture.poll(&restarted).await.is_empty());
    fixture.append(&reply("after"));
    assert_eq!(fixture.poll(&restarted).await, [sent("after")]);
}

#[tokio::test]
async fn a_readers_index_leaves_the_position_alone() {
    let fixture = MirrorFixture::attached(&reply("history"));
    let first = fixture.register().await;
    fixture.poll(&first).await;
    drop(first);
    fixture.append(&reply("down"));
    let session = SESSION.to_string();
    get_or_build_index(&fixture.path, &fixture.cache(), CliFormat::Claude, &session).unwrap();
    let restarted = fixture.register().await;
    assert_eq!(fixture.poll(&restarted).await, [sent("down")]);
}

#[tokio::test]
async fn a_processor_without_a_mirror_keeps_no_position() {
    let fixture = MirrorFixture::attached(&reply("history"));
    let first = fixture.register().await;
    fixture.poll(&first).await;
    drop(first);
    assert_eq!(fixture.position(), fixture.size());

    let host = Arc::new(FakeHost {
        roots: Some(vec![fixture.dir.path().to_path_buf()]),
        ..FakeHost::default()
    });
    host.own(SESSION, Some(fixture.path.clone()), "claude");
    for label in ["a leftover position is removed", "none is written"] {
        fixture.append(&reply("unmirrored"));
        let processor = Processor::new(host.clone(), fixture.cache());
        observed(
            processor.register(SESSION, &fixture.path, "claude").await,
            label,
        );
        assert!(observed(processor.process(SESSION, false).await, label));
        assert!(position_files(&fixture.cache()).is_empty(), "{label}");
    }
}

#[tokio::test]
async fn a_saved_position_holds_no_text() {
    let fixture = MirrorFixture::attached(&reply("history"));
    fixture.stick("stuck", MirrorError::Failed("private failure".into()));
    let processor = fixture.register().await;
    fixture.append(&reply("stuck"));
    fixture.poll(&processor).await;
    let files = position_files(&fixture.cache());
    assert_eq!(files.len(), 1, "one saved mirror position");
    let saved: BTreeMap<String, Value> =
        serde_json::from_slice(&fs::read(&files[0]).unwrap()).unwrap();
    let fields: Vec<_> = saved.keys().map(String::as_str).collect();
    assert_eq!(fields, ["device", "held_since", "inode", "offset"]);
    for field in ["device", "inode", "offset"] {
        assert!(saved[field].is_u64(), "{field}");
    }
    let since: DateTime<Utc> = serde_json::from_value(saved["held_since"].clone()).unwrap();
    assert!(since <= Utc::now());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&files[0]).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
