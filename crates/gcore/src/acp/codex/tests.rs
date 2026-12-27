use super::*;

#[cfg(unix)]
#[tokio::test]
async fn exact_notification_observer_marks_before_the_next_server_request() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let client = fake(
        r#"IFS= read -r frame
echo '{"method":"fixture/block-delivery","params":{}}'
echo '{"method":"thread/settings/updatedOther","params":{"threadId":"thread-a"}}'
echo '{"id":6,"method":"fixture/approval","params":{}}'
IFS= read -r unrelated
case "$unrelated" in
  *'"allowed":true'*) ;;
  *) echo '{"id":2,"error":{"code":-32603,"message":"observer ran for another method"}}'; exit 1 ;;
esac
echo '{"method":"thread/settings/updated","params":{"threadId":"thread-a"}}'
echo '{"id":7,"method":"fixture/approval","params":{}}'
IFS= read -r reply
case "$reply" in
  *'"allowed":false'*) echo '{"id":2,"result":{"denied":true}}' ;;
  *) echo '{"id":2,"result":{"denied":false}}' ;;
esac"#,
        &[("TRAP", "exit 0")],
    )
    .await;
    let revoked = Arc::new(AtomicBool::new(false));
    let delivery_blocked = Arc::new(tokio::sync::Notify::new());
    client.add_notification_handler("fixture/block-delivery", {
        let blocked = delivery_blocked.clone();
        Arc::new(move |_| {
            let blocked = blocked.clone();
            Box::pin(async move {
                blocked.notified().await;
                Ok(())
            })
        })
    });
    client.register_notification_observer("thread/settings/updated", {
        let revoked = revoked.clone();
        Arc::new(move |params| {
            if params["threadId"] == "thread-a" {
                revoked.store(true, Ordering::Release);
            }
        })
    });
    client.register_request_handler("fixture/approval", {
        let revoked = revoked.clone();
        Arc::new(move |_| {
            let allowed = !revoked.load(Ordering::Acquire);
            Box::pin(async move { Ok(json!({"allowed": allowed})) })
        })
    });
    let response = client
        .shared
        .request("fixture/run", json!({}))
        .await
        .unwrap();
    delivery_blocked.notify_one();
    client.stop().await.unwrap();
    assert_eq!(response["denied"], true);
}

#[test]
fn turn_effort_comes_from_the_option_then_the_legacy_override() {
    let effort = |effort: Option<&str>, overrides: Value| {
        let options = CodexTurnOptions {
            effort: effort.map(str::to_owned),
            config_overrides: overrides.as_object().unwrap().clone(),
            ..CodexTurnOptions::default()
        };
        let params = turn_params(&SessionId("thread-1".into()), options);
        (params["effort"].clone(), params["reasoningEffort"].clone())
    };
    let legacy = json!({"reasoningEffort": "low"});
    assert_eq!(effort(None, legacy.clone()), (json!("low"), Value::Null));
    assert_eq!(effort(Some("high"), legacy), (json!("high"), json!("low")));
    let both = json!({"reasoningEffort": "low", "effort": "medium"});
    assert_eq!(effort(None, both), (json!("medium"), json!("low")));
}

#[test]
fn start_failure_redacts_before_cutting_the_stderr_tail() {
    let secret = "synthetic-secret-value".to_owned();
    let filler = "x".repeat(STDERR_TAIL - 5);
    let stderr = format!("{secret}{filler}\n");
    let error = start_failure(&secret, stderr.as_bytes(), std::slice::from_ref(&secret));
    assert_eq!(
        error.to_string(),
        format!(
            "provider launch failed: Failed to start Codex app-server: [REDACTED]; stderr: ...CTED]{filler}"
        )
    );
}

/// A client of a shell script that answers `initialize`, runs `body`, then reads on.
/// Each `read` in `body` takes one client frame; request ids start at 2.
#[cfg(unix)]
pub(super) async fn fake(body: &str, env: &[(&str, &str)]) -> CodexClient {
    let script = format!(
        "{body_prefix}\n{body}\nwhile read -r frame; do :; done",
        body_prefix =
            r#"trap "$TRAP" TERM; read -r frame; echo '{"id":1,"result":{}}'; read -r frame"#,
    );
    let options = CodexLaunchOptions {
        command: "/bin/sh".into(),
        global_args: vec!["-c".into(), script.into()],
        parent_env: env
            .iter()
            .map(|(key, value)| (key.into(), value.into()))
            .collect(),
        ..CodexLaunchOptions::default()
    };
    CodexClient::connect(options, CodexCallbacks::default())
        .await
        .unwrap()
}

/// Answers request 2 with the fake's pid.
#[cfg(unix)]
const PID: &str = r#"read -r frame; echo "{\"id\":2,\"result\":$$}""#;

/// Whether the child is gone. A zombie still counts as present.
#[cfg(unix)]
pub(super) fn reaped(pid: &Value) -> bool {
    let pid = libc::pid_t::try_from(pid.as_i64().unwrap()).unwrap();
    // SAFETY: signal 0 only checks that the process exists.
    let found = unsafe { libc::kill(pid, 0) } == 0;
    !found && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

#[cfg(unix)]
#[tokio::test]
async fn stop_kills_and_reaps_a_child_that_ignores_sigterm() {
    // The empty trap ignores SIGTERM, so only SIGKILL can end the child.
    let client = fake(PID, &[("TRAP", "")]).await;
    let pid = client.account_status().await.unwrap();
    assert!(!reaped(&pid));
    tokio::time::pause();
    let started = tokio::time::Instant::now();
    client.stop().await.unwrap();
    assert_eq!(started.elapsed().as_secs(), 5);
    assert!(reaped(&pid));
}

#[cfg(unix)]
#[tokio::test]
async fn stop_called_by_a_request_handler_still_reaps_the_child() {
    let body = format!(r#"{PID}; echo '{{"id":9,"method":"please/stop","params":{{}}}}'"#);
    let client = Arc::new(fake(&body, &[("TRAP", "-")]).await);
    let inner = Arc::downgrade(&client);
    let handler: CodexRequestCallback = Arc::new(move |_| {
        let client = inner.upgrade().unwrap();
        Box::pin(async move {
            client.stop().await.unwrap();
            Ok(Value::Null)
        })
    });
    client.register_request_handler("please/stop", handler);
    let pid = client.account_status().await.unwrap();
    // No second `stop` helps, and the client outlives the wait.
    let mut stopped = client.stopped.clone();
    let ended = wait_for(CodexClock::ForcedClose, async {
        while stopped.changed().await.is_ok() {}
    });
    assert!(ended.await.is_ok(), "the teardown did not finish");
    assert!(reaped(&pid));
    assert_eq!(client.state(), CodexConnectionState::Disconnected);
}

#[cfg(unix)]
#[tokio::test]
async fn notification_callback_can_await_a_request_on_its_client() {
    // Neither request is answered until the callback's own request arrives.
    let body = r#"read -r frame; echo '{"method":"note","params":{}}'; read -r frame
            echo '{"id":3,"result":{"from":"callback"}}'; echo '{"id":2,"result":{"from":"caller"}}'"#;
    let client = Arc::new(fake(body, &[("TRAP", "-")]).await);
    let (sender, mut replies) = tokio::sync::mpsc::unbounded_channel();
    let inner = Arc::downgrade(&client);
    let handler: CodexNotificationCallback = Arc::new(move |_| {
        let (client, sender) = (inner.upgrade().unwrap(), sender.clone());
        Box::pin(async move {
            let _ = sender.send(client.account_status().await);
            Ok(())
        })
    });
    client.add_notification_handler("note", handler);
    let reply = client.account_status().await.unwrap();
    assert_eq!(reply, json!({"from": "caller"}));
    let reply = replies.recv().await.unwrap().unwrap();
    assert_eq!(reply, json!({"from": "callback"}));
    client.stop().await.unwrap();
}

/// Two notifications, then the reply that shows both were read.
#[cfg(unix)]
pub(super) const TWO_NOTES: &str = r#"read -r frame; echo '{"method":"note","params":{"n":1}}'
        echo '{"method":"note","params":{"n":2}}'; echo '{"id":2,"result":{}}'"#;

#[cfg(unix)]
#[tokio::test]
async fn removed_callback_skips_a_notification_that_was_already_read() {
    let client = fake(TWO_NOTES, &[("TRAP", "-")]).await;
    let (sender, mut calls) = tokio::sync::mpsc::unbounded_channel();
    let release = Arc::new(tokio::sync::Notify::new());
    let (held, started) = (release.clone(), sender.clone());
    let first: CodexNotificationCallback = Arc::new(move |note| {
        let (held, started) = (held.clone(), started.clone());
        Box::pin(async move {
            let _ = started.send(("first started", note.params["n"].as_i64()));
            held.notified().await;
            let _ = started.send(("first finished", note.params["n"].as_i64()));
            Ok(())
        })
    });
    let second: CodexNotificationCallback = Arc::new(move |note| {
        let _ = sender.send(("second", note.params["n"].as_i64()));
        Box::pin(async { Ok(()) })
    });
    let first = client.add_notification_handler("note", first);
    client.add_notification_handler("note", second);
    // The reply follows both notifications, so both were read.
    client.account_status().await.unwrap();
    assert_eq!(calls.recv().await, Some(("first started", Some(1))));
    client.remove_notification_handler(first);
    release.notify_one();
    // The call that had started finishes; notification 2 skips the callback.
    for expected in [("first finished", 1), ("second", 1), ("second", 2)] {
        let (name, n) = expected;
        assert_eq!(calls.recv().await, Some((name, Some(n))));
    }
    client.stop().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn stop_cancels_and_joins_callbacks_within_the_child_wait() {
    // The child takes the whole 5 s; the callback never finishes.
    let client = fake(TWO_NOTES, &[("TRAP", "")]).await;
    let calls = Arc::new(Mutex::new(Vec::new()));
    let running = Arc::new(());
    let (seen, token) = (calls.clone(), running.clone());
    let handler: CodexNotificationCallback = Arc::new(move |note| {
        lock(&seen).push(note.params["n"].as_i64());
        let token = token.clone();
        Box::pin(async move {
            std::future::pending::<()>().await;
            drop(token);
            Ok(())
        })
    });
    client.add_notification_handler("note", handler);
    client.account_status().await.unwrap();
    while lock(&calls).is_empty() {
        tokio::task::yield_now().await;
    }
    assert_eq!(Arc::strong_count(&running), 3);
    tokio::time::pause();
    let started = tokio::time::Instant::now();
    client.stop().await.unwrap();
    assert_eq!(started.elapsed().as_secs(), 5);
    // The running call was dropped and notification 2 never delivered.
    assert_eq!(Arc::strong_count(&running), 2);
    assert_eq!(*lock(&calls), [Some(1)]);
}

#[cfg(unix)]
#[tokio::test]
async fn stop_called_by_a_notification_callback_still_reaps_the_child() {
    use tokio::io::AsyncWriteExt;

    let body = format!(r#"{PID}; echo '{{"method":"note","params":{{}}}}'"#);
    let mut client = fake(&body, &[("TRAP", "-")]).await;
    let (mut stderr_writer, stderr_reader) = tokio::io::duplex(32);
    let running = client.running.get_mut().unwrap().as_mut().unwrap();
    let process = running.process.as_mut().unwrap();
    process.stderr.stop();
    process.stderr = StderrDrain::from_reader(stderr_reader);
    let client = Arc::new(client);
    let inner = Arc::downgrade(&client);
    let handler: CodexNotificationCallback = Arc::new(move |_| {
        let client = inner.upgrade().unwrap();
        Box::pin(async move {
            client.stop().await.unwrap();
            Ok(())
        })
    });
    client.add_notification_handler("note", handler);
    let pid = client.account_status().await.unwrap();
    let mut stopped = client.stopped.clone();
    let ended = wait_for(CodexClock::ForcedClose, async {
        while stopped.changed().await.is_ok() {}
    });
    assert!(ended.await.is_ok(), "the teardown did not finish");
    assert!(reaped(&pid));
    assert_eq!(client.state(), CodexConnectionState::Disconnected);
    // A descendant could still hold the write end open after the provider exits.
    let write = stderr_writer.write_all(b"late stderr").await;
    assert_eq!(write.unwrap_err().kind(), std::io::ErrorKind::BrokenPipe);
}

#[cfg(unix)]
#[tokio::test]
async fn diagnostics_mask_the_method_and_a_login_key_containing_a_credential() {
    // The client's answer to the server request comes back as the reply to id 2.
    let body = r#"read -r frame; echo '{"id":9,"method":"x/synthetic-secret","params":{}}'
            read -r answer; echo "{\"id\":2,\"result\":$answer}"; read -r frame
            echo '{"id":3,"error":{"code":-32000,"message":"bad key synthetic-secret-extended"}}'"#;
    let env = [("TRAP", "-"), ("OPENAI_API_KEY", "synthetic-secret")];
    let client = fake(body, &env).await;
    let answer = client.account_status().await.unwrap();
    assert_eq!(
        answer["error"],
        json!({"code": -32601, "message": "No handler registered for x/[REDACTED]"})
    );
    assert_eq!(
        client
            .shared
            .callback_failure("x/synthetic-secret", "bad synthetic-secret"),
        "Codex notification handler failed for x/[REDACTED]: bad [REDACTED]"
    );
    let refusal = client.login_with_api_key("synthetic-secret-extended").await;
    assert!(
        matches!(
            &refusal,
            Err(ClientError::Protocol { code: -32000, message }) if message == "bad key [REDACTED]"
        ),
        "{refusal:?}"
    );
    client.stop().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn context_of_a_thread_or_turn_that_ended_before_its_reply_stays_retired() {
    let body = r#"read -r frame
            echo '{"method":"thread/closed","params":{"threadId":"thread-1"}}'
            echo '{"id":2,"result":{"thread":{"id":"thread-1","cwd":"/work"}}}'
            read -r frame
            echo '{"method":"turn/completed","params":{"threadId":"thread-1","turn":{"id":"turn-1"}}}'
            echo '{"id":3,"result":{"turn":{"id":"turn-1"}}}'"#;
    let client = fake(body, &[("TRAP", "-")]).await;
    let options = CodexThreadOptions {
        terminal_context: Some(json!({"pane": 1})),
        ..CodexThreadOptions::default()
    };
    let thread = client.start_thread(options).await.unwrap();
    {
        let context = lock(&client.shared.context);
        assert!(context.cwds.is_empty());
        assert!(context.terminal_contexts.is_empty());
    }
    let options = || CodexTurnOptions {
        prompt: "hello".into(),
        ..CodexTurnOptions::default()
    };
    let turn = client.start_turn(&thread.id, options()).await.unwrap();
    assert_eq!(turn.id, "turn-1");
    assert!(lock(&client.shared.context).prompts.is_empty());

    // Cancelled while waiting for a reply that never comes.
    let mut cancelled = Box::pin(client.start_turn(&thread.id, options()));
    std::future::poll_fn(|cx| {
        assert!(cancelled.as_mut().poll(cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    assert!(lock(&client.shared.context).starting());
    drop(cancelled);
    assert!(!lock(&client.shared.context).starting());
    client.stop().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn run_turn_returns_the_created_turn_before_its_first_event() {
    // The first event waits for another request, sent after `turn()` is read.
    let body = r#"read -r frame
            echo '{"id":2,"result":{"turn":{"id":"turn-1","status":"queued","items":[{"n":1}]}}}'
            read -r frame
            echo '{"method":"turn/started","params":{"threadId":"thread-1","turn":{"id":"turn-1"}}}'
            echo '{"id":3,"result":{}}'"#;
    let client = fake(body, &[("TRAP", "-")]).await;
    let thread = SessionId("thread-1".into());
    let mut run = client
        .run_turn(&thread, CodexTurnOptions::default())
        .await
        .unwrap();
    let created = CodexTurn {
        id: "turn-1".into(),
        thread_id: thread,
        status: "queued".into(),
        items: vec![json!({"n": 1})],
        error: None,
    };
    assert_eq!(run.turn(), &created);
    client.account_status().await.unwrap();
    let first = run.next().await.unwrap().unwrap();
    assert_eq!(first.method, "turn/started");
    client.stop().await.unwrap();
}
