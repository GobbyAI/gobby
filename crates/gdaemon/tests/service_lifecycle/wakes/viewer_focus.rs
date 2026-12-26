use futures_util::SinkExt;
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

use super::{
    CONTENT, Case, PANE_SESSION, PANES, SEND_MESSAGE, TERMINAL_WAKES, WAIT, WAKES, envelope_id,
    home_of, json_lines, now_ms, post, post_hook, pre_tool_use, provider_session_id, records_for,
    seed_command, start, test_hub, wait_open, wait_until,
};
use crate::service_lifecycle::native_ws::{Socket, connect_once_bound, frame};

async fn send(socket: &mut Socket, value: Value) {
    socket
        .send(Message::text(value.to_string()))
        .await
        .expect("send the viewer message");
}

async fn focus(socket: &mut Socket, terminal: &str, attachment: &str, focused: bool) {
    send(
        socket,
        json!({
            "type": "terminal_focus",
            "terminal_id": terminal,
            "attachment_id": attachment,
            "focused": focused,
        }),
    )
    .await;
    // The terminal id schedules the list behind focus on the same socket chain.
    let request_id = uuid::Uuid::new_v4().to_string();
    send(
        socket,
        json!({
            "type": "terminal_list", "terminal_id": terminal, "request_id": request_id,
        }),
    )
    .await;
    frame(socket, "terminal_list", |reply| {
        reply["request_id"] == request_id
    })
    .await
    .expect("the viewer's focus report was processed");
}

#[test]
fn native_viewer_focus_holds_a_python_wake_until_blur() {
    let Some(_url) = test_hub() else { return };
    let daemon = start(Case {
        seed_commands: vec![vec!["pane-session", PANE_SESSION]],
        ..Case::default()
    });
    let home = home_of(&daemon);
    assert!(wait_open(&daemon), "the generation opened");
    assert!(
        wait_until(WAIT, || json_lines(&home, PANES)
            .iter()
            .any(|pane| { pane["opened"] == true && pane["state"] == "live" })),
        "the fixture has a live managed pane"
    );
    let panes = json_lines(&home, PANES);
    let session = panes
        .iter()
        .find(|pane| pane["opened"] == true && pane["state"] == "live")
        .and_then(|pane| pane["session_id"].as_str())
        .expect("the pane's session");
    let wakes = || records_for(&home, WAKES, session);
    let effects = || records_for(&home, TERMINAL_WAKES, session);
    let send_calls = || {
        effects()
            .iter()
            .map(|row| row["send_calls"].as_u64().expect("the sender call count"))
            .sum::<u64>()
    };
    let live_wake = || seed_command(&daemon, &["live-wake", session])["live_wake_sent_at"].clone();
    let operator = seed_command(&daemon, &["session", &provider_session_id()]);
    let send_wake = || {
        post(
            &daemon,
            SEND_MESSAGE,
            &json!({
                "target": "session", "target_id": session, "from_session": operator["session_id"],
                "content": CONTENT, "wake": true,
            }),
        )
    };
    // BACK can already have typed the wake this generation. Otherwise request the control wake.
    let control = if wakes().iter().any(|wake| wake["delivered"] == true) {
        None
    } else {
        Some(send_wake())
    };
    assert!(
        wait_until(WAIT, || wakes()
            .iter()
            .any(|wake| wake["delivered"] == true)),
        "the unfocused pane accepts the Python wake: {control:?}; wakes: {:?}",
        wakes()
    );
    let initial_effects = effects().len();
    assert_eq!(
        initial_effects, 1,
        "the control made one terminal wake dispatch"
    );
    assert_eq!(
        effects()[0]["delivered"],
        true,
        "the control typed into the pane"
    );
    assert_eq!(
        send_calls(),
        1,
        "the control called the terminal sender once"
    );
    assert!(
        !live_wake().is_null(),
        "the control recorded a delivery stamp"
    );

    // The fixture process keeps the PTY alive. Send the normal provider hooks for consuming
    // the wake prompt and ending its turn so the next wake can use a confirmed composer.
    let mut submitted = pre_tool_use(&daemon, PANE_SESSION);
    submitted["hook_type"] = json!("UserPromptSubmit");
    submitted["input_data"]["hook_event_name"] = json!("UserPromptSubmit");
    submitted["input_data"]["prompt"] = json!("[Gobby] Check messages");
    let (status, body) = post_hook(&daemon, &envelope_id(now_ms()), &submitted)
        .expect("the provider submit hook answered");
    assert_eq!(status, 200, "provider submit: {body}");

    let mut stopped = pre_tool_use(&daemon, PANE_SESSION);
    stopped["hook_type"] = json!("Stop");
    stopped["input_data"]["hook_event_name"] = json!("Stop");
    let (status, body) = post_hook(&daemon, &envelope_id(now_ms()), &stopped)
        .expect("the provider stop hook answered");
    assert_eq!(status, 200, "provider stop: {body}");
    assert!(seed_command(&daemon, &["clear-live-wake", session])["live_wake_sent_at"].is_null());

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a client runtime");
    let (mut socket, terminal, attachment) = runtime.block_on(async {
        let mut socket = connect_once_bound(&daemon)
            .await
            .expect("open the public WebSocket");
        send(
            &mut socket,
            json!({"type": "terminal_list", "request_id": "list"}),
        )
        .await;
        let listed = frame(&mut socket, "terminal_list", |reply| {
            reply["request_id"] == "list"
        })
        .await
        .expect("read the native inventory");
        assert!(
            listed["snapshot"]["daemon_epoch"].is_string(),
            "native inventory carries its lease epoch"
        );
        let terminal = listed["items"]
            .as_array()
            .expect("an inventory page")
            .iter()
            .find(|item| item["session_id"] == session)
            .and_then(|item| item["terminal_id"].as_str())
            .expect("the fixture pane is listed")
            .to_owned();
        send(
            &mut socket,
            json!({
                "type": "terminal_attach", "terminal_id": terminal,
                "frame_delivery": "direct", "request_id": "attach",
            }),
        )
        .await;
        let attached = frame(&mut socket, "terminal_attach_result", |reply| {
            reply["request_id"] == "attach"
        })
        .await
        .expect("read the attachment result");
        assert_eq!(
            attached["success"], true,
            "the native viewer attaches: {attached}"
        );
        let attachment = attached["attachment_id"]
            .as_str()
            .expect("an attachment id")
            .to_owned();
        focus(&mut socket, &terminal, &attachment, true).await;
        (socket, terminal, attachment)
    });
    let initial_wakes = wakes().len();
    let sent = send_wake();
    assert!(
        wait_until(WAIT, || wakes().len() > initial_wakes),
        "the Python dispatcher decided the wake: {sent:?}"
    );
    let stamp = live_wake();
    assert_eq!(
        wakes()[initial_wakes]["skipped"],
        "pane_focused",
        "the Python wake must hold before typing: {:?}; new terminal effects: {:?}; live wake stamp: {stamp}",
        &wakes()[initial_wakes..],
        &effects()[initial_effects..]
    );
    assert_eq!(
        send_calls(),
        1,
        "no terminal write was attempted while focused"
    );
    assert!(stamp.is_null(), "a held wake has no delivery stamp");

    runtime.block_on(focus(&mut socket, &terminal, &attachment, false));
    assert!(
        wait_until(WAIT, || !live_wake().is_null()),
        "blur released the queued wake"
    );
    runtime.block_on(focus(&mut socket, &terminal, &attachment, false));
    assert_eq!(
        send_calls(),
        2,
        "the focus hold was released once: {:?}",
        &effects()[initial_effects..]
    );
    assert_eq!(effects().last().expect("the blur wake")["delivered"], true);

    drop(socket);
    let report = daemon.teardown().expect("teardown");
    assert!(!report.processes_alive_at_drop);
}
