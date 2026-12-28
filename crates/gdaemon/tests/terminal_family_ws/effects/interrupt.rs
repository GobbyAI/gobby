use std::time::Duration;

use gobby_agents::terminal_turn_observer::{ObservedTerminalSession, observer_channel};
use gobby_agents::turn::{
    TurnDisposition, TurnError, TurnEvidence, TurnReducer, TurnSnapshot, TurnTransition, WaitKind,
    WaitResolution,
};
use gobby_terminals::turn_observer::{OperatorWriteOutcome, TerminalTurnObserver};
use gobby_terminals::ws_protocol::TERMINAL_WS_FRAGMENT_MAX_REASSEMBLY_BYTES;

use super::{
    Arc, BoxFut, BoxFuture, ConfigEpoch, ContextHandles, Extensions, FixtureEffects, FrameError,
    FrameStream, HostFrame, Message, OWNER, RelayProbe, ServerMessage, TERMINAL, TerminalFrame,
    TerminalHandle, TerminalLease, Uuid, Value, json, mpsc, terminal_bridge, within,
};

const SESSION: Uuid = Uuid::from_u128(20);
const CONFIRMATION: &str = "Interrupted · What should Antigravity CLI do instead?";

pub(super) struct ScriptedStream {
    output: mpsc::Receiver<Vec<u8>>,
    sequence: u64,
}

impl ScriptedStream {
    pub(super) fn new(output: mpsc::Receiver<Vec<u8>>) -> Self {
        Self {
            output,
            sequence: 0,
        }
    }
}

impl FrameStream for ScriptedStream {
    fn recv(&mut self) -> BoxFuture<'_, Result<HostFrame, FrameError>> {
        Box::pin(async {
            let Some(bytes) = self.output.recv().await else {
                return std::future::pending().await;
            };
            self.sequence += 1;
            Ok(HostFrame {
                message: ServerMessage::Terminal(TerminalFrame {
                    seq: self.sequence,
                    width: 80,
                    height: 24,
                    full: true,
                    bytes,
                }),
                raw: Vec::new(),
            })
        })
    }
}

type Settlement = (Uuid, TurnDisposition, TurnEvidence);

struct Reducer(mpsc::UnboundedSender<Settlement>);

impl TurnReducer for Reducer {
    fn current(&self, session_id: Uuid) -> BoxFut<'_, Result<Option<TurnSnapshot>, TurnError>> {
        assert_eq!(session_id, SESSION);
        Box::pin(async {
            Ok(Some(TurnSnapshot {
                generation: 4,
                provider_turn_key: Some("fixture-turn".into()),
            }))
        })
    }

    fn end_turn(
        &self,
        session_id: Uuid,
        disposition: TurnDisposition,
        evidence: TurnEvidence,
    ) -> BoxFut<'_, Result<TurnTransition, TurnError>> {
        Box::pin(async move {
            let generation = evidence
                .generation
                .expect("settlement has the observed generation");
            self.0.send((session_id, disposition, evidence)).unwrap();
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
        _: Uuid,
        _: WaitKind,
        _: &'a str,
        _: TurnEvidence,
    ) -> BoxFut<'a, Result<TurnTransition, TurnError>> {
        panic!("an interrupt must not enter a wait")
    }

    fn resolve_wait<'a>(
        &'a self,
        _: Uuid,
        _: &'a str,
        _: WaitResolution,
        _: TurnEvidence,
    ) -> BoxFut<'a, Result<TurnTransition, TurnError>> {
        panic!("an interrupt must not resolve a wait")
    }
}

#[tokio::test]
async fn agy_socket_interrupt_settles_once() {
    let settlements = exercise_interrupt(OperatorWriteOutcome::Delivered, false).await;
    assert_eq!(settlements.len(), 1, "{settlements:?}");
    let (session, disposition, evidence) = &settlements[0];
    assert_eq!(*session, SESSION);
    assert_eq!(*disposition, TurnDisposition::UserInterrupted);
    assert_eq!(evidence.generation, Some(4));
    assert_eq!(evidence.provider_turn_key.as_deref(), Some("fixture-turn"));
}

#[tokio::test]
async fn agy_socket_refused_interrupt_does_not_settle() {
    let settlements = exercise_interrupt(
        OperatorWriteOutcome::Refused {
            reason: "fixture_refusal".into(),
        },
        false,
    )
    .await;
    assert!(settlements.is_empty(), "{settlements:?}");
}

#[tokio::test]
async fn agy_socket_output_gap_breaks_split_confirmation() {
    let settlements = exercise_interrupt(OperatorWriteOutcome::Delivered, true).await;
    assert!(settlements.is_empty(), "{settlements:?}");
}

async fn exercise_interrupt(outcome: OperatorWriteOutcome, gap: bool) -> Vec<Settlement> {
    let repeat_confirmation = outcome == OperatorWriteOutcome::Delivered && !gap;
    let expected_outcome = match &outcome {
        OperatorWriteOutcome::Delivered => "delivered",
        OperatorWriteOutcome::Refused { .. } => "refused",
        OperatorWriteOutcome::Indeterminate { .. } => unreachable!(),
    };
    let (output, frames) = mpsc::channel(4);
    let probe = RelayProbe {
        script: std::sync::Mutex::new(Some(frames)),
        ..RelayProbe::default()
    };
    let mut effects = FixtureEffects::new(Ok(Some(OWNER)));
    effects.relay = Some(Arc::new(probe));
    effects.operator_write = Some(outcome);

    let (record, mut settlements) = mpsc::unbounded_channel();
    let (observer, consume) = observer_channel(
        Arc::new(|terminal| {
            Box::pin(async move {
                assert_eq!(terminal, TERMINAL);
                Some(ObservedTerminalSession {
                    session_id: SESSION,
                    source: "agy".into(),
                    active: true,
                })
            })
        }),
        Arc::new(Reducer(record)),
    );
    let consumer = tokio::spawn(consume);
    let handle = TerminalHandle::default();
    handle.bind(TerminalLease::new(Arc::new(effects)));
    let mut extensions = Extensions::new();
    extensions.insert(handle);
    extensions.insert::<Arc<dyn TerminalTurnObserver>>(Arc::new(observer));
    let context = ContextHandles::new(None, ConfigEpoch::unpublished()).context(extensions);
    let (mut bridge, authorization) = terminal_bridge(Arc::new(context)).await;
    let welcome = r#"{"type":"welcome"}"#;
    let (mut client, _worker) = bridge
        .open(&[("authorization", &authorization)], false, Some(welcome))
        .await;
    assert_eq!(client.text("welcome").await, welcome);
    client
        .send(Message::text(
            json!({
                "type": "terminal_attach", "terminal_id": TERMINAL,
                "frame_delivery": "proxy", "encoding": "terminal_ansi",
            })
            .to_string(),
        ))
        .await;
    let attached: Value = serde_json::from_str(&client.text("attachment").await).unwrap();
    assert_eq!(attached["success"], true);
    let attachment = &attached["attachment_id"];
    let history: Value = serde_json::from_str(&client.text("history").await).unwrap();
    assert_eq!(history["type"], "terminal_attach_history");
    client
        .send(Message::text(
            json!({
                "type": "terminal_take_control", "terminal_id": TERMINAL,
                "attachment_id": attachment,
            })
            .to_string(),
        ))
        .await;
    let control: Value = serde_json::from_str(&client.text("control").await).unwrap();
    assert_eq!(control["granted"], true, "{control}");
    client
        .send(Message::text(
            json!({
                "type": "terminal_input", "terminal_id": TERMINAL, "attachment_id": attachment,
                "client_write_seq": 1, "data": "\u{3}",
            })
            .to_string(),
        ))
        .await;
    let write: Value = serde_json::from_str(&client.text("write outcome").await).unwrap();
    assert_eq!(write["type"], "terminal_write_outcome");
    assert_eq!(write["outcome"], expected_outcome, "{write}");

    let (first, last) = CONFIRMATION.split_at("Interrup".len());
    output.send(first.as_bytes().to_vec()).await.unwrap();
    let prefix: Value = serde_json::from_str(&client.text("confirmation prefix").await).unwrap();
    assert_eq!(prefix["data"], first);
    if gap {
        // Inject a relay serialization failure between two representable ANSI frames.
        output
            .send(vec![b'x'; TERMINAL_WS_FRAGMENT_MAX_REASSEMBLY_BYTES])
            .await
            .unwrap();
    }
    output.send(last.as_bytes().to_vec()).await.unwrap();
    let suffix: Value = serde_json::from_str(&client.text("confirmation suffix").await).unwrap();
    assert_eq!(suffix["data"], last);

    let mut observed = Vec::new();
    if repeat_confirmation {
        let settlement = within("settled interrupt", settlements.recv())
            .await
            .unwrap();
        observed.push(settlement);
        output.send(CONFIRMATION.as_bytes().to_vec()).await.unwrap();
        let repeated: Value =
            serde_json::from_str(&client.text("repeated confirmation").await).unwrap();
        assert_eq!(repeated["data"], CONFIRMATION);
    }
    if let Ok(settlement) =
        tokio::time::timeout(Duration::from_millis(200), settlements.recv()).await
    {
        observed.push(settlement.expect("observer must stay alive until shutdown"));
    }
    consumer.abort();
    assert!(consumer.await.unwrap_err().is_cancelled());
    bridge.shutdown(1).await;
    observed
}
