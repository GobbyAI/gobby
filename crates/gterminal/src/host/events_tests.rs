use super::*;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

fn activity() -> InputActivity {
    InputActivity {
        effect: InputEffect::Edit,
        terminal_id: "t".into(),
        host_terminal_id: "h".into(),
        attachment_id: "a".into(),
        kind: "input",
        bytes: 1,
        interrupt: None,
        submit: false,
        edits: super::super::edits::summarize(b"x"),
    }
}

#[cfg(all(unix, feature = "vt-engine"))]
mod handover {
    use super::*;
    use crate::host::handover::CarriedEvents;

    async fn capture(events: HostEvents) -> Value {
        tokio::task::spawn_blocking(move || serde_json::to_value(events.carried(2)).unwrap())
            .await
            .unwrap()
    }

    fn restore(value: Value) -> HostEvents {
        let carried: CarriedEvents = serde_json::from_value(value).unwrap();
        HostEvents::restore("e".into(), 1024 * 1024, 2, carried).unwrap()
    }

    #[tokio::test]
    async fn composer_handover_empty_host_requires_its_own_checkpoint() {
        let saved = capture(HostEvents::new("e".into(), 1024)).await;
        let (ack, _) = restore(saved.clone()).subscribe(Some(0)).await;
        assert_eq!(ack["composer_floor"], 0);
        for (epoch, generation) in [("other", 2), ("e", 3)] {
            let carried = serde_json::from_value(saved.clone()).unwrap();
            let events = HostEvents::restore(epoch.into(), 1024, generation, carried).unwrap();
            let (ack, _) = events.subscribe(Some(0)).await;
            assert_eq!(ack["composer_floor"], 1);
        }
    }

    #[tokio::test]
    async fn composer_handover_damaged_history_cannot_hide_an_evicted_write() {
        let events = HostEvents::new("e".into(), 1);
        events
            .emit_input_activity(activity(), || Ok(()))
            .await
            .unwrap();
        let saved = capture(events).await;
        for bad in [json!({}), json!({"t": 2}), json!({"t": -1}), Value::Null] {
            let mut damaged = saved.clone();
            damaged["composer_history"]["changes"]["last"] = bad;
            let (ack, _) = restore(damaged).subscribe(Some(0)).await;
            assert_eq!(ack["composer_floor"], 2);
            assert!(ack.get("composer_gap").is_none());
        }
    }

    #[tokio::test]
    async fn composer_handover_retains_the_saved_cursor_and_replays_new_input() {
        let events = HostEvents::new("e".into(), 1024 * 1024);
        events
            .emit_input_activity(activity(), || Ok(()))
            .await
            .unwrap();
        let saved = events.cursor().await.1;
        let restored = restore(capture(events).await);
        let (ack, _) = restored.subscribe(Some(saved)).await;
        assert_eq!(ack["gap"], false);
        assert_eq!(ack["seq"], saved);
        assert_eq!(ack["composer_floor"], 0);

        restored
            .emit_control_write("e:1:7".into(), "other", "h2", || Ok(()))
            .await
            .unwrap();
        let again = restore(capture(restored).await);
        let (ack, mut replay) = again.subscribe(Some(saved)).await;
        assert_eq!(ack["composer_floor"], 0);
        assert_eq!(ack["gap"], false);
        assert_eq!(replay.recv().await.unwrap()["terminal_id"], "other");
    }

    #[tokio::test]
    async fn composer_handover_preserves_changes_beyond_the_replay_ring() {
        // A one-byte ring evicts even the last event.
        let events = HostEvents::new("e".into(), 1);
        let mut viewer = activity();
        viewer.effect = InputEffect::Control;
        viewer.terminal_id = "idle".into();
        events.emit_input_activity(viewer, || Ok(())).await.unwrap();
        events
            .emit_input_activity(activity(), || Ok(()))
            .await
            .unwrap();
        events
            .emit_control_write("e:0:7".into(), "other", "h2", || Ok(()))
            .await
            .unwrap();
        events
            .emit_terminal_exited("gone".into(), "h3".into(), None)
            .await;
        let restored = restore(capture(events).await);
        let (ack, _) = restored.subscribe(Some(0)).await;
        assert_eq!(ack["gap"], true);
        assert_eq!(
            ack["composer_gap"],
            json!({
                "since": 0, "through": 4, "changed": ["gone", "other", "t"]
            })
        );
        let (later, _) = restored.subscribe(Some(2)).await;
        assert_eq!(later["composer_gap"]["changed"], json!(["gone", "other"]));
    }

    #[tokio::test]
    async fn composer_handover_legacy_needs_a_write_from_the_outgoing_generation() {
        let write = json!({
            "event": "control_write", "terminal_id": "other", "host_terminal_id": "h",
            "epoch": "e", "seq": 5, "connection_id": "e:1:7"
        });
        let exit = json!({
            "event": "terminal_exited", "epoch": "e", "seq": 6, "terminal_id": "gone"
        });
        let mut legacy = json!({"cursor": 6, "ring": [write, exit]});
        let restored = restore(legacy.clone());
        let (ack, _) = restored.subscribe(Some(5)).await;
        assert_eq!(ack["composer_floor"], 5);
        assert_eq!(ack["gap"], false);
        let (old, _) = restored.subscribe(Some(1)).await;
        assert!(old.get("composer_gap").is_none());

        for bad in ["e:0:7", "e:1:wrong", "e:1:+7", "foreign:1:7"] {
            let mut stale = legacy.clone();
            stale["ring"][0]["connection_id"] = json!(bad);
            let (ack, _) = restore(stale).subscribe(Some(6)).await;
            assert_eq!(ack["composer_floor"], 7);
        }
        legacy["ring"][0]["seq"] = json!(4);
        let (hole, _) = restore(legacy).subscribe(Some(6)).await;
        assert_eq!(hole["composer_floor"], 7);
    }

    #[tokio::test]
    async fn composer_handover_keeps_the_history_limit_and_distrusts_legacy_state() {
        let events = HostEvents::new("e".into(), 1);
        for index in 0..=EVENT_QUEUE_ENTRIES {
            events
                .emit_terminal_exited(format!("t-{index}"), "h".into(), None)
                .await;
        }
        let restored = restore(capture(events).await);
        let (ack, _) = restored.subscribe(Some(0)).await;
        assert!(ack.get("composer_gap").is_none());
        assert_eq!(ack["composer_floor"], 1);
        let legacy = restore(json!({"cursor": 1, "ring": []}));
        let (ack, _) = legacy.subscribe(Some(1)).await;
        assert_eq!(ack["composer_floor"], 2);
    }

    #[derive(Clone, Default)]
    struct Logs(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for Logs {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Restores `value` and returns every line the restore logged.
    fn restore_logged(epoch: &str, generation: u64, value: Value) -> Vec<String> {
        let logs = Logs::default();
        let writer = logs.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .with_target(false)
            .without_time()
            .finish();
        let carried: CarriedEvents = serde_json::from_value(value).unwrap();
        tracing::subscriber::with_default(subscriber, || {
            HostEvents::restore(epoch.into(), 1024 * 1024, generation, carried).unwrap()
        });
        let text = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
        text.lines().map(str::to_owned).collect()
    }

    const CANARY: &str = "pane-secret";

    fn secret_input() -> InputActivity {
        InputActivity {
            terminal_id: CANARY.into(),
            host_terminal_id: CANARY.into(),
            ..activity()
        }
    }

    /// Requires exactly `expected` (level, message, every field) and no carried id.
    fn assert_logged(lines: &[String], expected: &[String]) {
        let trimmed: Vec<_> = lines.iter().map(|line| line.trim_start()).collect();
        assert_eq!(trimmed, expected, "{lines:?}");
        assert!(lines.iter().all(|line| !line.contains(CANARY)), "{lines:?}");
    }

    fn restored_line(generation: u64, cursor: u64, floor: u64, checkpoint: &str) -> String {
        format!(
            "INFO event log restored epoch=e generation={generation} cursor={cursor} \
             composer_floor={floor} resume_gap={} checkpoint={checkpoint}",
            floor > cursor
        )
    }

    #[tokio::test]
    async fn composer_restore_logs_its_resume_inputs_once() {
        let events = HostEvents::new("e".into(), 1024 * 1024);
        events
            .emit_input_activity(secret_input(), || Ok(()))
            .await
            .unwrap();
        let lines = restore_logged("e", 2, capture(events).await);
        assert_logged(&lines, &[restored_line(2, 1, 0, "checkpoint")]);

        let write = json!({
            "event": "control_write", "terminal_id": CANARY, "host_terminal_id": CANARY,
            "epoch": "e", "seq": 5, "connection_id": "e:1:7"
        });
        let exit = json!({
            "event": "terminal_exited", "epoch": "e", "seq": 6, "terminal_id": CANARY
        });
        let lines = restore_logged("e", 2, json!({"cursor": 6, "ring": [write, exit]}));
        assert_logged(&lines, &[restored_line(2, 6, 5, "anchor")]);
    }

    #[tokio::test]
    async fn composer_restore_fallback_logs_one_fixed_reason() {
        let events = HostEvents::new("e".into(), 1024 * 1024);
        events
            .emit_input_activity(secret_input(), || Ok(()))
            .await
            .unwrap();
        let saved = capture(events).await;
        let damaged = |field: &str, value: Value| {
            let mut damaged = saved.clone();
            damaged["composer_history"]["changes"][field] = value;
            damaged
        };
        let mut foreign = saved.clone();
        foreign["ring"][0]["epoch"] = json!("other");
        let cases = [
            ("ring_invalid", 2, foreign),
            (
                "checkpoint_unreadable",
                2,
                damaged("last", json!({CANARY: -1})),
            ),
            (
                "checkpoint_out_of_bounds",
                2,
                damaged("last", json!({CANARY: 2})),
            ),
            ("checksum_miss", 3, saved.clone()),
            ("anchor_miss", 2, json!({"cursor": 1, "ring": []})),
        ];
        for (reason, generation, value) in cases {
            let lines = restore_logged("e", generation, value);
            assert_logged(
                &lines,
                &[
                    format!("WARN composer history fallback reason={reason}"),
                    restored_line(generation, 1, 2, "fallback"),
                ],
            );
        }
    }
}

#[tokio::test]
async fn composer_restart_gap_accounts_for_evicted_input_and_retained_exits() {
    let events = HostEvents::new("e".into(), 1024 * 1024);
    let mut earlier = activity();
    earlier.terminal_id = "before".into();
    events
        .emit_input_activity(earlier, || Ok(()))
        .await
        .unwrap();
    events
        .emit_input_activity(activity(), || Ok(()))
        .await
        .unwrap();
    for _ in 0..EVENT_QUEUE_ENTRIES {
        let mut report = activity();
        report.terminal_id = "viewer".into();
        report.effect = InputEffect::Control;
        events.emit_input_activity(report, || Ok(())).await.unwrap();
    }
    let mut cursor = activity();
    cursor.terminal_id = "cursor".into();
    cursor.effect = InputEffect::Cursor;
    events.emit_input_activity(cursor, || Ok(())).await.unwrap();
    events
        .emit_terminal_exited("gone".into(), "h2".into(), None)
        .await;
    let (ack, _) = events.subscribe(Some(1)).await;
    assert_eq!(ack["gap"], true);
    assert_eq!(
        ack["composer_gap"],
        json!({"since": 1, "through": EVENT_QUEUE_ENTRIES + 4, "changed": ["cursor", "gone", "t"]})
    );
}

#[tokio::test]
async fn composer_restart_gap_does_not_certify_lost_history() {
    let events = HostEvents::new("e".into(), 1024 * 1024);
    for idx in 0..=EVENT_QUEUE_ENTRIES {
        events
            .emit_terminal_exited(format!("t-{idx}"), "h".into(), None)
            .await;
    }
    let (old, _) = events.subscribe(Some(0)).await;
    assert_eq!(old["gap"], true);
    assert!(old.get("composer_gap").is_none());
    let (future, _) = events.subscribe(Some(10000)).await;
    assert_eq!(future["gap"], true);
    assert!(future.get("composer_gap").is_none());
}

#[tokio::test]
async fn cancelled_input_never_enqueues_without_an_event_slot() {
    let events = Arc::new(HostEvents::new("e".into(), 64 * 1024));
    let enqueued = Arc::new(AtomicBool::new(false));
    let held = events.state.lock().await;
    let (started, ready) = tokio::sync::oneshot::channel();
    let task = {
        let events = events.clone();
        let enqueued = enqueued.clone();
        tokio::spawn(async move {
            started.send(()).unwrap();
            events
                .emit_input_activity(activity(), || {
                    enqueued.store(true, Ordering::SeqCst);
                    Ok(())
                })
                .await
        })
    };
    ready.await.unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    drop(held);
    assert!(!enqueued.load(Ordering::SeqCst));
    assert_eq!(events.cursor().await, ("e".into(), 0));
}

#[tokio::test]
async fn rejected_input_publishes_no_activity() {
    let events = HostEvents::new("e".into(), 64 * 1024);
    let result = events
        .emit_input_activity(activity(), || Err("pty_busy"))
        .await;
    assert_eq!(result, Err("pty_busy"));
    assert_eq!(events.cursor().await, ("e".into(), 0));
    events
        .emit_input_activity(activity(), || Ok(()))
        .await
        .unwrap();
    assert_eq!(events.cursor().await, ("e".into(), 1));
}
