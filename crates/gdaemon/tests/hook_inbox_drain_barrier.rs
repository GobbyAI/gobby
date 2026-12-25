//! The startup barrier over the hub's inbox drain: passes until no residue remains or the
//! budget runs out (Python `drain_hook_inbox_barrier`, `src/gobby/hooks/inbox.py:845-966`).
//!
//! A hook settled by any pass renews the budget from the instant it settled. A timed-out
//! barrier only observes: its pass keeps running and keeps the pass lock, and the barrier
//! reports the residue's identities. `stop` ends the drain's passes. Dispatches here are gated
//! by the rows, so a row that must time out holds its dispatch until it has.
//!
//! Native differences pinned here: identity headers match in any ASCII case, as the drain's
//! own session selector does; Python reads two exact spellings. Renewals never pass a hard
//! limit from the barrier's start, which Python lacks (record.md T-17). A hook file the drain
//! cannot read is retained and counted as residue; Python quarantines it, but the drain
//! cannot without an open handle (T-4).
//!
//! Python parity pinned here (T-4): a ledger read before dispatch, a settled hook's processed
//! mark and a receipt's acknowledgment that fail end the pass and fail the barrier, as
//! Python's uncaught raise does.

#![cfg(unix)]

use super::*;
use gobby_core::config::hook_inbox::BarrierTiming;
use gobby_core::{
    family::{FamilyContext, lifecycle::SpawnKind},
    recovery_step::{NativeRecoveryStep, StepInput, StepOutput},
};
use std::{sync::mpsc, time::Instant};
use tokio::sync::Semaphore;

const BARRIER_BUDGET: Duration = Duration::from_secs(5);
const BARRIER_HARD_LIMIT: Duration = Duration::from_secs(60);
const BARRIER_POLL: Duration = Duration::from_millis(50);

/// Longest any row waits on a barrier before failing instead of hanging.
const GUARD: Duration = Duration::from_secs(30);

/// Budget for a barrier that must expire on a held, failing or refused hook: long enough for
/// the unheld work ahead of it (earlier settlements, the dispatch itself, a pass's database
/// reads) to finish on a loaded host, so the expiry is always the held hook's.
const EXPIRY: Duration = Duration::from_secs(3);

/// How the gated dispatcher answers one envelope; `Settled` when unscripted.
enum Step {
    Fail,
    /// Settles once a permit is added.
    Hold(Arc<Semaphore>),
    /// Takes the processing claim, as the admitted dispatcher does, then holds.
    HoldClaimed(Arc<Semaphore>),
    Slow(Duration),
    /// Blocks its thread, so no abort reaches it, until a message arrives; then settles.
    Blocking(Mutex<mpsc::Receiver<()>>),
    /// Takes the processing claim, replaces the file with these bytes, and is refused.
    ReplaceRejected(Vec<u8>),
    /// Takes the processing claim and is refused.
    ClaimRejected,
    /// Turns the ledger's directory into a plain file, so marking the hook fails, then settles.
    BreakLedger,
    /// Marks the hook processed, as the admitted dispatcher finalizes it, then sets the
    /// ledger's directory aside behind a plain file and settles.
    FinalizeThenBreakLedger,
    /// Marks the hook processed, then makes the inbox read-only, so no file there can be
    /// unlinked, and settles.
    FinalizeThenLockInbox,
    /// Marks the hook processed, then sets its marker aside and puts a directory in its
    /// place, so only this hook's own mark fails; the rest of the ledger stays usable.
    FinalizeThenPinMarker,
}

struct Gate {
    inbox: PathBuf,
    steps: HashMap<String, Step>,
    calls: Mutex<Vec<String>>,
}

impl Gate {
    fn new(inbox: &Inbox, steps: impl IntoIterator<Item = (String, Step)>) -> Arc<Self> {
        Arc::new(Self {
            inbox: inbox.path(),
            steps: steps.into_iter().collect(),
            calls: Mutex::default(),
        })
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

impl ReplayDispatch for Gate {
    fn dispatch<'a>(
        &'a self,
        envelope_id: &'a str,
        _envelope: &'a Value,
        _binding: ReplayBinding,
    ) -> BoxFut<'a, DispatchOutcome> {
        self.calls.lock().unwrap().push(envelope_id.to_owned());
        Box::pin(async move {
            let ledger = Ledger::new(self.inbox.clone());
            match self.steps.get(envelope_id) {
                None => DispatchOutcome::Settled,
                Some(Step::Fail) => DispatchOutcome::Failed,
                Some(Step::Hold(gate)) => {
                    let _permit = gate.acquire().await;
                    DispatchOutcome::Settled
                }
                Some(Step::HoldClaimed(gate)) => {
                    ledger.claim(envelope_id).await.unwrap();
                    let _permit = gate.acquire().await;
                    DispatchOutcome::Settled
                }
                Some(Step::Slow(delay)) => {
                    tokio::time::sleep(*delay).await;
                    DispatchOutcome::Settled
                }
                Some(Step::Blocking(release)) => {
                    let _ = release.lock().unwrap().recv();
                    DispatchOutcome::Settled
                }
                Some(Step::ReplaceRejected(bytes)) => {
                    ledger.claim(envelope_id).await.unwrap();
                    let path = self.inbox.join(format!("{envelope_id}.json"));
                    let staged = path.with_extension("replacement.tmp");
                    fs::write(&staged, bytes).unwrap();
                    fs::rename(staged, path).unwrap();
                    DispatchOutcome::AuthRejected
                }
                Some(Step::ClaimRejected) => {
                    ledger.claim(envelope_id).await.unwrap();
                    DispatchOutcome::AuthRejected
                }
                Some(Step::BreakLedger) => {
                    let processed = self.inbox.join("processed");
                    let _ = fs::remove_dir_all(&processed);
                    fs::write(&processed, b"").unwrap();
                    DispatchOutcome::Settled
                }
                Some(Step::FinalizeThenBreakLedger) => {
                    ledger
                        .mark_processed(envelope_id, None, None)
                        .await
                        .unwrap();
                    let processed = self.inbox.join("processed");
                    fs::rename(&processed, self.inbox.join(LEDGER_ASIDE)).unwrap();
                    fs::write(&processed, b"").unwrap();
                    DispatchOutcome::Settled
                }
                Some(Step::FinalizeThenLockInbox) => {
                    use std::os::unix::fs::PermissionsExt;
                    ledger
                        .mark_processed(envelope_id, None, None)
                        .await
                        .unwrap();
                    fs::set_permissions(&self.inbox, fs::Permissions::from_mode(0o500)).unwrap();
                    DispatchOutcome::Settled
                }
                Some(Step::FinalizeThenPinMarker) => {
                    ledger
                        .mark_processed(envelope_id, None, None)
                        .await
                        .unwrap();
                    let marker = only_marker(&self.inbox);
                    fs::rename(&marker, self.inbox.join(MARKER_ASIDE)).unwrap();
                    fs::create_dir(&marker).unwrap();
                    DispatchOutcome::Settled
                }
            }
        })
    }
}

/// Where `Step::FinalizeThenBreakLedger` sets the ledger's directory aside.
const LEDGER_ASIDE: &str = "processed.aside";

/// Undoes `Step::FinalizeThenBreakLedger`: the ledger's directory returns with its marks.
fn repair_ledger(inbox: &Inbox) {
    let processed = inbox.path().join("processed");
    fs::remove_file(&processed).unwrap();
    fs::rename(inbox.path().join(LEDGER_ASIDE), processed).unwrap();
}

/// Where `Step::FinalizeThenPinMarker` sets the hook's marker aside.
const MARKER_ASIDE: &str = "marker.aside";

/// The ledger's one marker, the step's own: it runs before any other hook is marked.
fn only_marker(inbox: &Path) -> PathBuf {
    let markers: Vec<PathBuf> = fs::read_dir(inbox.join("processed"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "json")
        })
        .collect();
    assert_eq!(markers.len(), 1, "one marker: {markers:?}");
    markers.into_iter().next().unwrap()
}

/// Undoes `Step::FinalizeThenPinMarker`: the hook's marker returns in place of the directory.
fn repair_marker(inbox: &Inbox) {
    let marker = fs::read_dir(inbox.path().join("processed"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.is_dir()
                && path
                    .extension()
                    .is_some_and(|extension| extension == "json")
        })
        .expect("the pinned marker");
    fs::remove_dir(&marker).unwrap();
    fs::rename(inbox.path().join(MARKER_ASIDE), marker).unwrap();
}

fn drain(hub: &Hub, inbox: &Inbox, gate: &Arc<Gate>) -> Arc<HubInboxDrain> {
    Arc::new(HubInboxDrain::new(
        hub.pool.clone(),
        inbox.home(),
        inbox.path(),
        gate.clone(),
        no_acks(),
    ))
}

async fn guarded<T>(future: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(GUARD, future)
        .await
        .expect("the barrier returns within the guard")
}

fn barrier(
    runtime: &tokio::runtime::Runtime,
    drain: &HubInboxDrain,
    budget: Duration,
) -> DrainFields {
    runtime
        .block_on(guarded(drain.barrier(
            HORIZON_MS,
            budget,
            BARRIER_HARD_LIMIT,
            BARRIER_POLL,
        )))
        .expect("the barrier returns its fields")
}

/// Fixes drain order, which is modification time and then name.
fn in_order(paths: &[&Path]) {
    for (offset, path) in paths.iter().enumerate() {
        let time = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_000 + offset as u64);
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(time)
            .unwrap();
    }
}

/// Holds the inbox's drain lock as another owner would, until dropped.
fn hold_drain_lock(inbox: &Inbox) -> fs::File {
    use std::os::fd::AsRawFd;
    let lock = fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(inbox.path().join(".drain.lock"))
        .unwrap();
    // SAFETY: the descriptor is open; the lock lasts until the returned file is dropped.
    let locked = unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    assert_eq!(locked, 0, "the test holds the drain lock");
    lock
}

/// Waits until `done` holds, failing after the guard.
fn eventually(runtime: &tokio::runtime::Runtime, what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + GUARD;
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        // The timer is built inside the runtime: `sleep` needs its reactor when created.
        runtime.block_on(async { tokio::time::sleep(Duration::from_millis(20)).await });
    }
}

fn hook_with_context(session: &str, run: &str) -> Value {
    let mut envelope = hook(session);
    envelope["input_data"]["terminal_context"] =
        json!({"gobby_session_id": session, "gobby_agent_run_id": run});
    envelope
}

fn timed_out(
    replayed: u64,
    runs: &[&str],
    sessions: &[&str],
    (residue, live, receipts): (u64, u64, u64),
) -> DrainFields {
    DrainFields {
        timed_out: true,
        unresolved_run_ids: runs.iter().map(|id| (*id).to_owned()).collect(),
        unresolved_session_ids: sessions.iter().map(|id| (*id).to_owned()).collect(),
        ..fields(replayed, residue, live, receipts)
    }
}

/// Residue replays within the budget; a live hook and an unsettled receipt stay behind and
/// do not hold the barrier open.
#[test]
fn residue_replays_within_the_budget() {
    let Some(hub) = hub() else { return };
    let runtime = runtime();
    let inbox = Inbox::new();
    let ids = [residue_id("a"), residue_id("b"), residue_id("c")];
    for id in &ids {
        inbox.put(id, &hook(LOCAL));
    }
    let live = inbox.put(&live_id("live"), &hook(LOCAL_TWO));
    inbox.put(&live_id("ack"), &receipt("n-1-original"));
    let gate = Gate::new(&inbox, []);
    let fields_after = barrier(
        &runtime,
        &drain(&hub, &inbox, &gate),
        Duration::from_secs(10),
    );
    assert_eq!(fields_after, fields(3, 0, 1, 1));
    assert!(ids.iter().all(|id| !inbox.file(id).exists()));
    assert!(live.exists());
}

/// A dispatch held past the budget: the barrier reports the two settled and the held file's
/// identities, and its pass still settles that file once released.
#[test]
fn stalled_dispatch_times_out_and_its_pass_finishes_later() {
    let Some(hub) = hub() else { return };
    let runtime = runtime();
    let inbox = Inbox::new();
    let (a, b, c) = (residue_id("a"), residue_id("b"), residue_id("c"));
    let paths = [
        inbox.put(&a, &hook(LOCAL_TWO)),
        inbox.put(&b, &hook(LOCAL_TWO)),
        inbox.put(&c, &hook_with_context(LOCAL, "run-held")),
    ];
    in_order(&[&paths[0], &paths[1], &paths[2]]);
    let release = Arc::new(Semaphore::new(0));
    let gate = Gate::new(&inbox, [(c.clone(), Step::Hold(release.clone()))]);
    let drain = drain(&hub, &inbox, &gate);
    let fields_after = barrier(&runtime, &drain, EXPIRY);
    assert_eq!(
        fields_after,
        timed_out(2, &["run-held"], &[LOCAL], (1, 0, 0))
    );
    assert!(
        paths[2].exists(),
        "the held file stays while its dispatch runs"
    );
    // A second barrier that expires waiting on the held pass reports the same residue, has
    // replayed nothing, and leaves no pass queued behind the held one.
    assert_eq!(
        barrier(&runtime, &drain, EXPIRY),
        timed_out(0, &["run-held"], &[LOCAL], (1, 0, 0))
    );
    let late = residue_id("late");
    inbox.put(&late, &hook(LOCAL_TWO));
    release.add_permits(1);
    eventually(&runtime, "the leftover pass settles the held file", || {
        !paths[2].exists()
    });
    assert!(processed(&runtime, &inbox, &c));
    // The pass lock is first come, first served: a pass queued behind the held one would
    // settle the later file before this probe pass could.
    let probe = runtime
        .block_on(guarded(drain.drain_once(HORIZON_MS)))
        .expect("the probe pass returns its fields");
    assert_eq!(
        probe,
        fields(1, 0, 0, 0),
        "no pass was queued behind the held one"
    );
    assert_eq!(gate.calls(), vec![a, b, c, late]);
}

/// Each hook settles inside the budget while all of them together take longer: the budget
/// renews on each settlement, so the barrier finishes.
#[test]
fn each_settlement_renews_the_budget() {
    let Some(hub) = hub() else { return };
    let runtime = runtime();
    let inbox = Inbox::new();
    let ids: Vec<String> = (0..4).map(|n| residue_id(&format!("slow-{n}"))).collect();
    for id in &ids {
        inbox.put(id, &hook(LOCAL));
    }
    let gate = Gate::new(
        &inbox,
        ids.iter()
            .map(|id| (id.clone(), Step::Slow(Duration::from_millis(900)))),
    );
    let fields_after = barrier(
        &runtime,
        &drain(&hub, &inbox, &gate),
        Duration::from_secs(2),
    );
    assert_eq!(fields_after, fields(4, 0, 0, 0));
}

/// While another owner holds the drain lock nothing changes; the barrier times out after its
/// budget and reports what remains.
#[test]
fn held_drain_lock_times_out_with_the_residue_identities() {
    let Some(hub) = hub() else { return };
    let runtime = runtime();
    let inbox = Inbox::new();
    let path = inbox.put(&residue_id("held"), &hook(LOCAL));
    let before = inode(&path);
    let lock = hold_drain_lock(&inbox);
    let gate = Gate::new(&inbox, []);
    let budget = Duration::from_millis(300);
    let started = Instant::now();
    let fields_after = barrier(&runtime, &drain(&hub, &inbox, &gate), budget);
    assert!(started.elapsed() >= budget, "the budget is spent first");
    drop(lock);
    assert_eq!(fields_after, timed_out(0, &[], &[LOCAL], (1, 0, 0)));
    assert!(gate.calls().is_empty());
    assert_eq!(inode(&path), before);
    assert!(!processed(&runtime, &inbox, &residue_id("held")));
}

/// A retained hook makes no progress: the barrier passes again until its budget ends.
#[test]
fn retained_hook_is_retried_until_the_budget_ends() {
    let Some(hub) = hub() else { return };
    let runtime = runtime();
    let inbox = Inbox::new();
    let id = residue_id("failing");
    let path = inbox.put(&id, &hook(LOCAL));
    let gate = Gate::new(&inbox, [(id.clone(), Step::Fail)]);
    let fields_after = barrier(&runtime, &drain(&hub, &inbox, &gate), EXPIRY);
    assert_eq!(fields_after, timed_out(0, &[], &[LOCAL], (1, 0, 0)));
    assert!(gate.calls().len() >= 2, "each pass dispatches it again");
    assert!(path.exists());
}

/// The timed-out identities: terminal-context ids and session or run headers in any case,
/// unioned, sorted and deduplicated, from valid residue hooks only.
#[test]
fn unresolved_identities_come_from_valid_residue_only() {
    let Some(hub) = hub() else { return };
    let runtime = runtime();
    let inbox = Inbox::new();
    let mut mixed = hook(LOCAL);
    mixed["headers"] = json!({"x-GOBBY-session-id": ENDED, "X-GOBBY-AGENT-RUN-ID": "run-mixed"});
    mixed["input_data"]["terminal_context"] =
        json!({"gobby_session_id": LOCAL_TWO, "gobby_agent_run_id": "run-context"});
    inbox.put(&residue_id("mixed"), &mixed);
    let mut empty = hook(LOCAL);
    empty["headers"] = json!({"X-Gobby-Session-Id": "", "X-Gobby-Agent-Run-Id": 42});
    empty["input_data"]["terminal_context"] =
        json!({"gobby_session_id": 7, "gobby_agent_run_id": ""});
    inbox.put(&residue_id("empty"), &empty);
    inbox.put(
        &residue_id("local"),
        &hook_with_context(LOCAL, "run-context"),
    );
    let mut lower = hook(LOCAL);
    lower["headers"] = json!({"x-gobby-session-id": LOCAL});
    inbox.put(&residue_id("lower"), &lower);
    // One header in two casings: the first non-empty one wins, as in the drain's selector.
    let mut twice = hook(LOCAL);
    twice["headers"] = json!({"X-Gobby-Session-Id": GROK, "x-gobby-session-id": GROK_EMPTY});
    inbox.put(&residue_id("twice"), &twice);
    let mut empty_first = hook(LOCAL);
    empty_first["headers"] =
        json!({"X-Gobby-Session-Id": "", "x-gobby-session-id": GROK_UNREADABLE});
    inbox.put(&residue_id("empty-first"), &empty_first);
    inbox.put(
        &residue_id("invalid"),
        &json!({"headers": {"X-Gobby-Session-Id": UNKNOWN}}),
    );
    fs::write(inbox.file(&residue_id("unparsed")), b"{").unwrap();
    inbox.put(&live_id("live"), &hook_with_context(AWAY, "run-live"));
    let mut ack = receipt("n-1-original");
    ack["headers"] = json!({"X-Gobby-Session-Id": AWAY});
    inbox.put(&live_id("ack"), &ack);
    let lock = hold_drain_lock(&inbox);
    let gate = Gate::new(&inbox, []);
    let fields_after = barrier(
        &runtime,
        &drain(&hub, &inbox, &gate),
        Duration::from_millis(100),
    );
    drop(lock);
    assert_eq!(
        fields_after,
        timed_out(
            0,
            &["run-context", "run-mixed"],
            &[LOCAL, LOCAL_TWO, ENDED, GROK, GROK_UNREADABLE],
            (8, 1, 1),
        )
    );
}

/// A second barrier waiting on the first one's leftover pass: that pass's settlements renew
/// the second barrier's budget but are not its own replays.
#[test]
fn another_passes_settlements_renew_the_budget_but_are_not_replayed() {
    let Some(hub) = hub() else { return };
    let runtime = runtime();
    let inbox = Inbox::new();
    let (c, d, e) = (residue_id("c"), residue_id("d"), residue_id("e"));
    let paths = [
        inbox.put(&c, &hook(LOCAL)),
        inbox.put(&d, &hook(LOCAL)),
        inbox.put(&e, &hook(LOCAL)),
    ];
    in_order(&[&paths[0], &paths[1], &paths[2]]);
    // `c` is still in flight when the first barrier times out and settles about a second
    // after it; each settlement is inside the second budget, the whole pass is not.
    let slow = Duration::from_millis(1_500);
    let gate = Gate::new(
        &inbox,
        [
            (c.clone(), Step::Slow(Duration::from_secs(1))),
            (d.clone(), Step::Slow(slow)),
            (e.clone(), Step::Slow(slow)),
        ],
    );
    let drain = drain(&hub, &inbox, &gate);
    let first = barrier(&runtime, &drain, Duration::from_millis(300));
    assert!(first.timed_out);
    let second = runtime.spawn({
        let drain = drain.clone();
        async move {
            guarded(drain.barrier(
                HORIZON_MS,
                Duration::from_secs(3),
                BARRIER_HARD_LIMIT,
                BARRIER_POLL,
            ))
            .await
        }
    });
    let second = runtime
        .block_on(second)
        .expect("the second barrier's task")
        .expect("the second barrier returns its fields");
    assert_eq!(second, fields(0, 0, 0, 0));
    assert_eq!(gate.calls(), vec![c, d, e]);
}

/// stop() after a timed-out barrier ends its leftover pass; a barrier already waiting for the
/// pass lock and any later barrier dispatch nothing, and the claimed file stays unprocessed.
#[test]
fn stop_ends_the_leftover_pass_and_admits_no_more() {
    let Some(hub) = hub() else { return };
    let runtime = runtime();
    let inbox = Inbox::new();
    let (a, b) = (residue_id("a"), residue_id("b"));
    let paths = [inbox.put(&a, &hook(LOCAL)), inbox.put(&b, &hook(LOCAL))];
    in_order(&[&paths[0], &paths[1]]);
    let never = Arc::new(Semaphore::new(0));
    let gate = Gate::new(&inbox, [(a.clone(), Step::HoldClaimed(never))]);
    let drain = drain(&hub, &inbox, &gate);
    assert!(barrier(&runtime, &drain, EXPIRY).timed_out);
    let waiting = runtime.spawn({
        let drain = drain.clone();
        async move {
            guarded(drain.barrier(
                HORIZON_MS,
                Duration::from_secs(5),
                BARRIER_HARD_LIMIT,
                BARRIER_POLL,
            ))
            .await
        }
    });
    // test-quality: allow SLEEP_IN_TEST -- gives the waiting barrier time to reach the pass lock before stop; either order must refuse, so the wait only biases toward the waiting case
    std::thread::sleep(Duration::from_millis(100));
    runtime
        .block_on(guarded(drain.stop(Duration::from_secs(2))))
        .expect("the owned pass stops within the timeout");
    assert!(
        runtime
            .block_on(waiting)
            .expect("the waiting barrier's task")
            .is_err(),
        "a barrier waiting on the pass lock spawns nothing once stopping"
    );
    assert!(
        runtime
            .block_on(guarded(drain.barrier(
                HORIZON_MS,
                Duration::from_secs(1),
                BARRIER_HARD_LIMIT,
                BARRIER_POLL
            )))
            .is_err(),
        "a stopped drain admits no pass"
    );
    let _ = runtime.block_on(guarded(drain.drain_once(HORIZON_MS)));
    assert_eq!(
        gate.calls(),
        vec![a.clone()],
        "nothing dispatches after stop"
    );
    assert!(paths[0].exists() && paths[1].exists());
    assert!(!processed(&runtime, &inbox, &a));
    assert!(
        marker(&runtime, &inbox, &a).is_some(),
        "the claimed file stays recoverable by its claim"
    );
    assert!(!processed(&runtime, &inbox, &b));
}

/// A pass that does not yield to the abort within the stop timeout is reported, never
/// claimed stopped, and dispatches nothing more once it does return.
#[test]
fn stop_reports_a_pass_it_could_not_end() {
    let Some(hub) = hub() else { return };
    let runtime = runtime();
    let inbox = Inbox::new();
    let (a, b) = (residue_id("a"), residue_id("b"));
    let paths = [inbox.put(&a, &hook(LOCAL)), inbox.put(&b, &hook(LOCAL))];
    in_order(&[&paths[0], &paths[1]]);
    let (release, blocked) = mpsc::channel();
    let gate = Gate::new(&inbox, [(a.clone(), Step::Blocking(Mutex::new(blocked)))]);
    let drain = drain(&hub, &inbox, &gate);
    assert!(barrier(&runtime, &drain, EXPIRY).timed_out);
    let stopped = runtime.block_on(guarded(drain.stop(Duration::from_millis(200))));
    release.send(()).unwrap();
    assert!(
        stopped.is_err(),
        "stop does not claim a pass it could not end"
    );
    runtime
        .block_on(guarded(drain.stop(Duration::from_secs(10))))
        .expect("a later stop proves the released pass ended");
    assert_eq!(gate.calls(), vec![a], "nothing dispatches after stop");
    assert!(paths[1].exists());
    assert!(!processed(&runtime, &inbox, &b));
}

/// The recovery step runs the barrier with the stated budget and poll.
#[test]
fn recovery_step_runs_the_barrier() {
    let Some(hub) = hub() else { return };
    let runtime = runtime();
    let timing = BarrierTiming::resolve(|_| None).expect("valid barrier defaults");
    assert_eq!(timing.budget, BARRIER_BUDGET);
    assert_eq!(timing.hard_limit, BARRIER_HARD_LIMIT);
    assert_eq!(timing.poll, BARRIER_POLL);
    let inbox = Inbox::new();
    inbox.put(&residue_id("held"), &hook(LOCAL));
    let lock = hold_drain_lock(&inbox);
    let gate = Gate::new(&inbox, []);
    let drain = drain(&hub, &inbox, &gate);
    let context = FamilyContext::unconfigured();
    let input = StepInput {
        spawn: SpawnKind::FirstStart,
        restart_horizon_ms: HORIZON_MS,
        drain: None,
        outcome: None,
        barrier: None,
        barrier_complete: None,
    };
    let started = Instant::now();
    let output = runtime
        .block_on(guarded(drain.run(&context, input)))
        .expect("the step returns");
    assert!(started.elapsed() >= BARRIER_BUDGET);
    drop(lock);
    assert_eq!(
        output,
        StepOutput::Drain(timed_out(0, &[], &[LOCAL], (1, 0, 0)))
    );
}

/// A refusal whose quarantine did nothing, because the dispatcher replaced the file and holds
/// its claim, is not progress: Python counts a refusal only once its file is quarantined.
#[test]
fn refusal_whose_file_was_replaced_counts_nothing() {
    let Some(hub) = hub() else { return };
    let runtime = runtime();
    let inbox = Inbox::new();
    let id = residue_id("auth-replaced");
    let path = inbox.put(&id, &hook(LOCAL));
    let before = inode(&path);
    let replacement = serde_json::to_vec(&hook(LOCAL_TWO)).unwrap();
    let gate = Gate::new(
        &inbox,
        [(id.clone(), Step::ReplaceRejected(replacement.clone()))],
    );
    let pass = runtime
        .block_on(drain(&hub, &inbox, &gate).drain_once(HORIZON_MS))
        .expect("the pass returns its fields");
    assert_eq!(pass, fields(0, 1, 0, 0));
    assert_eq!(
        fs::read(&path).unwrap(),
        replacement,
        "the replacement stays"
    );
    assert_ne!(inode(&path), before);
    assert!(
        marker(&runtime, &inbox, &id).is_some(),
        "the dispatcher's processing claim is kept"
    );
    assert!(inbox.quarantined().is_empty());

    // Fed only by such refusals, the barrier's budget never renews.
    let inbox = Inbox::new();
    inbox.put(&id, &hook(LOCAL));
    let gate = Gate::new(&inbox, [(id.clone(), Step::ReplaceRejected(replacement))]);
    let fields_after = barrier(&runtime, &drain(&hub, &inbox, &gate), EXPIRY);
    assert_eq!(fields_after, timed_out(0, &[], &[LOCAL_TWO], (1, 0, 0)));
    assert_eq!(gate.calls(), vec![id]);
}

/// A refusal whose file moved to quarantine counts once and then releases the dispatcher's
/// processing claim by envelope id: the file is gone by then, so no file identity could.
#[test]
fn quarantined_refusal_releases_its_processing_claim() {
    let Some(hub) = hub() else { return };
    let runtime = runtime();
    let inbox = Inbox::new();
    let id = residue_id("auth-claimed");
    let path = inbox.put(&id, &hook(LOCAL));
    let gate = Gate::new(&inbox, [(id.clone(), Step::ClaimRejected)]);
    let pass = runtime
        .block_on(drain(&hub, &inbox, &gate).drain_once(HORIZON_MS))
        .expect("the pass returns its fields");
    assert_eq!(pass, fields(1, 0, 0, 0));
    assert!(!path.exists());
    assert_eq!(inbox.quarantined(), vec!["replay_auth_rejected"]);
    assert_eq!(marker(&runtime, &inbox, &id), None, "the claim is released");
    assert!(!processed(&runtime, &inbox, &id));
}

/// T-17 (record.md:2799): a backlog that settles a hook inside every budget still ends at the
/// hard limit, timed out with residue left, while its pass runs on. Python has no bound.
#[test]
fn renewals_stop_at_the_hard_limit() {
    let Some(hub) = hub() else { return };
    let runtime = runtime();
    let inbox = Inbox::new();
    let ids: Vec<String> = (0..16)
        .map(|n| residue_id(&format!("steady-{n:02}")))
        .collect();
    for id in &ids {
        inbox.put(id, &hook(LOCAL));
    }
    // Each hook settles about every half second, well inside the budget, so only the hard
    // limit can end the barrier before the eight-second backlog is done.
    let gate = Gate::new(
        &inbox,
        ids.iter()
            .map(|id| (id.clone(), Step::Slow(Duration::from_millis(500)))),
    );
    let hard = Duration::from_secs(4);
    let started = Instant::now();
    let fields_after = runtime
        .block_on(guarded(drain(&hub, &inbox, &gate).barrier(
            HORIZON_MS,
            EXPIRY,
            hard,
            BARRIER_POLL,
        )))
        .expect("the barrier returns its fields");
    let elapsed = started.elapsed();
    assert!(
        fields_after.timed_out,
        "the hard limit ends a barrier that keeps renewing: {fields_after:?}"
    );
    assert!(elapsed >= hard, "the barrier ran to its hard limit");
    assert!(
        fields_after.residue_hook_count > 0,
        "the backlog is not done"
    );
    assert!(fields_after.replayed < 16);
}

/// T-4 (record.md:2786): a drain error ends the pass, so the barrier fails and the recovery
/// order skips the classification, fail-closed. Python parity: the hook's ledger read
/// (`src/gobby/hooks/inbox.py:587-589`) has no try, and `read_envelope_marker`
/// (`src/gobby/hooks/envelope_dedupe.py:299-302`) catches only a missing marker, so the raise
/// ends the pass (`inbox.py:539-549`, `:865`). Here the ledger cannot be read before dispatch.
#[test]
fn an_unreadable_ledger_fails_the_pass_and_the_barrier() {
    let Some(hub) = hub() else { return };
    let runtime = runtime();
    let inbox = Inbox::new();
    let path = inbox.put(&residue_id("unread-ledger"), &hook(LOCAL));
    // The ledger's directory is a plain file, so reading the hook's marker fails.
    fs::write(inbox.path().join("processed"), b"").unwrap();
    let gate = Gate::new(&inbox, []);
    let drain = drain(&hub, &inbox, &gate);
    let pass = runtime.block_on(guarded(drain.drain_once(HORIZON_MS)));
    let barrier = runtime.block_on(guarded(drain.barrier(
        HORIZON_MS,
        EXPIRY,
        BARRIER_HARD_LIMIT,
        BARRIER_POLL,
    )));
    pass.expect_err("an unreadable ledger fails the pass");
    barrier.expect_err("an unreadable ledger fails the barrier");
    assert!(gate.calls().is_empty());
    assert!(path.exists(), "the file is kept for a later pass");
}

/// T-4 native difference: a hook file the drain cannot read is retained, the pass goes on, and
/// the barrier times out with it counted as residue. Python's `load_envelope`
/// (`src/gobby/hooks/inbox_envelopes.py:144-156`) quarantines it; the drain cannot, because
/// it moves a file only through an open handle.
#[test]
fn an_unreadable_hook_is_retained_as_residue() {
    use std::os::unix::fs::PermissionsExt;
    let Some(hub) = hub() else { return };
    let runtime = runtime();
    let inbox = Inbox::new();
    let path = inbox.put(&residue_id("unreadable"), &hook(LOCAL));
    fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
    let refused = fs::File::open(&path).is_err();
    let gate = Gate::new(&inbox, []);
    let drain = drain(&hub, &inbox, &gate);
    let pass = runtime.block_on(guarded(drain.drain_once(HORIZON_MS)));
    let fields_after = barrier(&runtime, &drain, Duration::from_millis(300));
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(refused, "mode 000 refuses this test's reads");
    pass.expect("an unreadable hook leaves the pass going");
    assert!(fields_after.timed_out, "{fields_after:?}");
    assert_eq!(fields_after.residue_hook_count, 1, "{fields_after:?}");
    assert!(gate.calls().is_empty());
    assert!(path.exists(), "the file is kept for a later pass");
}

/// T-4: a receipt whose acknowledgment cannot be marked fails the pass. Retained, it would be
/// counted as a receipt, never residue, so the barrier would answer clean.
#[test]
fn a_receipt_whose_ack_cannot_be_marked_fails_the_pass_and_the_barrier() {
    let Some(hub) = hub() else { return };
    let runtime = runtime();
    let inbox = Inbox::new();
    let path = inbox.put(&live_id("ack"), &receipt("n-1-original"));
    let before = inode(&path);
    // The ledger's directory is a plain file, so every ledger write fails.
    fs::write(inbox.path().join("processed"), b"").unwrap();
    let drain = HubInboxDrain::new(
        hub.pool.clone(),
        inbox.home(),
        inbox.path(),
        Gate::new(&inbox, []),
        Acks::answering(ReceiptAckOutcome::Committed {
            carrying_envelope_ids: Vec::new(),
        }),
    );
    let pass = runtime.block_on(guarded(drain.drain_once(HORIZON_MS)));
    let barrier = runtime.block_on(guarded(drain.barrier(
        HORIZON_MS,
        EXPIRY,
        BARRIER_HARD_LIMIT,
        BARRIER_POLL,
    )));
    pass.expect_err("an unmarked acknowledgment fails the pass");
    barrier.expect_err("an unmarked acknowledgment fails the barrier");
    assert_eq!(inode(&path), before, "the claim is restored in place");
}

/// T-4: a settled hook that cannot be marked processed fails the pass; the file stays.
#[test]
fn a_settled_hook_that_cannot_be_marked_fails_the_pass() {
    let Some(hub) = hub() else { return };
    let runtime = runtime();
    let inbox = Inbox::new();
    let id = residue_id("unmarked");
    let path = inbox.put(&id, &hook(LOCAL));
    let gate = Gate::new(&inbox, [(id.clone(), Step::BreakLedger)]);
    let pass = runtime.block_on(guarded(drain(&hub, &inbox, &gate).drain_once(HORIZON_MS)));
    pass.expect_err("an unmarked settlement fails the pass");
    assert_eq!(gate.calls(), vec![id]);
    assert!(path.exists(), "the file is kept for a later pass");
}

/// T-4, exactly once: the dispatcher finalized the hook's mark, the drain's own mark fails,
/// and the pass fails with the file kept. Once the ledger is back, the next pass finds the
/// mark and unlinks the file without dispatching it again. Python parity: the route marks
/// the envelope processed (`src/gobby/servers/routes/mcp/hooks.py:326-337`), so after the
/// drain's raise at `inbox.py:659` the next pass unlinks it as processed (`:598-601`).
#[test]
fn a_finalized_hook_is_not_dispatched_again_after_its_mark_fails() {
    let Some(hub) = hub() else { return };
    let runtime = runtime();
    let inbox = Inbox::new();
    let id = residue_id("finalized");
    let path = inbox.put(&id, &hook(LOCAL));
    let gate = Gate::new(&inbox, [(id.clone(), Step::FinalizeThenBreakLedger)]);
    let drain = drain(&hub, &inbox, &gate);
    let failed = runtime.block_on(guarded(drain.drain_once(HORIZON_MS)));
    assert!(path.exists(), "the file is kept while the ledger is broken");
    repair_ledger(&inbox);
    let healthy = runtime.block_on(guarded(drain.drain_once(HORIZON_MS)));
    failed.expect_err("the failed mark fails the pass");
    healthy.expect("the repaired ledger drains");
    assert_eq!(gate.calls(), vec![id.clone()], "dispatched exactly once");
    assert!(!path.exists(), "the processed hook is unlinked");
    assert!(processed(&runtime, &inbox, &id));
}

/// T-4: the pass ends at its first failing file. Only that hook's mark fails and the rest
/// of the ledger stays usable, so a pass that went on would dispatch the files after it;
/// they are not dispatched, claimed or moved, and a later healthy pass drains them.
#[test]
fn a_failing_file_ends_the_pass_and_leaves_the_rest_for_later() {
    let Some(hub) = hub() else { return };
    let runtime = runtime();
    let inbox = Inbox::new();
    let (first, second, third) = (
        residue_id("first"),
        residue_id("second"),
        residue_id("third"),
    );
    let paths = [&first, &second, &third].map(|id| inbox.put(id, &hook(LOCAL)));
    in_order(&paths.each_ref().map(PathBuf::as_path));
    let before = paths.each_ref().map(|path| inode(path));
    let gate = Gate::new(&inbox, [(first.clone(), Step::FinalizeThenPinMarker)]);
    let drain = drain(&hub, &inbox, &gate);
    runtime
        .block_on(guarded(drain.drain_once(HORIZON_MS)))
        .expect_err("the first file fails the pass");
    assert_eq!(
        gate.calls(),
        vec![first.clone()],
        "the pass stopped at the failure"
    );
    assert_eq!(
        paths.each_ref().map(|path| inode(path)),
        before,
        "no file was moved or replaced"
    );
    assert_eq!(
        [&second, &third].map(|id| marker(&runtime, &inbox, id)),
        [None, None],
        "nothing later was claimed or marked"
    );
    repair_marker(&inbox);
    runtime
        .block_on(guarded(drain.drain_once(HORIZON_MS)))
        .expect("a healthy pass drains the rest");
    assert_eq!(gate.calls(), vec![first, second, third]);
    assert!(
        paths.iter().all(|path| !path.exists()),
        "every hook is drained"
    );
}

/// T-4: a failed pass names the file and the error's kind only, never the inbox's path or
/// anything from the envelope.
#[test]
fn a_failed_pass_names_only_the_file_and_the_error_kind() {
    const SENTINEL: &str = "sentinel-7f3c-envelope-content";
    let Some(hub) = hub() else { return };
    let runtime = runtime();
    let inbox = Inbox::new();
    let id = residue_id("named");
    let mut envelope = hook(LOCAL);
    envelope["headers"]["X-Sentinel"] = json!(SENTINEL);
    envelope["input_data"]["sentinel"] = json!(SENTINEL);
    inbox.put(&id, &envelope);
    fs::write(inbox.path().join("processed"), b"").unwrap();
    let gate = Gate::new(&inbox, []);
    let error = runtime
        .block_on(guarded(drain(&hub, &inbox, &gate).drain_once(HORIZON_MS)))
        .expect_err("an unreadable ledger fails the pass");
    let inbox_path = inbox.path().display().to_string();
    // The message is the text a log line or a degraded cause carries.
    let gobby_core::family::lifecycle::HookError::Ordinary { message } = &error else {
        panic!("a failed pass is ordinary: {error:?}");
    };
    for text in [message.clone(), format!("{error:?}")] {
        assert!(
            text.contains(&format!("{id}.json")),
            "names the file: {text}"
        );
        assert!(!text.contains(SENTINEL), "no envelope content: {text}");
        assert!(!text.contains(&inbox_path), "no inbox path: {text}");
    }
}

/// T-4: a settled hook whose file cannot be unlinked fails the pass and the barrier, with
/// its mark kept. Once the inbox is writable, the next pass unlinks it without dispatch.
/// Python parity: `unlink_envelope` (`inbox.py:673`) has no try.
#[test]
fn a_settled_hook_that_cannot_be_unlinked_fails_the_pass_and_the_barrier() {
    use std::os::unix::fs::PermissionsExt;
    let Some(hub) = hub() else { return };
    let runtime = runtime();
    let inbox = Inbox::new();
    /// Makes the inbox writable again on every exit, a panic included, so its TempDir can
    /// be removed.
    struct Writable(PathBuf);
    impl Drop for Writable {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
        }
    }
    let id = residue_id("pinned");
    let path = inbox.put(&id, &hook(LOCAL));
    let writable = Writable(inbox.path());
    let gate = Gate::new(&inbox, [(id.clone(), Step::FinalizeThenLockInbox)]);
    let drain = drain(&hub, &inbox, &gate);
    let pass = runtime.block_on(guarded(drain.drain_once(HORIZON_MS)));
    let refused = fs::write(inbox.path().join("probe"), b"").is_err();
    let barrier = runtime.block_on(guarded(drain.barrier(
        HORIZON_MS,
        EXPIRY,
        BARRIER_HARD_LIMIT,
        BARRIER_POLL,
    )));
    drop(writable);
    let kept = path.exists();
    let healthy = runtime.block_on(guarded(drain.drain_once(HORIZON_MS)));
    assert!(refused, "a read-only inbox refuses this test's writes");
    pass.expect_err("a failed unlink fails the pass");
    barrier.expect_err("a failed unlink fails the barrier");
    assert!(kept, "the file is kept while it cannot be unlinked");
    assert!(processed(&runtime, &inbox, &id), "the mark is kept");
    healthy.expect("a writable inbox drains");
    assert_eq!(gate.calls(), vec![id], "dispatched exactly once");
    assert!(!path.exists());
}
