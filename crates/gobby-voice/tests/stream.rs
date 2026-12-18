use gobby_core::family::websocket::{WsConnectionId, WsFrame, WsSendRefused};
use gobby_voice::stream::{FrameReceipt, Listener, ListenerOutcome, ListenerStreams, ListenerWire};

#[derive(Default)]
struct ScriptedListenerWire {
    audio: Vec<(FrameReceipt, [WsFrame; 2])>,
    terminal: Vec<(Listener, String, ListenerOutcome)>,
}

impl ListenerWire for ScriptedListenerWire {
    fn send_audio(
        &mut self,
        receipt: FrameReceipt,
        frames: [WsFrame; 2],
    ) -> Result<(), WsSendRefused> {
        self.audio.push((receipt, frames));
        Ok(())
    }

    fn finish(&mut self, listener: Listener, reply_id: &str, outcome: ListenerOutcome) {
        self.terminal.push((listener, reply_id.into(), outcome));
    }
}

fn bind(streams: &mut ListenerStreams, connection: u64, session: &str) -> Listener {
    streams
        .bind(WsConnectionId::new(connection), Some(session))
        .expect("an admitted session can subscribe")
}

fn acknowledge_all(
    streams: &mut ListenerStreams,
    wire: &mut ScriptedListenerWire,
) -> Vec<Listener> {
    wire.audio
        .drain(..)
        .map(|(receipt, _)| {
            streams.written(receipt);
            receipt.listener()
        })
        .collect()
}

#[test]
fn two_listeners_stop_focus_and_reconnect_are_isolated() {
    let mut streams = ListenerStreams::default();
    let first = bind(&mut streams, 1, "session-a");
    let peer = bind(&mut streams, 2, "session-a");
    let other_session = bind(&mut streams, 3, "session-b");
    let mut wire = ScriptedListenerWire::default();
    let mut reply = streams.begin_reply("session-a", "conversation-a", "reply-1");
    streams.push(&mut reply, 24000, &[0, 1], &mut wire);
    let first_writes = acknowledge_all(&mut streams, &mut wire);
    assert_eq!(first_writes.len(), 2);
    assert!(first_writes.contains(&first));
    assert!(first_writes.contains(&peer));
    assert!(!first_writes.contains(&other_session));

    streams.retire(first);
    let focused = bind(&mut streams, 1, "session-b");
    streams.retire(focused);
    let reconnected = bind(&mut streams, 4, "session-a");
    streams.push(&mut reply, 24000, &[2, 3], &mut wire);
    assert_eq!(acknowledge_all(&mut streams, &mut wire), vec![peer]);
    streams.finish(&mut reply, ListenerOutcome::Finished, &mut wire);
    assert_eq!(wire.terminal.len(), 1);
    assert_eq!(wire.terminal[0].0, peer);

    let mut next = streams.begin_reply("session-a", "conversation-a", "reply-2");
    streams.push(&mut next, 24000, &[4, 5], &mut wire);
    let next_writes = acknowledge_all(&mut streams, &mut wire);
    assert_eq!(next_writes.len(), 2);
    assert!(next_writes.contains(&peer));
    assert!(next_writes.contains(&reconnected));
}

#[test]
fn bounded_driver_keeps_other_listeners_live() {
    let mut streams = ListenerStreams::default();
    let slow = bind(&mut streams, 1, "session");
    let fast = bind(&mut streams, 2, "session");
    let mut wire = ScriptedListenerWire::default();
    let mut reply = streams.begin_reply("session", "conversation", "reply");
    streams.push(&mut reply, 24000, &[0, 1], &mut wire);
    assert_eq!(wire.audio.len(), 2);
    let fast_receipt = wire
        .audio
        .iter()
        .find(|(receipt, _)| receipt.listener() == fast)
        .expect("the fast listener received a pair")
        .0;
    streams.written(fast_receipt);
    wire.audio.clear();

    streams.push(&mut reply, 24000, &[2, 3], &mut wire);
    assert_eq!(acknowledge_all(&mut streams, &mut wire), vec![fast]);
    streams.push(&mut reply, 24000, &[4, 5], &mut wire);
    assert_eq!(acknowledge_all(&mut streams, &mut wire), vec![fast]);
    streams.finish(&mut reply, ListenerOutcome::Finished, &mut wire);
    assert_eq!(
        wire.terminal,
        vec![
            (slow, "reply".into(), ListenerOutcome::FellBehind),
            (fast, "reply".into(), ListenerOutcome::Finished),
        ]
    );
}

#[test]
fn completion_and_failure_finish_once() {
    let mut streams = ListenerStreams::default();
    let listener = bind(&mut streams, 1, "session");
    let mut wire = ScriptedListenerWire::default();
    let mut incremental = streams.begin_reply("session", "conversation", "incremental");
    streams.push(&mut incremental, 24000, &[0, 1], &mut wire);
    acknowledge_all(&mut streams, &mut wire);
    streams.finish(&mut incremental, ListenerOutcome::Finished, &mut wire);
    streams.finish(&mut incremental, ListenerOutcome::Finished, &mut wire);

    let mut completion = streams.begin_reply("session", "conversation", "completion");
    streams.finish(&mut completion, ListenerOutcome::Finished, &mut wire);
    streams.finish(&mut completion, ListenerOutcome::Finished, &mut wire);

    let mut failed = streams.begin_reply("session", "conversation", "failed");
    streams.finish(&mut failed, ListenerOutcome::Failed, &mut wire);
    streams.finish(&mut failed, ListenerOutcome::Finished, &mut wire);
    streams.push(&mut failed, 24000, &[2, 3], &mut wire);
    assert!(wire.audio.is_empty());
    assert_eq!(
        wire.terminal,
        vec![
            (listener, "incremental".into(), ListenerOutcome::Finished),
            (listener, "completion".into(), ListenerOutcome::Finished),
            (listener, "failed".into(), ListenerOutcome::Failed),
        ]
    );
}

#[test]
fn rejects_late_frame_from_old_subscription_generation() {
    let mut streams = ListenerStreams::default();
    let old = bind(&mut streams, 1, "session");
    let mut wire = ScriptedListenerWire::default();
    let mut old_reply = streams.begin_reply("session", "conversation", "old");
    streams.push(&mut old_reply, 24000, &[0, 1], &mut wire);
    let old_receipt = wire
        .audio
        .pop()
        .expect("the old listener received a pair")
        .0;
    streams.retire(old);
    let fresh = bind(&mut streams, 1, "session");
    assert_ne!(old.generation(), fresh.generation());

    let mut fresh_reply = streams.begin_reply("session", "conversation", "fresh");
    streams.push(&mut fresh_reply, 24000, &[2, 3], &mut wire);
    let fresh_receipt = wire
        .audio
        .pop()
        .expect("the new listener received a pair")
        .0;
    assert_eq!(fresh_receipt.listener(), fresh);
    streams.written(old_receipt);
    streams.retire(old);
    streams.push(&mut old_reply, 24000, &[4, 5], &mut wire);
    assert!(wire.audio.is_empty());
    streams.push(&mut fresh_reply, 24000, &[6, 7], &mut wire);
    assert!(
        wire.audio.is_empty(),
        "a stale receipt cannot clear a fresh write"
    );
    assert_eq!(
        wire.terminal,
        vec![(fresh, "fresh".into(), ListenerOutcome::FellBehind)]
    );
}

#[test]
fn unadmitted_terminal_bind_refuses() {
    let mut streams = ListenerStreams::default();
    let connection = WsConnectionId::new(1);
    assert!(streams.bind(connection, None).is_none());
    assert!(streams.bind(connection, Some(" ")).is_none());
    let mut wire = ScriptedListenerWire::default();
    let mut reply = streams.begin_reply("session", "conversation", "reply");
    streams.push(&mut reply, 24000, &[0, 1], &mut wire);
    streams.finish(&mut reply, ListenerOutcome::Finished, &mut wire);
    assert!(wire.audio.is_empty());
    assert!(wire.terminal.is_empty());
}

#[test]
fn duplicate_receipt_cannot_clear_next_pair() {
    let mut streams = ListenerStreams::default();
    let listener = bind(&mut streams, 1, "session");
    let mut wire = ScriptedListenerWire::default();
    let mut reply = streams.begin_reply("session", "conversation", "reply");

    streams.push(&mut reply, 24000, &[0, 1], &mut wire);
    let first = wire.audio.pop().unwrap().0;
    assert!(streams.is_pending(first));
    streams.written(first);
    assert!(!streams.is_pending(first));

    streams.push(&mut reply, 24000, &[2, 3], &mut wire);
    let second = wire.audio.pop().unwrap().0;
    assert_ne!(first, second);
    streams.written(first);
    assert!(streams.is_pending(second));

    streams.retire(listener);
    assert!(!streams.is_pending(second));
}

#[cfg(feature = "local-tts")]
mod local_tts {
    use std::env;
    use std::path::{Path, PathBuf};
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    use gobby_voice_wire::{
        Command, Event, FailureClass, PROTOCOL_VERSION, read_event, write_command,
    };
    use serde_json::{Value, json};
    use tokio::process::{Child, ChildStdin, ChildStdout, Command as Process};
    use tokio::time::{sleep, timeout};

    const PROOF_LIMIT: Duration = Duration::from_secs(180);
    const LONG_SPEECH: &str = "the buses cross the valley while people walk beside the river and listen to the sound of water flowing under the old stone bridge on a bright morning";
    const REPLACEMENT: &str = "Red balloons drift over the river.";

    struct Engine {
        child: Child,
        input: ChildStdin,
        output: ChildStdout,
    }

    impl Engine {
        fn spawn(events: &Path, ack: Option<&Path>) -> Self {
            let mut process = Process::new(env!("CARGO_BIN_EXE_gvoice"));
            process
                .kill_on_drop(true)
                .args(["tts", "--wire", "--events"])
                .arg(events);
            process
                .arg("--model-dir")
                .arg(env::var_os("GVOICE_PROOF_MODEL_DIR").unwrap_or_default());
            if let Some(ack) = ack {
                process.arg("--proof-ack").arg(ack);
            }
            let mut child = process
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let input = child.stdin.take().unwrap();
            let output = child.stdout.take().unwrap();
            Self {
                child,
                input,
                output,
            }
        }

        async fn ready(&mut self) {
            assert_eq!(
                self.recv().await,
                Some(Event::Ready {
                    protocol: PROTOCOL_VERSION,
                    sample_rate: 24_000
                })
            );
        }

        async fn send(&mut self, command: Command) {
            timeout(PROOF_LIMIT, write_command(&mut self.input, &command))
                .await
                .unwrap()
                .unwrap();
        }

        async fn recv(&mut self) -> Option<Event> {
            timeout(PROOF_LIMIT, read_event(&mut self.output))
                .await
                .unwrap()
                .unwrap()
        }

        async fn shutdown(mut self) {
            self.send(Command::Shutdown).await;
            drop(self.input);
            assert!(
                timeout(PROOF_LIMIT, self.child.wait())
                    .await
                    .unwrap()
                    .unwrap()
                    .success()
            );
        }
    }

    fn request(id: u64, text: &str) -> Command {
        let path = env::var("GVOICE_PROOF_REFERENCE_WAV").unwrap_or_default();
        let transcript = env::var_os("GVOICE_PROOF_REFERENCE_TEXT")
            .and_then(|path| std::fs::read_to_string(path).ok())
            .unwrap_or_default();
        Command::Speak {
            id,
            text: text.into(),
            reference_wav: path,
            reference_text: transcript,
        }
    }

    async fn first_pcm(engine: &mut Engine, id: u64) -> usize {
        loop {
            match engine.recv().await {
                Some(Event::Pcm {
                    id: received,
                    samples,
                }) if received == id => {
                    if samples.iter().any(|byte| *byte != 0) {
                        return samples.len() / 2;
                    }
                }
                other => panic!("expected live PCM for request {id}, got {other:?}"),
            }
        }
    }

    async fn wait_for_kind(path: &Path, id: u64, kind: &str) -> Value {
        timeout(PROOF_LIMIT, async {
            loop {
                if let Ok(trace) = tokio::fs::read_to_string(path).await {
                    for line in trace
                        .lines()
                        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                    {
                        if line["id"].as_u64() == Some(id) && line["kind"].as_str() == Some(kind) {
                            return line;
                        }
                    }
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("engine trace event arrived")
    }

    async fn drain_done(engine: &mut Engine, id: u64) {
        loop {
            match engine.recv().await {
                Some(Event::Pcm { id: received, .. }) if received == id => {}
                Some(Event::Done { id: received }) if received == id => return,
                other => panic!("expected request {id} to finish without stale audio: {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn streams_before_eof_and_cancels_under_backpressure() {
        let dir = match env::var_os("GVOICE_PROOF_ARTIFACT_DIR") {
            Some(path) => tempfile::tempdir_in(path).unwrap(),
            None => tempfile::tempdir().unwrap(),
        };
        let events = dir.path().join("events.jsonl");
        let ack = dir.path().join("reader.ack");
        let cold = Instant::now();
        let mut engine = Engine::spawn(&events, Some(&ack));
        engine.ready().await;
        let startup = cold.elapsed();
        let start = Instant::now();
        engine.send(request(1, LONG_SPEECH)).await;
        let chunk = first_pcm(&mut engine, 1).await;
        let first = start.elapsed();
        // The producer stops after first PCM until the reader acknowledges it.
        let barrier = wait_for_kind(&events, 1, "await_reader").await;
        let trace = tokio::fs::read_to_string(&events).await.unwrap();
        for row in trace
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        {
            if row["id"] == 1 && row["kind"] == "frame" {
                assert!(row["step"].as_u64().unwrap() <= barrier["step"].as_u64().unwrap());
            }
            assert!(row["id"] != 1 || row["kind"] != "done");
        }
        tokio::fs::write(&ack, b"1\n").await.unwrap();
        // Leave stdout unread until bounded delivery reports backpressure, then
        // send cancellation and the next request through the independent input.
        wait_for_kind(&events, 1, "backpressure").await;
        let first_pcm_step = barrier["step"].as_u64().unwrap();
        let trace = tokio::fs::read_to_string(&events).await.unwrap();
        assert!(
            trace
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .any(|row| row["id"] == 1
                    && row["kind"] == "frame"
                    && row["step"].as_u64().unwrap() > first_pcm_step),
            "generation must advance after the reader receives first PCM"
        );
        let cancel = Instant::now();
        engine.send(Command::Cancel { id: 1 }).await;
        engine.send(request(2, REPLACEMENT)).await;
        // Observe the worker interrupting its send while stdout is still unread.
        wait_for_kind(&events, 1, "cancelled_during_backpressure").await;
        loop {
            match engine.recv().await {
                Some(Event::Pcm { id: 1, .. }) => {}
                Some(Event::Failed {
                    id: 1,
                    class: FailureClass::Cancelled,
                }) => break,
                other => panic!("request 1 did not acknowledge cancellation: {other:?}"),
            }
        }
        let cancelled = cancel.elapsed();
        first_pcm(&mut engine, 2).await;
        let replacement = cancel.elapsed();
        tokio::fs::write(&ack, b"2\n").await.unwrap();
        drain_done(&mut engine, 2).await;
        engine.shutdown().await;

        let unpaced = dir.path().join("unpaced-events.jsonl");
        let mut engine = Engine::spawn(&unpaced, None);
        engine.ready().await;
        let start = Instant::now();
        engine.send(request(3, LONG_SPEECH)).await;
        first_pcm(&mut engine, 3).await;
        let unpaced_first = start.elapsed();
        drain_done(&mut engine, 3).await;
        let unpaced_done = start.elapsed();
        engine.shutdown().await;
        write_metrics(
            dir.path().join("metrics.json"),
            json!({
                "startup_ms": startup.as_millis(),
                "first_pcm_ms": first.as_millis(),
                "first_chunk_samples": chunk,
                "cancel_ack_ms": cancelled.as_millis(),
                "replacement_first_pcm_ms": replacement.as_millis(),
                "unpaced_first_pcm_ms": unpaced_first.as_millis(),
                "unpaced_done_ms": unpaced_done.as_millis(),
            }),
        )
        .await;
        if env::var_os("GVOICE_PROOF_ARTIFACT_DIR").is_some() {
            eprintln!("streaming proof artifacts: {}", dir.keep().display());
        }
    }

    async fn write_metrics(path: PathBuf, metrics: Value) {
        tokio::fs::write(path, metrics.to_string()).await.unwrap();
    }
}
