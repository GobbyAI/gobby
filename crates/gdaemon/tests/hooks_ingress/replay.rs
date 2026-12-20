//! An inbox envelope replayed without a request: it takes the claim, the session queue and the
//! settlement of a live hook, and nobody is there to answer for it.
//!
//! Every row FAILS at RED, where a replay runs nothing and answers `Failed`. The rows whose door
//! installs no shared `Door` are all the others of this harness: they guard that the router then
//! keeps its own queue (`queued_claim_renews_and_lost_claim_never_dispatches`).

use std::net::SocketAddr;
use std::sync::atomic::Ordering;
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

/// A replay that outlives its timeout ends there, and its late answer is still stored once, as a
/// live hook's is.
#[tokio::test]
async fn a_replay_past_its_timeout_stores_its_late_answer() {
    let gate = Gate::new(false);
    let shared = Shared::new([Step::Gated(Arc::clone(&gate))], 5.0);

    let replay = shared.scripted(notification(), Duration::from_millis(200));
    assert_eq!(ended(replay).await, ReplayOutcome::AdapterTimeout);
    gate.wait_started().await;
    gate.open();

    assert_eq!(
        redeliver_until_settled(&shared.live, ENVELOPE_ID, SESSION_ID, &shared.adapter).await,
        json!({"status": 200, "body": {"continue": true}, "adapter_calls": 1})
    );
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
