//! The line an adapter answer may carry for the person at the CLI: the live response shows it, the
//! envelope ledger never stores it, and its owner hears when the live answer was built.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use gobby_core::route_family::BoxFut;
use gobby_ingress::adapter_execution::{
    AdapterExecution, AdapterExecutionError, AdapterOutcome, AdmittedDelivery, AnswerNotice,
    LiveNotice,
};
use serde_json::{Value, json};

use super::{
    Gate, HUB_MACHINE_ID, Home, PEER, SESSION_ID, ScriptedAdapter, Step, continue_answer, envelope,
    observe, observe_with_calls, redeliver_until_settled, scripted_door, session_post,
};

/// A value no other part of a delivery or its marker prints.
const CODE: &str = "synthetic5window5code5564738291";

#[derive(Default)]
struct Line {
    sent: AtomicUsize,
}

impl Line {
    fn text() -> String {
        format!("Gobby is linking this window: {CODE}")
    }

    fn sent(&self) -> usize {
        self.sent.load(Ordering::SeqCst)
    }
}

impl LiveNotice for Line {
    fn line(&self) -> String {
        Self::text()
    }

    fn sent(&self) {
        self.sent.fetch_add(1, Ordering::SeqCst);
    }
}

/// `{"continue": true}`, with `system` as its own system message, and `line` beside it.
fn noticed_answer(line: &Arc<Line>, system: Option<&str>) -> AdapterOutcome {
    let mut answer = AdapterOutcome {
        notice: Some(AnswerNotice(line.clone())),
        ..continue_answer()
    };
    if let Some(system) = system {
        answer
            .response
            .insert("systemMessage".into(), Value::from(system));
    }
    answer
}

fn assert_stores_no_line(home: &Home, envelope_id: &str) {
    let marker = std::fs::read_to_string(home.marker_path(envelope_id)).expect("the marker");
    assert!(marker.contains("continue"), "the answer is stored");
    assert!(
        !marker.contains(CODE) && !marker.contains("linking"),
        "the stored envelope holds no line"
    );
}

/// P6 and K1 (FAIL at RED: the door drops the line). The live response carries the line, after a
/// system message the answer already had. The stored envelope and its replay do not, and only the
/// live answer tells the notice that it was sent.
#[tokio::test]
async fn a_notice_reaches_the_live_response_and_never_the_envelope() {
    let cases = [
        (
            "n-1767225600000-fixture-notice-alone",
            None,
            Line::text(),
            json!({"continue": true}),
        ),
        (
            "n-1767225600000-fixture-notice-added",
            Some("A rule spoke first."),
            format!("A rule spoke first.\n{}", Line::text()),
            json!({"continue": true, "systemMessage": "A rule spoke first."}),
        ),
    ];
    for (envelope_id, system, shown, stored) in cases {
        let home = Home::new(Some(HUB_MACHINE_ID));
        let line = Arc::new(Line::default());
        let adapter = ScriptedAdapter::new([Step::Outcome(noticed_answer(&line, system))]);
        let door = scripted_door(
            &home.path,
            Arc::clone(&adapter),
            json!({"hooks.adapter_timeout": 5.0}),
        );
        let peer: SocketAddr = PEER.parse().expect("the peer address");
        let body = envelope(HUB_MACHINE_ID, json!("UserPromptSubmit"));
        let post = || session_post(envelope_id, &body, SESSION_ID);

        let live = observe_with_calls(door.handle(post(), peer, false).await, &adapter).await;
        assert_eq!(
            live,
            json!({
                "status": 200,
                "body": {"continue": true, "systemMessage": shown},
                "adapter_calls": 1,
            }),
            "the live response carries the line"
        );
        assert_eq!(line.sent(), 1, "the live answer was built");
        assert_stores_no_line(&home, envelope_id);

        let replayed = observe_with_calls(door.handle(post(), peer, false).await, &adapter).await;
        assert_eq!(
            replayed,
            json!({"status": 200, "body": stored, "adapter_calls": 1}),
            "a replay answers the stored response"
        );
        assert_eq!(line.sent(), 1, "a replay sends no line");
    }
}

/// Answers with a line once the test opens its gate.
struct LateLine {
    gate: Arc<Gate>,
    line: Arc<Line>,
}

impl AdapterExecution for LateLine {
    fn execute(
        &self,
        _delivery: AdmittedDelivery,
    ) -> BoxFut<'_, Result<AdapterOutcome, AdapterExecutionError>> {
        Box::pin(async {
            self.gate.started.notify_one();
            self.gate.release.notified().await;
            Ok(noticed_answer(&self.line, None))
        })
    }
}

/// K2 (PASS at RED, guard). An answer that comes after its request left is stored for replay
/// without the line, and its notice never hears that it was sent. So no search starts.
#[tokio::test]
async fn a_late_answer_carries_no_notice() {
    const ENVELOPE_ID: &str = "n-1767225600000-fixture-late-notice";
    let home = Home::new(Some(HUB_MACHINE_ID));
    let gate = Gate::new(false);
    let line = Arc::new(Line::default());
    let late = LateLine {
        gate: Arc::clone(&gate),
        line: Arc::clone(&line),
    };
    let door = scripted_door(
        &home.path,
        Arc::new(late),
        json!({"hooks.adapter_timeout": 0.2}),
    );
    let peer: SocketAddr = PEER.parse().expect("the peer address");
    let body = envelope(HUB_MACHINE_ID, json!("UserPromptSubmit"));

    let response = door
        .handle(session_post(ENVELOPE_ID, &body, SESSION_ID), peer, false)
        .await;
    assert_eq!(observe(response).await["status"], 503, "the request left");
    gate.wait_started().await;
    gate.open();
    gate.open();

    // This door has its own adapter, so the scripted one's count is always zero.
    let uncounted = ScriptedAdapter::new([]);
    let replayed = redeliver_until_settled(&door, ENVELOPE_ID, SESSION_ID, &uncounted).await;
    assert_eq!(
        replayed,
        json!({"status": 200, "body": {"continue": true}, "adapter_calls": 0}),
        "the late answer is stored without its line"
    );
    assert_stores_no_line(&home, ENVELOPE_ID);
    assert_eq!(line.sent(), 0);
}

/// K3 (PASS at RED, guard: the notice prints nothing of its own from the start).
#[test]
fn an_outcome_with_a_notice_prints_no_line() {
    let printed = format!("{:?}", noticed_answer(&Arc::new(Line::default()), None));
    assert!(!printed.contains(CODE) && !printed.contains("linking"));
}
