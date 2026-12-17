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
