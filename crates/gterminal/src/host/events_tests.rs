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
