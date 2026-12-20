//! An answer that still waits on a person is not final: the door neither sends nor stores it until
//! its hold has answered. A hold that cannot answer is never an allow.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use gobby_core::route_family::BoxFut;
use gobby_ingress::adapter_execution::{
    AdapterExecution, AdapterExecutionError, AdapterOutcome, AdmittedDelivery, AnswerHold,
    PendingHold,
};
use serde_json::{Map, Value, json};
use tokio::sync::Notify;

use super::{
    BOUND, Gate, HUB_MACHINE_ID, Home, PEER, ScriptedAdapter, Step, continue_answer, envelope,
    hook_post, live_post, observe, observe_verdict, observe_with_calls, redeliver_until_settled,
    scripted_door,
};

type Held<'a> = BoxFut<'a, Result<Option<Map<String, Value>>, AdapterExecutionError>>;

/// A hold that cannot answer. It counts how often it was asked.
#[derive(Default)]
pub(super) struct Broken {
    pub(super) asked: AtomicUsize,
    panics: bool,
}

impl AnswerHold for Broken {
    fn hold<'a>(&'a self, _: &'a Map<String, Value>) -> Held<'a> {
        Box::pin(async {
            self.asked.fetch_add(1, Ordering::SeqCst);
            assert!(!self.panics, "the fixture hold panics");
            Err(AdapterExecutionError::Failed {
                message: "synthetic hold failure".into(),
            })
        })
    }
}

/// A hold whose person gives this answer.
struct Answers(Value);

impl AnswerHold for Answers {
    fn hold<'a>(&'a self, _: &'a Map<String, Value>) -> Held<'a> {
        Box::pin(async { Ok(self.0.as_object().cloned()) })
    }
}

/// A hold nobody ever answers. It signals when its wait starts and when its wait is dropped.
#[derive(Default)]
struct Unanswered {
    started: Notify,
    dropped: Notify,
}

/// Signals when the wait that owns it is dropped.
struct Waiting<'a>(&'a Notify);

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

impl AnswerHold for Unanswered {
    fn hold<'a>(&'a self, _: &'a Map<String, Value>) -> Held<'a> {
        Box::pin(async {
            let _waiting = Waiting(&self.dropped);
            self.started.notify_one();
            std::future::pending().await
        })
    }
}

/// An allow that waits on `hold`. Its message tells it apart from a later run's answer.
pub(super) fn waiting_on(hold: &Arc<impl AnswerHold + 'static>) -> AdapterOutcome {
    let mut outcome = continue_answer();
    outcome
        .response
        .insert("systemMessage".into(), json!("not answered yet"));
    outcome.hold = Some(PendingHold(Arc::clone(hold) as Arc<dyn AnswerHold>));
    outcome
}

/// What a hold that cannot answer gets. The hook binary lets the tool run on an adapter timeout,
/// so this retry has its own kind.
fn hold_failed() -> Value {
    json!({"status": "retry", "retry_kind": "hold_failed"})
}

/// FAIL at RED: the door sends the waiting answer. A hold that fails or panics answers a retry
/// and releases the envelope, so a redelivery runs the hook again. That holds for a hook that is
/// not critical too, whose other failures continue.
#[tokio::test]
async fn a_hold_that_cannot_answer_is_retried() {
    for (name, panics) in [("fails", false), ("panics", true)] {
        let home = Home::new(Some(HUB_MACHINE_ID));
        let hold = Arc::new(Broken {
            panics,
            ..Broken::default()
        });
        let adapter = ScriptedAdapter::new([Step::Outcome(waiting_on(&hold))]);
        let door = scripted_door(&home.path, Arc::clone(&adapter), json!({}));
        let peer: SocketAddr = PEER.parse().expect("the peer address");
        let envelope_id = format!("n-1767225600000-fixture-hold-{name}");
        let body = envelope(HUB_MACHINE_ID, json!("Notification"));
        let post = || hook_post(&envelope_id, &body, None);

        let refused = observe(door.handle(post(), peer, false).await).await;
        assert_eq!(
            refused,
            json!({"status": 503, "body": hold_failed()}),
            "{name}"
        );
        assert_eq!(hold.asked.load(Ordering::SeqCst), 1, "{name}");

        let again = door.handle(post(), peer, false).await;
        assert_eq!(
            observe_with_calls(again, &adapter).await,
            json!({"status": 200, "body": {"continue": true}, "adapter_calls": 2}),
            "{name}: the redelivery runs again"
        );
    }
}

/// PASS at RED, where no hold runs: a guard for GREEN. A denial is final even when it carries a
/// hold: nobody is asked, and the denial goes out unchanged.
#[tokio::test]
async fn a_denial_with_a_hold_asks_nobody() {
    let home = Home::new(Some(HUB_MACHINE_ID));
    let hold = Arc::new(Broken::default());
    let mut denial = waiting_on(&hold);
    denial.response.insert("decision".into(), json!("block"));
    let want = Value::Object(denial.response.clone());
    let adapter = ScriptedAdapter::new([Step::Outcome(denial)]);
    let door = scripted_door(&home.path, adapter, json!({}));
    let peer: SocketAddr = PEER.parse().expect("the peer address");
    let body = envelope(HUB_MACHINE_ID, json!("Notification"));

    let post = hook_post("n-1767225600000-fixture-held-denial", &body, None);
    let answer = observe(door.handle(post, peer, false).await).await;

    assert_eq!(answer, json!({"status": 200, "body": want}));
    assert_eq!(hold.asked.load(Ordering::SeqCst), 0, "nobody is asked");
}

/// FAIL at RED on both answers: the door runs no hold. A live decision carries the verdict header
/// only with its final answer, so a failed hold's retry has none and the person's answer has it.
#[tokio::test]
async fn a_live_decision_carries_its_verdict_only_once_its_hold_answers() {
    let home = Home::new(Some(HUB_MACHINE_ID));
    let chosen = json!({"continue": true, "systemMessage": "the person's answer"});
    let adapter = ScriptedAdapter::new([
        Step::Outcome(waiting_on(&Arc::new(Broken::default()))),
        Step::Outcome(waiting_on(&Arc::new(Answers(chosen.clone())))),
    ]);
    let door = scripted_door(&home.path, Arc::clone(&adapter), json!({}));
    let peer: SocketAddr = PEER.parse().expect("the peer address");
    let body = envelope(HUB_MACHINE_ID, json!("PreToolUse"));

    let mut answers = Vec::new();
    for live in [
        "3eaf6c91-5da4-40b1-8243-6f8e0a5a7194",
        "4fb07da2-6eb5-41c2-9354-709f1b6b82a5",
    ] {
        let post = live_post(live, &body, "synthetic-held-live-session");
        answers.push(observe_verdict(door.handle(post, peer, false).await, &adapter).await);
    }

    assert_eq!(
        answers,
        [
            json!({"status": 503, "body": hold_failed(), "adapter_calls": 1, "verdict": null}),
            json!({"status": 200, "body": chosen, "adapter_calls": 2, "verdict": "evaluated"}),
        ]
    );
}

/// FAIL at RED: the door answers without waiting. A client that leaves while its hold waits drops
/// the hold and releases the envelope with nothing stored, so a redelivery runs again. Its answer
/// is then the stored one: the first delivery releases nothing a second time.
#[tokio::test]
async fn a_client_that_leaves_a_waiting_hold_releases_its_envelope() {
    const ENVELOPE_ID: &str = "n-1767225600000-fixture-left-hold";
    const SESSION: &str = "synthetic-left-hold-session";
    let home = Home::new(Some(HUB_MACHINE_ID));
    let hold = Arc::new(Unanswered::default());
    let adapter = ScriptedAdapter::new([Step::Outcome(waiting_on(&hold))]);
    let door = scripted_door(&home.path, Arc::clone(&adapter), json!({}));
    let peer: SocketAddr = PEER.parse().expect("the peer address");
    let body = envelope(HUB_MACHINE_ID, json!("Notification"));

    let mut request = Box::pin(door.handle(hook_post(ENVELOPE_ID, &body, None), peer, false));
    tokio::select! {
        biased;
        answer = &mut request => panic!("answered without waiting: {}", observe(answer).await),
        () = hold.started.notified() => {}
        () = tokio::time::sleep(BOUND) => panic!("the hold never started"),
    }
    drop(request);
    tokio::time::timeout(BOUND, hold.dropped.notified())
        .await
        .expect("the hold outlived its client");

    let ran_again = json!({"status": 200, "body": {"continue": true}, "adapter_calls": 2});
    for name in ["the redelivery runs again", "its answer is stored"] {
        let again = redeliver_until_settled(&door, ENVELOPE_ID, SESSION, &adapter).await;
        assert_eq!(again, ran_again, "{name}");
    }
}

/// Its first run answers with a hold once the test opens the gate; later runs just continue.
struct LateHold {
    gate: Arc<Gate>,
    hold: Arc<Broken>,
    calls: AtomicUsize,
}

impl AdapterExecution for LateHold {
    fn execute(
        &self,
        _: AdmittedDelivery,
    ) -> BoxFut<'_, Result<AdapterOutcome, AdapterExecutionError>> {
        Box::pin(async {
            if self.calls.fetch_add(1, Ordering::SeqCst) > 0 {
                return Ok(continue_answer());
            }
            self.gate.started.notify_one();
            self.gate.release.notified().await;
            Ok(waiting_on(&self.hold))
        })
    }
}

/// FAIL at RED: the late finalizer stores the waiting answer. An adapter that outlives its
/// timeout and then answers with a hold has its envelope released. Nobody is asked, because the
/// request has left, and a redelivery runs again instead of replaying an approval nobody gave.
#[tokio::test]
async fn a_late_answer_that_waits_on_a_person_is_never_stored() {
    const ENVELOPE_ID: &str = "n-1767225600000-fixture-late-hold";
    const SESSION: &str = "synthetic-late-hold-session";
    let home = Home::new(Some(HUB_MACHINE_ID));
    let adapter = Arc::new(LateHold {
        gate: Gate::new(false),
        hold: Arc::default(),
        calls: AtomicUsize::new(0),
    });
    let door = scripted_door(
        &home.path,
        Arc::clone(&adapter),
        json!({"hooks.adapter_timeout": 0.2}),
    );
    let peer: SocketAddr = PEER.parse().expect("the peer address");
    let body = envelope(HUB_MACHINE_ID, json!("Notification"));

    let left = door
        .handle(hook_post(ENVELOPE_ID, &body, None), peer, false)
        .await;
    assert_eq!(observe(left).await["status"], 503, "the request left");
    adapter.gate.wait_started().await;
    adapter.gate.open();

    // The helper counts a scripted adapter's runs; this door has its own adapter, so that count
    // is always zero.
    let uncounted = ScriptedAdapter::new([]);
    let again = redeliver_until_settled(&door, ENVELOPE_ID, SESSION, &uncounted).await;
    assert_eq!(
        again,
        json!({"status": 200, "body": {"continue": true}, "adapter_calls": 0}),
        "the redelivery runs again"
    );
    assert_eq!(adapter.calls.load(Ordering::SeqCst), 2);
    assert_eq!(adapter.hold.asked.load(Ordering::SeqCst), 0, "nobody asked");
}
