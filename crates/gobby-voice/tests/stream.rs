use gobby_core::family::websocket::{WsConnectionId, WsFrame, WsSendRefused};
use gobby_voice::stream::{
    FrameReceipt, Listener, ListenerOutcome, ListenerStreams, ListenerWire, ReplyListeners,
};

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

const CONNECTION: WsConnectionId = WsConnectionId::new(1);

/// Bind a connection with speech on, as a listener that asked for audio.
fn bind(streams: &mut ListenerStreams, connection: u64, session: &str) -> Listener {
    let connection = WsConnectionId::new(connection);
    streams
        .bind(connection, Some(session))
        .expect("an admitted session can subscribe");
    assert!(streams.set_enabled(connection, true));
    streams.listener(connection).expect("still subscribed")
}

fn begin(streams: &mut ListenerStreams, session: &str, reply: &str) -> ReplyListeners {
    streams.begin_reply(session, "conversation", reply, "spoken text")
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

/// One acknowledged chunk; returns the listeners that received it.
fn chunk(
    streams: &mut ListenerStreams,
    reply: &mut ReplyListeners,
    wire: &mut ScriptedListenerWire,
) -> Vec<Listener> {
    streams.push(reply, 24000, &[0, 1], wire);
    acknowledge_all(streams, wire)
}

#[test]
fn two_listeners_stop_focus_and_reconnect_are_isolated() {
    let mut streams = ListenerStreams::default();
    let first = bind(&mut streams, 1, "session-a");
    let peer = bind(&mut streams, 2, "session-a");
    let other_session = bind(&mut streams, 3, "session-b");
    let mut wire = ScriptedListenerWire::default();
    let mut reply = begin(&mut streams, "session-a", "reply-1");
    let first_writes = chunk(&mut streams, &mut reply, &mut wire);
    assert_eq!(first_writes.len(), 2);
    assert!(first_writes.contains(&first));
    assert!(first_writes.contains(&peer));
    assert!(!first_writes.contains(&other_session));

    streams.retire(first);
    let focused = bind(&mut streams, 1, "session-b");
    streams.retire(focused);
    let reconnected = bind(&mut streams, 4, "session-a");
    assert_eq!(chunk(&mut streams, &mut reply, &mut wire), vec![peer]);
    streams.finish(&mut reply, ListenerOutcome::Finished, &mut wire);
    assert_eq!(wire.terminal.len(), 1);
    assert_eq!(wire.terminal[0].0, peer);

    let mut next = begin(&mut streams, "session-a", "reply-2");
    let next_writes = chunk(&mut streams, &mut next, &mut wire);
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
    let mut reply = begin(&mut streams, "session", "reply");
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

    assert_eq!(chunk(&mut streams, &mut reply, &mut wire), vec![fast]);
    assert_eq!(chunk(&mut streams, &mut reply, &mut wire), vec![fast]);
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
    let mut incremental = begin(&mut streams, "session", "incremental");
    chunk(&mut streams, &mut incremental, &mut wire);
    streams.finish(&mut incremental, ListenerOutcome::Finished, &mut wire);
    streams.finish(&mut incremental, ListenerOutcome::Finished, &mut wire);

    let mut completion = begin(&mut streams, "session", "completion");
    streams.finish(&mut completion, ListenerOutcome::Finished, &mut wire);
    streams.finish(&mut completion, ListenerOutcome::Finished, &mut wire);

    let mut failed = begin(&mut streams, "session", "failed");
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
    let mut old_reply = begin(&mut streams, "session", "old");
    streams.push(&mut old_reply, 24000, &[0, 1], &mut wire);
    let old_receipt = wire
        .audio
        .pop()
        .expect("the old listener received a pair")
        .0;
    streams.retire(old);
    let fresh = bind(&mut streams, 1, "session");
    assert_ne!(old.generation(), fresh.generation());

    let mut fresh_reply = begin(&mut streams, "session", "fresh");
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
    assert!(streams.bind(CONNECTION, None).is_none());
    assert!(streams.bind(CONNECTION, Some(" ")).is_none());
    assert!(!streams.set_enabled(CONNECTION, true));
    assert!(!streams.set_pinned(CONNECTION, true));
    let mut wire = ScriptedListenerWire::default();
    let mut reply = begin(&mut streams, "session", "reply");
    assert!(reply.is_empty());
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
    let mut reply = begin(&mut streams, "session", "reply");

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

#[test]
fn speech_starts_off_for_a_bound_listener() {
    let mut streams = ListenerStreams::default();
    let listener = streams.bind(CONNECTION, Some("session")).unwrap();
    assert!(!streams.is_spoken("session"));
    let mut wire = ScriptedListenerWire::default();
    let mut reply = begin(&mut streams, "session", "reply");
    assert!(
        reply.is_empty(),
        "no synthesis for a listener with speech off"
    );
    streams.push(&mut reply, 24000, &[0, 1], &mut wire);
    assert!(wire.audio.is_empty());

    assert!(streams.set_enabled(CONNECTION, true));
    assert!(streams.is_spoken("session"));
    assert_eq!(
        streams.listener(CONNECTION).unwrap().connection(),
        listener.connection()
    );
    let mut next = begin(&mut streams, "session", "next");
    assert!(!next.is_empty());
    assert_eq!(chunk(&mut streams, &mut next, &mut wire).len(), 1);
}

#[test]
fn focus_during_a_reply_waits_for_its_terminal_outcome() {
    let mut streams = ListenerStreams::default();
    let listener = bind(&mut streams, 1, "session-a");
    let mut wire = ScriptedListenerWire::default();
    let mut reply = begin(&mut streams, "session-a", "reply");
    assert_eq!(chunk(&mut streams, &mut reply, &mut wire), vec![listener]);

    // The move is deferred: the current reply keeps playing to the end.
    assert_eq!(streams.bind(CONNECTION, Some("session-b")), Some(listener));
    assert!(streams.is_spoken("session-a"));
    assert!(streams.is_spoken("session-b"), "a pending move counts");
    assert_eq!(chunk(&mut streams, &mut reply, &mut wire), vec![listener]);
    streams.finish(&mut reply, ListenerOutcome::Finished, &mut wire);
    assert_eq!(
        wire.terminal,
        vec![(listener, "reply".into(), ListenerOutcome::Finished)]
    );

    let moved = streams.listener(CONNECTION).unwrap();
    assert_ne!(moved, listener, "the move takes a new generation");
    assert!(!streams.is_spoken("session-a"));
    assert!(streams.is_spoken("session-b"));
    assert!(streams.take_due().is_empty(), "no reply was held");
    let mut next = begin(&mut streams, "session-b", "next");
    assert_eq!(chunk(&mut streams, &mut next, &mut wire), vec![moved]);
}

#[test]
fn only_the_newest_held_reply_is_spoken_after_the_current_one() {
    let mut streams = ListenerStreams::default();
    let listener = bind(&mut streams, 1, "session-a");
    let mut wire = ScriptedListenerWire::default();
    let mut current = begin(&mut streams, "session-a", "current");
    streams.bind(CONNECTION, Some("session-b"));
    assert!(begin(&mut streams, "session-b", "older").is_empty());
    assert!(
        streams
            .begin_reply("session-b", "conversation-b", "newest", "newest text")
            .is_empty(),
        "a held reply is not synthesized yet"
    );
    assert!(streams.take_due().is_empty(), "nothing is due mid-reply");

    chunk(&mut streams, &mut current, &mut wire);
    streams.finish(&mut current, ListenerOutcome::Finished, &mut wire);
    let mut due = streams.take_due();
    assert_eq!(due.len(), 1, "nothing older is replayed");
    let mut held = due.pop().unwrap();
    assert_eq!(held.text, "newest text");
    assert_eq!(held.listeners.reply_id(), "newest");
    assert_eq!(held.listeners.session_id(), "session-b");
    let moved = streams.listener(CONNECTION).unwrap();
    assert_ne!(moved, listener);
    assert_eq!(held.listeners.listeners(), [moved]);
    assert_eq!(
        chunk(&mut streams, &mut held.listeners, &mut wire),
        vec![moved]
    );
    let WsFrame::Text(metadata) = &wire_frames(&mut streams, &mut held.listeners)[0] else {
        panic!("metadata comes first");
    };
    assert!(metadata.contains("\"conversation_id\":\"conversation-b\""));
    assert!(
        streams.take_due().is_empty(),
        "a due reply is handed out once"
    );
}

/// Push one more chunk and return its frames.
fn wire_frames(streams: &mut ListenerStreams, reply: &mut ReplyListeners) -> [WsFrame; 2] {
    let mut wire = ScriptedListenerWire::default();
    streams.push(reply, 24000, &[9, 9], &mut wire);
    let (receipt, frames) = wire.audio.pop().expect("one pair");
    streams.written(receipt);
    frames
}

/// A listener in a reply on session A with a reply held for session B.
fn holding() -> (ListenerStreams, ReplyListeners, ScriptedListenerWire) {
    let mut streams = ListenerStreams::default();
    bind(&mut streams, 1, "session-a");
    let current = begin(&mut streams, "session-a", "current");
    streams.bind(CONNECTION, Some("session-b"));
    assert!(begin(&mut streams, "session-b", "held").is_empty());
    (streams, current, ScriptedListenerWire::default())
}

#[test]
fn focus_moving_again_drops_the_held_reply() {
    let (mut streams, mut current, mut wire) = holding();
    streams.bind(CONNECTION, Some("session-c"));
    streams.finish(&mut current, ListenerOutcome::Finished, &mut wire);
    assert!(streams.take_due().is_empty());
    assert!(streams.is_spoken("session-c"));
    assert!(!streams.is_spoken("session-b"));
}

#[test]
fn turning_off_drops_the_held_reply_and_stops_audio_at_once() {
    let (mut streams, mut current, mut wire) = holding();
    let listener = streams.listener(CONNECTION).unwrap();
    assert!(streams.set_enabled(CONNECTION, false));
    assert!(chunk(&mut streams, &mut current, &mut wire).is_empty());
    streams.finish(&mut current, ListenerOutcome::Finished, &mut wire);
    assert!(
        wire.terminal.is_empty(),
        "the listener already left the reply"
    );
    assert!(streams.take_due().is_empty());
    assert!(!streams.is_spoken("session-a"));
    assert!(!streams.is_spoken("session-b"));
    let moved = streams.listener(CONNECTION).unwrap();
    assert_ne!(moved, listener);
    assert!(streams.set_enabled(CONNECTION, true));
    assert!(
        streams.is_spoken("session-b"),
        "the move applied when it left"
    );
}

#[test]
fn pinning_drops_a_pending_move_and_ignores_focus() {
    let (mut streams, mut current, mut wire) = holding();
    let listener = streams.listener(CONNECTION).unwrap();
    assert!(streams.set_pinned(CONNECTION, true));
    assert!(!streams.is_spoken("session-b"));
    assert_eq!(streams.bind(CONNECTION, Some("session-c")), Some(listener));
    assert_eq!(chunk(&mut streams, &mut current, &mut wire), vec![listener]);
    streams.finish(&mut current, ListenerOutcome::Finished, &mut wire);
    assert!(streams.take_due().is_empty());
    assert_eq!(streams.listener(CONNECTION), Some(listener));
    assert!(streams.is_spoken("session-a"));
    assert!(!streams.is_spoken("session-c"));

    // Pinned and idle: focus still does not move it. Unpinned, it does.
    assert_eq!(streams.bind(CONNECTION, Some("session-c")), Some(listener));
    assert!(streams.set_pinned(CONNECTION, false));
    let moved = streams.bind(CONNECTION, Some("session-c")).unwrap();
    assert_ne!(moved, listener);
    assert!(streams.is_spoken("session-c"));
}

#[test]
fn failure_during_a_deferred_move_still_speaks_the_held_reply() {
    let (mut streams, mut current, mut wire) = holding();
    let listener = streams.listener(CONNECTION).unwrap();
    streams.finish(&mut current, ListenerOutcome::Failed, &mut wire);
    assert_eq!(
        wire.terminal,
        vec![(listener, "current".into(), ListenerOutcome::Failed)]
    );
    let due = streams.take_due();
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].listeners.reply_id(), "held");
}

#[test]
fn an_abandoned_reply_applies_the_move_without_a_terminal_frame() {
    let (mut streams, mut current, mut wire) = holding();
    streams.abandon(&mut current);
    assert!(wire.terminal.is_empty());
    let due = streams.take_due();
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].listeners.session_id(), "session-b");
    streams.push(&mut current, 24000, &[0, 1], &mut wire);
    assert!(wire.audio.is_empty(), "an abandoned reply sends nothing");
}

#[test]
fn stopping_a_session_drops_replies_held_for_it() {
    let (mut streams, mut current, mut wire) = holding();
    streams.stop_session("session-b");
    streams.finish(&mut current, ListenerOutcome::Finished, &mut wire);
    assert!(streams.take_due().is_empty());
    assert!(streams.is_spoken("session-b"), "the move itself stands");
}

#[test]
fn a_listener_that_fell_behind_keeps_speech_and_pin() {
    let mut streams = ListenerStreams::default();
    let listener = bind(&mut streams, 1, "session-a");
    assert!(streams.set_pinned(CONNECTION, true));
    let mut wire = ScriptedListenerWire::default();
    let mut reply = begin(&mut streams, "session-a", "reply");
    streams.push(&mut reply, 24000, &[0, 1], &mut wire);
    streams.push(&mut reply, 24000, &[2, 3], &mut wire);
    assert_eq!(
        wire.terminal,
        vec![(listener, "reply".into(), ListenerOutcome::FellBehind)]
    );
    let renewed = streams
        .listener(CONNECTION)
        .expect("the listener keeps its subscription");
    assert_ne!(renewed, listener, "late receipts stay rejected");
    assert!(streams.is_spoken("session-a"), "speech stays on");
    assert_eq!(
        streams.bind(CONNECTION, Some("session-b")),
        Some(renewed),
        "the pin stays"
    );
    wire.audio.clear();
    let mut next = begin(&mut streams, "session-a", "next");
    assert_eq!(chunk(&mut streams, &mut next, &mut wire), vec![renewed]);
}

#[test]
fn a_second_reply_waits_for_a_listener_already_speaking() {
    // One reply at a time per listener; the owner serializes a session's replies.
    let mut streams = ListenerStreams::default();
    let listener = bind(&mut streams, 1, "session");
    let mut wire = ScriptedListenerWire::default();
    let mut first = begin(&mut streams, "session", "first");
    assert!(begin(&mut streams, "session", "second").is_empty());
    streams.finish(&mut first, ListenerOutcome::Finished, &mut wire);
    let mut third = begin(&mut streams, "session", "third");
    assert_eq!(third.listeners(), [listener]);
    streams.finish(&mut third, ListenerOutcome::Finished, &mut wire);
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
