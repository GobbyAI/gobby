use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

use gobby_agents::terminal_turn_observer::{
    MediatedInterruptObserver, ObservedTerminalSession, TerminalSessionLookup, observer_channel,
};
use gobby_agents::turn::{
    TurnDisposition, TurnError, TurnEvidence, TurnReducer, TurnSnapshot, TurnTransition, WaitKind,
    WaitResolution,
};
use gobby_core::family::websocket::WsFrame;
use gobby_core::route_family::BoxFut;
use gobby_terminals::turn_observer::{OperatorWriteOutcome, TerminalTurnObserver};
use serde_json::{Value, json};
use tokio::sync::Notify;
use uuid::Uuid;

const CONFIRMATION: &str = "⎿  Interrupted · What should Antigravity CLI do instead?";

#[derive(Default)]
struct Reducer {
    snapshot: Mutex<Option<TurnSnapshot>>,
    ended: Mutex<Vec<(Uuid, TurnDisposition, TurnEvidence)>>,
}

impl TurnReducer for Reducer {
    fn current(&self, _session_id: Uuid) -> BoxFut<'_, Result<Option<TurnSnapshot>, TurnError>> {
        Box::pin(async { Ok(self.snapshot.lock().unwrap().clone()) })
    }

    fn end_turn(
        &self,
        session_id: Uuid,
        disposition: TurnDisposition,
        evidence: TurnEvidence,
    ) -> BoxFut<'_, Result<TurnTransition, TurnError>> {
        Box::pin(async move {
            let generation = evidence.generation.unwrap_or_default();
            self.ended
                .lock()
                .unwrap()
                .push((session_id, disposition, evidence));
            Ok(TurnTransition {
                applied: true,
                session_id,
                generation,
                status: Some("interrupted".into()),
                reason: None,
                queued_prompt_adopted: false,
            })
        })
    }

    fn enter_wait<'a>(
        &'a self,
        _session_id: Uuid,
        _kind: WaitKind,
        _token: &'a str,
        _evidence: TurnEvidence,
    ) -> BoxFut<'a, Result<TurnTransition, TurnError>> {
        Box::pin(async { Err(TurnError::SeamUnavailable) })
    }

    fn resolve_wait<'a>(
        &'a self,
        _session_id: Uuid,
        _token: &'a str,
        _resolution: WaitResolution,
        _evidence: TurnEvidence,
    ) -> BoxFut<'a, Result<TurnTransition, TurnError>> {
        Box::pin(async { Err(TurnError::SeamUnavailable) })
    }
}

type SessionSource = Option<(&'static str, bool)>;

struct Fixture {
    terminal: Uuid,
    attachment: Uuid,
    session: Uuid,
    source: Arc<Mutex<SessionSource>>,
    gate: Arc<Mutex<Option<Arc<Notify>>>>,
    reducer: Arc<Reducer>,
    observer: MediatedInterruptObserver,
    worker: Pin<Box<dyn Future<Output = ()> + Send>>,
}

impl Fixture {
    fn new() -> Self {
        let terminal = Uuid::new_v4();
        let attachment = Uuid::new_v4();
        let session = Uuid::new_v4();
        let source = Arc::new(Mutex::new(Some(("agy", true))));
        let gate: Arc<Mutex<Option<Arc<Notify>>>> = Arc::new(Mutex::new(None));
        let reducer = Arc::new(Reducer::default());
        *reducer.snapshot.lock().unwrap() = Some(TurnSnapshot {
            generation: 3,
            provider_turn_key: Some("turn-a".into()),
        });
        let lookup_source = Arc::clone(&source);
        let lookup_gate = Arc::clone(&gate);
        let lookup: TerminalSessionLookup = Arc::new(move |target| {
            let resolved = *lookup_source.lock().unwrap();
            let gate = lookup_gate.lock().unwrap().take();
            Box::pin(async move {
                if let Some(gate) = gate {
                    gate.notified().await;
                }
                let (source, active) = resolved.filter(|_| target == terminal)?;
                Some(ObservedTerminalSession {
                    session_id: session,
                    source: source.into(),
                    active,
                })
            })
        });
        let (observer, worker) = observer_channel(lookup, reducer.clone());
        Self {
            terminal,
            attachment,
            session,
            source,
            gate,
            reducer,
            observer,
            worker: Box::pin(worker),
        }
    }

    fn write(&self, seq: u64, payload: &str, outcome: OperatorWriteOutcome) {
        self.observer
            .admitted_write(self.terminal, self.attachment, seq, payload, &outcome);
    }

    fn interrupt(&self, seq: u64) {
        self.write(seq, "\u{3}", OperatorWriteOutcome::Delivered);
    }

    fn output(&self, text: &str) {
        self.frame(
            self.attachment,
            json!({"type": "terminal_output", "data": text}),
        );
    }

    fn frame(&self, attachment: Uuid, value: Value) {
        self.observer
            .output_frame(self.terminal, attachment, &WsFrame::Text(value.to_string()));
    }

    async fn poll_worker(&mut self) {
        poll_fn(|cx| {
            assert!(matches!(self.worker.as_mut().poll(cx), Poll::Pending));
            Poll::Ready(())
        })
        .await;
    }

    async fn assert_ended(self, generation: i64, provider_key: &str) {
        let Self {
            observer,
            worker,
            reducer,
            session,
            ..
        } = self;
        drop(observer);
        worker.await;
        let ended = reducer.ended.lock().unwrap();
        assert_eq!(
            ended.len(),
            1,
            "the observer should submit one end observation"
        );
        let (actual_session, disposition, evidence) = &ended[0];
        assert_eq!(*actual_session, session);
        assert_eq!(*disposition, TurnDisposition::UserInterrupted);
        assert_eq!(evidence.generation, Some(generation));
        assert_eq!(evidence.provider_turn_key.as_deref(), Some(provider_key));
    }

    fn assert_open(&self) {
        assert!(self.reducer.ended.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn delivered_interrupt_consumes_confirmation_once() {
    let fixture = Fixture::new();
    fixture.interrupt(1);
    fixture.output(&format!("earlier row\n   {CONFIRMATION}\nlater row"));
    fixture.output(CONFIRMATION);
    fixture.assert_ended(3, "turn-a").await;
}

#[tokio::test]
async fn indeterminate_escape_accepts_split_ansi_confirmation_only() {
    let mut fixture = Fixture::new();
    fixture.write(
        1,
        "\u{1b}",
        OperatorWriteOutcome::Indeterminate {
            reason: "uncertain".into(),
        },
    );
    fixture.output("Interrupted · Review the artifact?\n");
    fixture.poll_worker().await;
    fixture.assert_open();
    let other_attachment = Uuid::new_v4();
    fixture.output("Interrupted · ");
    fixture.frame(
        other_attachment,
        json!({
            "type": "terminal_output", "data": "What should Antigravity CLI do instead?"
        }),
    );
    fixture.poll_worker().await;
    fixture.assert_open();
    fixture.frame(
        fixture.attachment,
        json!({
            "type": "terminal_ws_fragment", "event": "terminal_output", "message_seq": 6,
            "fragment_index": 0, "more": true, "encoding": "utf8-b64", "payload": "eA=="
        }),
    );
    fixture.output("What should Antigravity CLI do instead?\n");
    fixture.poll_worker().await;
    fixture.assert_open();
    fixture.output("\u{1b}[32m⎿  Interrup");
    fixture.frame(
        other_attachment,
        json!({"type": "terminal_output", "data": "unrelated copy"}),
    );
    fixture.output("ted\u{1b}[0m : What should Antigravity CLI do instead?");
    fixture.assert_ended(3, "turn-a").await;
}

#[tokio::test]
async fn refused_and_intervening_input_cannot_confirm_an_interrupt() {
    let mut fixture = Fixture::new();
    fixture.write(
        1,
        "\u{3}",
        OperatorWriteOutcome::Refused {
            reason: "refused".into(),
        },
    );
    fixture.output(CONFIRMATION);
    fixture.interrupt(2);
    fixture.observer.admitted_write(
        fixture.terminal,
        Uuid::new_v4(),
        3,
        "new input",
        &OperatorWriteOutcome::Delivered,
    );
    fixture.output(CONFIRMATION);
    fixture.poll_worker().await;
    fixture.assert_open();
    fixture.interrupt(4);
    fixture.output(CONFIRMATION);
    fixture.assert_ended(3, "turn-a").await;
}

#[tokio::test]
async fn missing_sessions_and_other_providers_cannot_arm_a_candidate() {
    let mut fixture = Fixture::new();
    for source in [None, Some(("other", true))] {
        *fixture.source.lock().unwrap() = source;
        fixture.interrupt(1);
        fixture.output(CONFIRMATION);
        fixture.poll_worker().await;
        fixture.assert_open();
    }
    *fixture.source.lock().unwrap() = Some(("AGY", true));
    fixture.interrupt(2);
    fixture.output(CONFIRMATION);
    fixture.assert_ended(3, "turn-a").await;
}

#[tokio::test]
async fn stale_generation_changed_provider_key_and_inactive_session_are_refused() {
    let mut fixture = Fixture::new();
    fixture.interrupt(1);
    fixture.poll_worker().await;
    *fixture.reducer.snapshot.lock().unwrap() = Some(TurnSnapshot {
        generation: 4,
        provider_turn_key: Some("turn-b".into()),
    });
    fixture.output(CONFIRMATION);
    fixture.interrupt(2);
    fixture.poll_worker().await;
    *fixture.reducer.snapshot.lock().unwrap() = Some(TurnSnapshot {
        generation: 4,
        provider_turn_key: Some("turn-c".into()),
    });
    fixture.output(CONFIRMATION);
    fixture.interrupt(3);
    fixture.poll_worker().await;
    *fixture.source.lock().unwrap() = Some(("agy", false));
    fixture.output(CONFIRMATION);
    fixture.poll_worker().await;
    fixture.assert_open();
    *fixture.source.lock().unwrap() = Some(("agy", true));
    fixture.interrupt(4);
    fixture.output(CONFIRMATION);
    fixture.assert_ended(4, "turn-c").await;
}

#[tokio::test(start_paused = true)]
async fn expired_confirmation_does_not_end_a_turn() {
    let mut fixture = Fixture::new();
    fixture.interrupt(1);
    fixture.poll_worker().await;
    tokio::time::advance(Duration::from_secs(6)).await;
    fixture.output(CONFIRMATION);
    fixture.poll_worker().await;
    fixture.assert_open();
    fixture.interrupt(2);
    fixture.output(CONFIRMATION);
    fixture.assert_ended(3, "turn-a").await;
}

#[tokio::test]
async fn output_queued_during_lookup_is_processed_after_the_admitted_write() {
    let mut fixture = Fixture::new();
    let gate = Arc::new(Notify::new());
    *fixture.gate.lock().unwrap() = Some(Arc::clone(&gate));
    fixture.interrupt(1);
    fixture.poll_worker().await;
    fixture.output(CONFIRMATION);
    fixture.poll_worker().await;
    fixture.assert_open();
    gate.notify_one();
    fixture.assert_ended(3, "turn-a").await;
}

#[tokio::test]
async fn overflow_invalidates_an_unconfirmed_candidate_and_ingress_recovers() {
    let mut fixture = Fixture::new();
    fixture.interrupt(1);
    fixture.poll_worker().await;
    fixture.output(CONFIRMATION);
    for _ in 0..256 {
        fixture.output("an unrelated frame\n");
    }
    fixture.poll_worker().await;
    fixture.assert_open();
    fixture.interrupt(2);
    fixture.output(CONFIRMATION);
    fixture.assert_ended(3, "turn-a").await;
}
