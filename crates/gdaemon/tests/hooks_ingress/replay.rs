//! An inbox envelope replayed without a request: it takes the claim, the session queue and the
//! settlement of a live hook, and nobody is there to answer for it.
//!
//! Every row FAILS at RED, where a replay runs nothing and answers `Failed`. The rows whose door
//! installs no shared `Door` are all the others of this harness: they guard that the router then
//! keeps its own queue (`queued_claim_renews_and_lost_claim_never_dispatches`).

use std::net::SocketAddr;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gobby_core::family::Extensions as ContextExtensions;
use gobby_core::hook_ledger::EpochScope;
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::FrontDoor;
use gobby_ingress::adapter_execution::{
    AdapterExecution, AdapterExecutionError, AdapterOutcome, AdmittedDelivery,
};
use gobby_ingress::{Door, REPLAYED_HOLD_REASON, Replay, ReplayOutcome};
use serde_json::{Value, json};
use tokio::task::JoinHandle;
use uuid::Uuid;

use super::answer_hold::{Broken, waiting_on};
use super::session_credential::{assert_stores_no_token, minted_answer};
use super::{
    BOUND, Gate, HUB_MACHINE_ID, Home, PEER, REMOTE_MACHINE_ID, SESSION_ID, ScriptedAdapter, Step,
    encodes_denial, envelope, hook_post, observe, redeliver_until_settled, scripted_door_with,
    session_post,
};

const ENVELOPE_ID: &str = "n-1767225600000-fixture-replayed";
/// How long a queued hook is watched for a start it must not make.
const WATCH: Duration = Duration::from_millis(300);

type Run = BoxFut<'static, Result<AdapterOutcome, AdapterExecutionError>>;

/// One hub home, its live router and the `Door` that router shares with the replays.
struct Shared {
    home: Home,
    door: Arc<Door>,
    live: FrontDoor,
    adapter: Arc<ScriptedAdapter>,
}

impl Shared {
    /// `timeout` bounds the live hooks, in seconds.
    fn new(steps: impl IntoIterator<Item = Step>, timeout: f64) -> Self {
        let home = Home::new(Some(HUB_MACHINE_ID));
        let door = Arc::new(Door::default());
        let adapter = ScriptedAdapter::new(steps);
        let mut extensions = ContextExtensions::new();
        extensions.insert_shared(Arc::clone(&door));
        let live = scripted_door_with(
            &home.path,
            Arc::clone(&adapter),
            json!({"hooks.adapter_timeout": timeout}),
            extensions,
        );
        Self {
            home,
            door,
            live,
            adapter,
        }
    }

    /// Replays `body` as `ENVELOPE_ID` in the queue of `SESSION_ID`, through `run`.
    fn start(
        &self,
        body: Value,
        timeout: Duration,
        run: impl FnOnce(AdmittedDelivery) -> Run + Send + 'static,
    ) -> JoinHandle<ReplayOutcome> {
        let (door, ledger) = (Arc::clone(&self.door), self.home.ledger());
        tokio::spawn(async move {
            let replay = Replay {
                ledger: &ledger,
                envelope_id: ENVELOPE_ID,
                envelope: &body,
                hub: uuid(HUB_MACHINE_ID),
                session: Some(uuid(SESSION_ID)),
                timeout,
            };
            door.replay(replay, run).await
        })
    }

    /// A replay of `body` that the scripted adapter runs.
    fn scripted(&self, body: Value, timeout: Duration) -> JoinHandle<ReplayOutcome> {
        let adapter = Arc::clone(&self.adapter);
        self.start(body, timeout, move |delivery| {
            Box::pin(async move { adapter.execute(delivery).await })
        })
    }

    async fn marker(&self) -> Option<Value> {
        let marker = self.home.ledger().marker(ENVELOPE_ID).await;
        marker.expect("the marker read")
    }

    /// Sends `body` live as `envelope_id` in the queue of `SESSION_ID` and observes its answer.
    async fn post(&self, envelope_id: &str, body: &Value) -> Value {
        let peer: SocketAddr = PEER.parse().expect("the peer address");
        let post = session_post(envelope_id, body, SESSION_ID);
        observe(self.live.handle(post, peer, false).await).await
    }
}

fn uuid(id: &str) -> Uuid {
    Uuid::parse_str(id).expect("a UUID")
}

fn notification() -> Value {
    envelope(HUB_MACHINE_ID, json!("Notification"))
}

async fn ended(replay: JoinHandle<ReplayOutcome>) -> ReplayOutcome {
    tokio::time::timeout(BOUND, replay)
        .await
        .expect("the replay never ended")
        .expect("the replay panicked")
}

/// What a delivery says about who sent it.
fn sender(delivery: &AdmittedDelivery) -> Value {
    json!({
        "agent": delivery.verified_agent.is_some(),
        "key": delivery.key_machine,
        "peer": delivery.peer.is_some(),
        "live": delivery.live_decision_id,
        "agent_run": delivery.agent_run,
        "local": matches!(delivery.scope, EpochScope::Local),
    })
}

/// A replay runs its hook once, as a local delivery nobody vouches for, and stores the answer. A
/// live redelivery then gets that answer and runs nothing. The session token the run minted is
/// stored nowhere.
#[tokio::test]
async fn a_replay_runs_once_unproven_and_stores_its_answer() {
    let shared = Shared::new([], 5.0);
    let senders = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&senders);

    let replay = shared.start(notification(), BOUND, move |delivery| {
        seen.lock().expect("the senders").push(sender(&delivery));
        Box::pin(async { Ok(minted_answer()) })
    });

    assert_eq!(ended(replay).await, ReplayOutcome::Settled);
    assert_eq!(
        *senders.lock().expect("the senders"),
        [json!({
            "agent": false, "key": null, "peer": false, "live": null, "agent_run": false,
            "local": true,
        })]
    );
    assert_stores_no_token(&shared.home, ENVELOPE_ID);
    assert_eq!(
        redeliver_until_settled(&shared.live, ENVELOPE_ID, SESSION_ID, &shared.adapter).await,
        json!({"status": 200, "body": {"continue": true}, "adapter_calls": 0})
    );
}

/// An envelope of another machine is refused before its claim. One the run itself refuses has its
/// claim released. Neither is stored, so the drain can quarantine the file.
#[tokio::test]
async fn a_replay_that_is_not_this_hubs_is_refused_and_stores_nothing() {
    let forbidden = AdapterExecutionError::Forbidden {
        code: "hook_machine_mismatch",
    };
    for (name, machine, calls) in [
        ("its envelope", REMOTE_MACHINE_ID, 0),
        ("its run", HUB_MACHINE_ID, 1),
    ] {
        let shared = Shared::new([Step::Fail(forbidden.clone())], 5.0);
        let body = envelope(machine, json!("Notification"));

        let outcome = ended(shared.scripted(body, BOUND)).await;

        assert_eq!(outcome, ReplayOutcome::MachineMismatch, "{name}");
        assert_eq!(shared.adapter.calls(), calls, "{name}");
        assert_eq!(shared.marker().await, None, "{name}");
    }
}

/// An envelope another owner is running is a duplicate, and one that already has its answer is
/// settled. Neither runs, and neither marker changes.
#[tokio::test]
async fn a_claimed_or_answered_envelope_is_not_run_again() {
    let shared = Shared::new([], 5.0);
    let ledger = shared.home.ledger();
    let token = ledger
        .claim(ENVELOPE_ID)
        .await
        .expect("the claim")
        .expect("a free envelope");
    let claimed = shared.marker().await;

    let outcome = ended(shared.scripted(notification(), BOUND)).await;
    assert_eq!(outcome, ReplayOutcome::Duplicate);
    assert_eq!(shared.marker().await, claimed, "the owner keeps its claim");

    let answer = Some(json!({"continue": true, "systemMessage": "the first answer"}));
    let stored = ledger.finalize(ENVELOPE_ID, &token, answer, Some("Notification"));
    assert!(stored.await.expect("the finalize"));
    let answered = shared.marker().await;

    let outcome = ended(shared.scripted(notification(), BOUND)).await;
    assert_eq!(outcome, ReplayOutcome::Settled);
    assert_eq!(shared.marker().await, answered, "the first answer stays");
    assert_eq!(shared.adapter.calls(), 0);
}

/// Each way a run fails, and whether its envelope keeps an answer. A daemon that could not run
/// the hook leaves the envelope for the next pass; a hook that failed is answered like a live one.
#[tokio::test]
async fn a_failed_replay_stores_an_answer_only_when_the_hook_itself_failed() {
    let text = || "synthetic failure".to_owned();
    for (error, outcome, stored) in [
        (
            AdapterExecutionError::Unavailable { message: text() },
            ReplayOutcome::Failed,
            false,
        ),
        (
            AdapterExecutionError::AgentRunIdentityPending { reason: text() },
            ReplayOutcome::Failed,
            false,
        ),
        (
            AdapterExecutionError::DaemonNotReady { reason: text() },
            ReplayOutcome::Failed,
            false,
        ),
        (
            AdapterExecutionError::EvaluationTimedOut { message: text() },
            ReplayOutcome::AdapterTimeout,
            false,
        ),
        (
            AdapterExecutionError::Failed { message: text() },
            ReplayOutcome::Settled,
            true,
        ),
        (
            AdapterExecutionError::InvalidRequest { message: text() },
            ReplayOutcome::Settled,
            true,
        ),
    ] {
        let name = format!("{error:?}");
        let shared = Shared::new([Step::Fail(error)], 5.0);

        let ended = ended(shared.scripted(notification(), BOUND)).await;

        assert_eq!(shared.adapter.calls(), 1, "{name}");
        assert_eq!(ended, outcome, "{name}");
        let status = shared.marker().await.map(|marker| marker["status"].clone());
        assert_eq!(status, stored.then(|| json!("processed")), "{name}");
    }
}

/// Marks its flag when the replay drops the execution that holds it.
struct DropFlag(Arc<AtomicBool>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// A replay that outlives its timeout drops its execution before it releases the claim, so its
/// late answer is never stored: the live redelivery runs the hook again and stores that answer.
#[tokio::test]
async fn a_replay_past_its_timeout_drops_its_late_answer_and_redelivery_reruns() {
    let gate = Gate::new(false);
    let Value::Object(late_response) = json!({"continue": false, "stopReason": "late first run"})
    else {
        unreachable!("a JSON object literal");
    };
    let first = AdapterOutcome {
        response: late_response,
        evaluated: true,
        credential: None,
        hold: None,
        notice: None,
    };
    let shared = Shared::new([Step::GatedOutcome(Arc::clone(&gate), first)], 5.0);
    let dropped = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&dropped);
    let adapter = Arc::clone(&shared.adapter);

    let replay = shared.start(
        notification(),
        Duration::from_millis(200),
        move |delivery| {
            let guard = DropFlag(flag);
            Box::pin(async move {
                let _guard = guard;
                adapter.execute(delivery).await
            })
        },
    );
    gate.wait_started().await;
    assert_eq!(ended(replay).await, ReplayOutcome::AdapterTimeout);
    // Door::replay drops the execution when its deadline select ends, before pending.release()
    // (gingress execute/replay.rs), so the flag is set once the timeout is reported.
    assert!(
        dropped.load(Ordering::Acquire),
        "timeout drops the first execution before the claim release"
    );
    gate.open();
    assert!(
        shared.marker().await.is_none(),
        "the released first run writes nothing before the redelivery"
    );

    assert_eq!(
        redeliver_until_settled(&shared.live, ENVELOPE_ID, SESSION_ID, &shared.adapter).await,
        json!({"status": 200, "body": {"continue": true}, "adapter_calls": 2})
    );
    let marker = shared.marker().await.expect("the stored answer");
    assert_eq!(marker["status"], json!("processed"));
    assert_eq!(marker["response"]["continue"], json!(true));
    assert!(
        marker["response"]["stopReason"].is_null(),
        "nothing from the first run is written after its release"
    );
}

/// The text of the one line a cut replay logs.
const CUT: &str = "replayed hook cut at its time limit";

/// Collects what the test thread logs.
#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Logs {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("the logs").extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Logs {
    fn capture() -> (Self, tracing::subscriber::DefaultGuard) {
        let logs = Self::default();
        let writer = logs.clone();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        (logs, tracing::subscriber::set_default(subscriber))
    }

    /// The only cut line logged since the last call.
    fn cut(&self) -> String {
        let bytes = std::mem::take(&mut *self.0.lock().expect("the logs"));
        let text = String::from_utf8(bytes).expect("UTF-8 logs");
        let lines: Vec<_> = text.lines().filter(|line| line.contains(CUT)).collect();
        assert_eq!(lines.len(), 1, "{text}");
        lines[0].to_owned()
    }
}

/// The number a log line gives `field`.
fn millis(line: &str, field: &str) -> u64 {
    line.split_whitespace()
        .find_map(|word| word.strip_prefix(field)?.strip_prefix('='))
        .and_then(|value| value.parse().ok())
        .unwrap_or_else(|| panic!("no {field} in {line}"))
}

/// #27453 (FAIL at RED, where a cut replay logs nothing). A replay cut at its timeout logs one
/// line: the stage it was in, its event type, its wait for the session's slot and the whole time.
/// A hook name its source does not declare is not repeated, and no id reaches the line.
#[tokio::test]
async fn a_replay_cut_at_its_timeout_logs_its_stage_event_type_and_time() {
    let limit = Duration::from_millis(200);
    let (logs, _guard) = Logs::capture();
    for (hook_type, event_type) in [
        ("session-start", "session_start"),
        ("synthetic-unlisted", "unlisted"),
    ] {
        let gate = Gate::new(false);
        let shared = Shared::new([Step::Gated(Arc::clone(&gate))], 5.0);
        let mut body = envelope(HUB_MACHINE_ID, json!(hook_type));
        body["input_data"]["cwd"] = json!("/synthetic/private-path");

        let outcome = ended(shared.scripted(body, limit)).await;

        assert_eq!(outcome, ReplayOutcome::AdapterTimeout, "{hook_type}");
        let line = logs.cut();
        assert!(line.contains("WARN"), "{line}");
        assert!(line.contains("stage=\"execution\""), "{line}");
        assert!(
            line.contains(&format!("event_type=\"{event_type}\"")),
            "{line}"
        );
        assert!(millis(&line, "elapsed_ms") >= 200, "{line}");
        assert!(
            millis(&line, "waited_ms") < millis(&line, "elapsed_ms"),
            "{line}"
        );
        for private in [
            "synthetic",
            ENVELOPE_ID,
            SESSION_ID,
            HUB_MACHINE_ID,
            "fixture",
        ] {
            assert!(!line.contains(private), "{private} in {line}");
        }
    }

    // The session's live hook holds the slot, so the replay never runs.
    let gate = Gate::new(false);
    let shared = Shared::new([Step::Gated(Arc::clone(&gate))], 5.0);
    let peer: SocketAddr = PEER.parse().expect("the peer address");
    let body = notification();
    let post = session_post("n-1767225600000-fixture-live", &body, SESSION_ID);
    let order = async {
        gate.wait_started().await;
        let outcome =
            ended(shared.scripted(envelope(HUB_MACHINE_ID, json!("session-start")), limit)).await;
        gate.open();
        outcome
    };
    let (answer, outcome) = tokio::join!(shared.live.handle(post, peer, false), order);

    assert_eq!(observe(answer).await["status"], 200);
    assert_eq!(outcome, ReplayOutcome::AdapterTimeout);
    assert_eq!(shared.adapter.calls(), 1, "only the live hook ran");
    let line = logs.cut();
    assert!(line.contains("stage=\"session_admission\""), "{line}");
    assert!(line.contains("event_type=\"session_start\""), "{line}");
    assert!(millis(&line, "waited_ms") >= 200, "{line}");
    assert!(millis(&line, "elapsed_ms") >= 200, "{line}");
}

/// A live hook outlives its timeout and then asks for an approval, so its envelope is released.
/// The replay asks for one again. Nobody is there to give it: the hold never runs, so it writes
/// no interaction, turn wait or frame, and the stored answer is a denial of its own, never the
/// adapter's allow.
#[tokio::test]
async fn a_replayed_hold_is_denied_and_asks_nobody() {
    let hold = Arc::new(Broken::default());
    let late = Gate::new(false);
    let shared = Shared::new(
        [
            Step::GatedOutcome(Arc::clone(&late), waiting_on(&hold)),
            Step::Outcome(waiting_on(&hold)),
        ],
        0.2,
    );
    let peer: SocketAddr = PEER.parse().expect("the peer address");
    let body = envelope(HUB_MACHINE_ID, json!("PreToolUse"));

    let left = shared
        .live
        .handle(hook_post(ENVELOPE_ID, &body, None), peer, false)
        .await;
    assert_eq!(observe(left).await["status"], 503, "the live request left");
    late.wait_started().await;
    late.open();

    let deadline = tokio::time::Instant::now() + BOUND;
    let outcome = loop {
        let outcome = ended(shared.scripted(body.clone(), BOUND)).await;
        if outcome != ReplayOutcome::Duplicate {
            break outcome;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the late live hook never released its envelope"
        );
        // test-quality: allow SLEEP_IN_TEST -- a poll for the marker file a detached task releases; there is no change to wait on
        tokio::time::sleep(Duration::from_millis(50)).await;
    };

    assert_eq!(outcome, ReplayOutcome::Settled);
    assert_eq!(shared.adapter.calls(), 2, "the live run and the replay");
    assert_eq!(hold.asked.load(Ordering::SeqCst), 0, "nobody is asked");
    let marker = shared.marker().await.expect("the stored answer");
    let answer = &marker["response"];
    assert!(encodes_denial(answer), "{answer}");
    let text = answer.to_string();
    assert!(text.contains(REPLAYED_HOLD_REASON), "{answer}");
    assert!(!text.contains("not answered yet"), "{answer}");
}

/// #27148 (FAIL at RED, where the denial is the neutral `continue: false` block). A replayed
/// hold's denial takes its source's block shape, a declared native choice: a Claude Stop stores
/// Claude's block, whose `continue` stays true, with exactly the replayed-hold reason.
#[tokio::test]
async fn a_replayed_hold_denial_takes_its_sources_block_shape() {
    let hold = Arc::new(Broken::default());
    let shared = Shared::new([Step::Outcome(waiting_on(&hold))], 5.0);
    let body = envelope(HUB_MACHINE_ID, json!("Stop"));

    let outcome = ended(shared.scripted(body, BOUND)).await;

    assert_eq!(outcome, ReplayOutcome::Settled);
    assert_eq!(hold.asked.load(Ordering::SeqCst), 0, "nobody is asked");
    let marker = shared.marker().await.expect("the stored answer");
    assert_eq!(
        marker["response"],
        json!({"continue": true, "decision": "block", "reason": REPLAYED_HOLD_REASON})
    );
}

/// A live hook waits behind the replay its session is running.
#[tokio::test]
async fn a_live_hook_waits_for_its_sessions_replay() {
    let (first, second) = (Gate::new(false), Gate::new(false));
    let shared = Shared::new(
        [
            Step::Gated(Arc::clone(&first)),
            Step::Gated(Arc::clone(&second)),
        ],
        5.0,
    );
    let mut replay = shared.scripted(notification(), BOUND);
    tokio::select! {
        biased;
        ended = &mut replay => panic!("the replay ended before its run: {ended:?}"),
        () = first.wait_started() => {}
    }

    let peer: SocketAddr = PEER.parse().expect("the peer address");
    let body = notification();
    let post = session_post("n-1767225600000-fixture-live", &body, SESSION_ID);
    let order = async {
        // test-quality: allow SLEEP_IN_TEST -- a window in which the queued hook must not start; a start would show at once
        tokio::time::sleep(WATCH).await;
        assert_eq!(shared.adapter.calls(), 1, "the live hook waits its turn");
        first.open();
        second.wait_started().await;
        second.open();
    };
    let (answer, ()) = tokio::join!(shared.live.handle(post, peer, false), order);

    assert_eq!(observe(answer).await["status"], 200);
    assert_eq!(ended(replay).await, ReplayOutcome::Settled);
}

/// A replay waits behind the live hook its session is running.
#[tokio::test]
async fn a_replay_waits_for_its_sessions_live_hook() {
    let (first, second) = (Gate::new(false), Gate::new(false));
    let shared = Shared::new(
        [
            Step::Gated(Arc::clone(&first)),
            Step::Gated(Arc::clone(&second)),
        ],
        5.0,
    );
    let peer: SocketAddr = PEER.parse().expect("the peer address");
    let body = notification();
    let post = session_post("n-1767225600000-fixture-live", &body, SESSION_ID);
    let order = async {
        first.wait_started().await;
        let replay = shared.scripted(notification(), BOUND);
        // test-quality: allow SLEEP_IN_TEST -- a window in which the queued replay must not start; a start would show at once
        tokio::time::sleep(WATCH).await;
        assert!(!replay.is_finished(), "the replay waits its turn");
        assert_eq!(shared.adapter.calls(), 1, "the replay waits its turn");
        first.open();
        second.wait_started().await;
        second.open();
        ended(replay).await
    };
    let (answer, outcome) = tokio::join!(shared.live.handle(post, peer, false), order);

    assert_eq!(observe(answer).await["status"], 200);
    assert_eq!(outcome, ReplayOutcome::Settled);
}

// RED 5070: a live claimant mismatch is recorded on its envelope's marker, and the replay of
// that envelope runs nothing. Only `session_claimant_mismatch` is recorded; the other claimant
// refusals keep Python's unproven replay.

/// The claim refusal of a hook another CLI sent (session_claimant.py `SESSION_CLAIMANT_MISMATCH`).
const MISMATCH: &str = "session_claimant_mismatch";

fn refusal(code: &'static str) -> AdapterExecutionError {
    AdapterExecutionError::Forbidden { code }
}

/// R1 (FAIL at RED: nothing is recorded, so the replay runs and settles). A live hook whose claim
/// is refused as another CLI's keeps that refusal on its envelope's marker. Its replay runs
/// nothing: no rule pass, no session token, no settled claim and no stored answer, and it does
/// not settle. This row covers the mismatch case `c4_a_refused_hook_replays_unproven_and_settles_no_owner`
/// no longer replays.
#[tokio::test]
async fn a_replay_after_a_live_claimant_mismatch_runs_nothing() {
    let shared = Shared::new([Step::Fail(refusal(MISMATCH))], 5.0);
    let body = notification();

    assert_eq!(
        shared.post(ENVELOPE_ID, &body).await,
        json!({"status": 403, "body": {"code": MISMATCH}})
    );
    let recorded = shared.marker().await;
    assert_eq!(
        recorded.as_ref().map(|marker| marker["refused"].clone()),
        Some(json!(MISMATCH)),
        "the live refusal is recorded"
    );

    let outcome = ended(shared.scripted(body, BOUND)).await;

    assert_eq!(outcome, ReplayOutcome::Duplicate);
    assert_eq!(shared.adapter.calls(), 1, "only the live run");
    assert_eq!(shared.marker().await, recorded, "the replay stores nothing");
}

/// R2 (PASS at RED). The other claimant refusals record nothing, so their replay runs unproven and
/// settles, as Python's does.
#[tokio::test]
async fn a_replay_after_another_live_claim_refusal_runs_unproven() {
    for code in ["claimant_unverified", "session_startup_unpinned"] {
        let shared = Shared::new([Step::Fail(refusal(code))], 5.0);
        let body = notification();

        assert_eq!(
            shared.post(ENVELOPE_ID, &body).await,
            json!({"status": 403, "body": {"code": code}}),
            "{code}"
        );
        assert_eq!(shared.marker().await, None, "{code}: nothing is recorded");

        let outcome = ended(shared.scripted(body, BOUND)).await;

        assert_eq!(outcome, ReplayOutcome::Settled, "{code}");
        assert_eq!(
            shared.adapter.calls(),
            2,
            "{code}: the live run and the replay"
        );
    }
}

/// R5 (PASS at RED: the failed release also leaves the claim). A live claimant mismatch whose
/// record cannot be written leaves its envelope claimed, so the replay runs nothing. The marker
/// folder is read-only while the refusal is answered. This holds while the refused claim's lease
/// is active: once it lapses, `clear_stale` removes the claim and the envelope replays unproven,
/// as Python's does (named limit N1).
#[tokio::test]
#[cfg(unix)]
async fn an_unwritten_claimant_mismatch_record_lets_nothing_run() {
    let gate = Gate::new(false);
    let shared = Shared::new([Step::GatedFail(Arc::clone(&gate), refusal(MISMATCH))], 5.0);
    let processed = shared.home.path.join("hooks/inbox/processed");
    let body = notification();
    let read_only = async {
        gate.wait_started().await;
        let writable = std::fs::metadata(&processed)
            .expect("the marker folder")
            .permissions();
        let mut read_only = writable.clone();
        read_only.set_mode(0o500);
        std::fs::set_permissions(&processed, read_only).expect("a read-only marker folder");
        gate.open();
        writable
    };

    let (_answer, writable) = tokio::join!(shared.post(ENVELOPE_ID, &body), read_only);
    std::fs::set_permissions(&processed, writable).expect("the marker folder writable again");

    let outcome = ended(shared.scripted(body, BOUND)).await;

    assert_eq!(outcome, ReplayOutcome::Duplicate);
    assert_eq!(shared.adapter.calls(), 1, "only the live run");
}

/// R6b (PASS at RED). An unreadable marker reads as an answered envelope, so its replay runs
/// nothing and leaves the marker as it was. This holds within the replay grace window: after
/// `ENVELOPE_REPLAY_GRACE_SECONDS`, `clear_stale` removes the marker and the envelope replays
/// unproven (named limit N2).
#[tokio::test]
async fn a_replay_over_an_unreadable_marker_runs_nothing() {
    let shared = Shared::new([], 5.0);
    let marker = shared.home.marker_path(ENVELOPE_ID);
    std::fs::create_dir_all(marker.parent().expect("the marker folder")).expect("the folder");
    std::fs::write(&marker, b"{\"refused\": ").expect("an unreadable marker");

    let outcome = ended(shared.scripted(notification(), BOUND)).await;

    assert_eq!(outcome, ReplayOutcome::Duplicate);
    assert_eq!(shared.adapter.calls(), 0);
    assert_eq!(
        std::fs::read(&marker).expect("the marker"),
        b"{\"refused\": ",
        "the marker is unchanged"
    );
}

/// R9 (PASS at RED). A recorded refusal belongs to its own envelope: another envelope of the same
/// session replays and settles as before.
#[tokio::test]
async fn a_claimant_mismatch_record_stops_only_its_own_envelope() {
    let shared = Shared::new([Step::Fail(refusal(MISMATCH))], 5.0);
    let body = notification();

    let refused = shared.post("n-1767225600000-fixture-refused", &body).await;
    assert_eq!(refused["status"], 403);

    let outcome = ended(shared.scripted(body, BOUND)).await;

    assert_eq!(outcome, ReplayOutcome::Settled);
    assert_eq!(shared.adapter.calls(), 2, "the live run and the replay");
}

/// R6 (PASS at RED: the claim already refuses a marker that is not processing). A refusal record
/// that names no single code still stops its envelope: the replay runs nothing and leaves the
/// record as it was.
#[tokio::test]
async fn a_replay_over_a_malformed_refusal_record_runs_nothing() {
    for refused in [Value::Null, json!(42), json!([MISMATCH]), json!("")] {
        let shared = Shared::new([], 5.0);
        let marker = shared.home.marker_path(ENVELOPE_ID);
        std::fs::create_dir_all(marker.parent().expect("the marker folder")).expect("the folder");
        let record = json!({
            "envelope_id": ENVELOPE_ID,
            "status": "refused",
            "refused": refused,
            "owner_token": "00000000-0000-4000-8000-00000000f501",
        });
        std::fs::write(
            &marker,
            serde_json::to_vec(&record).expect("the record bytes"),
        )
        .expect("a malformed refusal record");

        let outcome = ended(shared.scripted(notification(), BOUND)).await;

        assert_eq!(outcome, ReplayOutcome::Duplicate, "{refused}");
        assert_eq!(shared.adapter.calls(), 0, "{refused}: nothing runs");
        assert_eq!(
            shared.marker().await,
            Some(record),
            "{refused}: the record stays"
        );
    }
}
