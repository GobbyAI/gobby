use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::{Message, protocol::frame::coding::CloseCode};

use super::{
    CONTENT, Case, DROP_LISTENER, PANE_SESSION, PANES, SEND_MESSAGE, TERMINAL_WAKES, WAIT, WAKES,
    envelope_id, home_of, json_lines, now_ms, op_records, post, post_hook, pre_tool_use,
    provider_session_id, records_for, seed_command, start, test_hub, wait_open, wait_until,
};
use crate::service_lifecycle::native_ws::{Socket, connect_once_bound, frame};

const FOCUS_OP: &str = "terminal_focus_changed";
const REFUSE_REFILL: &str = "service-refuse-focus-refill";
const HOLD_REFILL: &str = "service-hold-focus-refill";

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

async fn attach(socket: &mut Socket, terminal: &str) -> String {
    let request_id = uuid::Uuid::new_v4().to_string();
    send(
        socket,
        json!({
            "type": "terminal_attach", "terminal_id": terminal,
            "frame_delivery": "direct", "request_id": request_id,
        }),
    )
    .await;
    let reply = frame(socket, "terminal_attach_result", |reply| {
        reply["request_id"] == request_id
    })
    .await
    .expect("read the attachment result");
    assert_eq!(reply["success"], true, "the viewer attaches: {reply}");
    reply["attachment_id"]
        .as_str()
        .expect("an attachment id")
        .to_owned()
}

async fn detach(socket: &mut Socket, terminal: &str, attachment: &str) {
    send(
        socket,
        json!({
            "type": "terminal_detach", "terminal_id": terminal,
            "attachment_id": attachment, "request_id": "detach",
        }),
    )
    .await;
    let reply = frame(socket, "terminal_detach_result", |reply| {
        reply["request_id"] == "detach"
    })
    .await
    .expect("read the detach result");
    assert_eq!(
        reply["success"], true,
        "the focused viewer detaches: {reply}"
    );
}

#[derive(Clone, Copy)]
enum FocusLoss {
    Blur,
    Detach,
    Socket,
    LastViewer,
    Refill,
    WorkerRestart,
    PythonViewer,
}

#[test]
fn native_viewer_focus_holds_a_python_wake_until_blur() {
    native_viewer_wake(FocusLoss::Blur);
}

#[test]
fn detaching_the_focused_native_viewer_releases_the_python_wake() {
    native_viewer_wake(FocusLoss::Detach);
}

#[test]
fn dropping_the_focused_native_viewer_releases_the_python_wake() {
    native_viewer_wake(FocusLoss::Socket);
}

#[test]
fn the_python_wake_waits_for_the_last_focused_native_viewer() {
    native_viewer_wake(FocusLoss::LastViewer);
}

#[test]
fn a_refused_focus_refill_keeps_the_python_wake_queued_until_a_complete_refill() {
    native_viewer_wake(FocusLoss::Refill);
}

#[test]
fn the_worker_refills_native_focus_before_opening_wake_recovery() {
    native_viewer_wake(FocusLoss::WorkerRestart);
}

#[test]
fn a_python_viewer_keeps_its_existing_focus_hold_and_release() {
    native_viewer_wake(FocusLoss::PythonViewer);
}

fn native_viewer_wake(loss: FocusLoss) {
    let Some(_url) = test_hub() else { return };
    let proxy = matches!(loss, FocusLoss::PythonViewer);
    let daemon = start(Case {
        directives: json!({
            "drop_listener": matches!(loss, FocusLoss::WorkerRestart),
            "terminal_ws_proxy": proxy,
        }),
        seed_commands: vec![vec!["pane-session", PANE_SESSION]],
        ..Case::default()
    });
    let home = home_of(&daemon);
    let reports = || op_records(&home, FOCUS_OP);
    assert!(wait_open(&daemon), "the generation opened");
    if proxy {
        assert!(
            reports().is_empty(),
            "a Python viewer needs no Rust focus reports"
        );
    } else {
        assert!(
            reports().iter().any(|report| {
                report["kind"] == "snapshot"
                    && report["result"] == true
                    && report["terminal_count"] == 0
            }),
            "an empty focus set was acknowledged at startup"
        );
    }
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
    let mut initial_effects = effects().len();
    let mut initial_sends = 1;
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
    let consume_wake = || {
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
        assert!(
            seed_command(&daemon, &["clear-live-wake", session])["live_wake_sent_at"].is_null()
        );
    };
    consume_wake();

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a client runtime");
    let (mut socket, terminal, mut attachment) = runtime.block_on(async {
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
        if !proxy {
            assert!(
                listed["snapshot"]["daemon_epoch"].is_string(),
                "native inventory carries its lease epoch"
            );
        }
        let terminal = listed["items"]
            .as_array()
            .expect("an inventory page")
            .iter()
            .find(|item| item["session_id"] == session)
            .and_then(|item| item["terminal_id"].as_str())
            .expect("the fixture pane is listed")
            .to_owned();
        let attachment = attach(&mut socket, &terminal).await;
        focus(&mut socket, &terminal, &attachment, true).await;
        (socket, terminal, attachment)
    });
    if !proxy {
        assert!(
            wait_until(WAIT, || reports().iter().any(|report| {
                report["kind"] == "change" && report["focused"] == true && report["result"] == true
            })),
            "the worker acknowledged the native focus report"
        );
    }
    let second = match loss {
        FocusLoss::LastViewer => Some(runtime.block_on(async {
            let second = attach(&mut socket, &terminal).await;
            focus(&mut socket, &terminal, &second, true).await;
            second
        })),
        _ => None,
    };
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

    if second.is_some() {
        runtime.block_on(focus(&mut socket, &terminal, &attachment, false));
        let before = wakes().len();
        let sent = send_wake();
        assert!(
            wait_until(WAIT, || wakes().len() > before),
            "second wake: {sent:?}"
        );
        assert_eq!(wakes()[before]["skipped"], "pane_focused");
        assert_eq!(
            send_calls(),
            1,
            "the other focused viewer kept the wake queued"
        );
        assert!(live_wake().is_null());
    }

    if matches!(loss, FocusLoss::WorkerRestart) {
        let first = reports()[0]["generation"].clone();
        std::fs::write(home.join(HOLD_REFILL), b"").expect("park the replacement's refill");
        std::fs::write(home.join(DROP_LISTENER), b"").expect("drop only the fixture worker");
        let parked = || {
            reports().into_iter().find(|report| {
                report["generation"] != first && report["kind"] == "snapshot_waiting"
            })
        };
        assert!(
            wait_until(WAIT, || parked().is_some()),
            "the replacement reached focus refill"
        );
        let replacement = parked().expect("the waiting replacement");
        let pid = &replacement["pid"];
        let generation = &replacement["generation"];
        let close = runtime.block_on(async {
            tokio::time::timeout(WAIT, async {
                while let Some(message) = socket.next().await {
                    if let Message::Close(frame) = message.expect("read the original viewer socket")
                    {
                        return frame.expect("the backend supplied a close code").code;
                    }
                }
                panic!("the viewer socket ended without a close code");
            })
            .await
            .expect("the old viewer closed before refill acknowledgement")
        });
        assert_eq!(close, CloseCode::Restart);
        assert_eq!(
            replacement["terminal_count"], 0,
            "the retired connection no longer has a live focus lease"
        );
        let replay = || {
            op_records(&home, "wake_replay_open")
                .into_iter()
                .find(|record| &record["pid"] == pid)
        };
        assert!(replay().is_none(), "wake replay must wait for refill");
        assert!(wakes().iter().all(|record| &record["pid"] != pid));
        assert_eq!(send_calls(), 1);
        std::fs::remove_file(home.join(HOLD_REFILL)).expect("release the replacement's refill");
        assert!(
            wait_until(WAIT, || replay().is_some()),
            "the replacement opened wake replay"
        );
        let refill = reports()
            .into_iter()
            .find(|report| {
                &report["generation"] == generation
                    && report["kind"] == "snapshot"
                    && report["result"] == true
            })
            .expect("the replacement acknowledged its full set");
        assert!(
            refill["ms"].as_u64().unwrap() <= replay().unwrap()["started_ms"].as_u64().unwrap()
        );
        assert!(wait_open(&daemon), "the replacement generation opened");
        if !live_wake().is_null() {
            consume_wake();
        }
        let earlier_reports = reports().len();
        (socket, attachment) = runtime.block_on(async {
            let mut socket = connect_once_bound(&daemon)
                .await
                .expect("connect a viewer to the replacement generation");
            let attachment = attach(&mut socket, &terminal).await;
            focus(&mut socket, &terminal, &attachment, true).await;
            (socket, attachment)
        });
        assert!(wait_until(WAIT, || reports()
            .iter()
            .skip(earlier_reports)
            .any(|report| {
                &report["generation"] == generation
                    && report["kind"] == "change"
                    && report["focused"] == true
                    && report["result"] == true
            })));
        initial_effects = effects().len();
        initial_sends = send_calls();
        let before = wakes().len();
        let sent = send_wake();
        assert!(
            wait_until(WAIT, || wakes().len() > before),
            "replacement wake: {sent:?}"
        );
        assert_eq!(wakes()[before]["skipped"], "pane_focused");
        assert_eq!(send_calls(), initial_sends);
        assert!(live_wake().is_null());
    }

    let mut socket = Some(socket);
    match loss {
        FocusLoss::Socket => drop(socket.take()),
        FocusLoss::Detach => {
            runtime.block_on(detach(socket.as_mut().unwrap(), &terminal, &attachment))
        }
        FocusLoss::Blur
        | FocusLoss::LastViewer
        | FocusLoss::Refill
        | FocusLoss::WorkerRestart
        | FocusLoss::PythonViewer => {
            if matches!(loss, FocusLoss::Refill) {
                std::fs::write(home.join(REFUSE_REFILL), b"").expect("refuse the next refill");
            }
            runtime.block_on(focus(
                socket.as_mut().unwrap(),
                &terminal,
                second.as_deref().unwrap_or(&attachment),
                false,
            ));
        }
    }
    if matches!(loss, FocusLoss::Refill) {
        assert!(
            wait_until(WAIT, || reports().iter().any(|report| {
                report["kind"] == "snapshot" && report["result"] == false
            })),
            "the worker refused a complete refill"
        );
        assert_eq!(
            send_calls(),
            1,
            "the queued wake waited through a failed refill"
        );
        assert!(live_wake().is_null());
        std::fs::remove_file(home.join(REFUSE_REFILL)).expect("allow the refill retry");
    }
    assert!(
        wait_until(WAIT, || send_calls() > initial_sends
            && !live_wake().is_null()),
        "losing focus released the queued wake"
    );
    // Wait for a later pair of real worker reports, rather than sampling before forwarding
    // finishes. The second release must find the original hold already consumed.
    let earlier_reports = reports().len();
    runtime.block_on(async {
        let mut observer = connect_once_bound(&daemon)
            .await
            .expect("connect a later viewer");
        let later = attach(&mut observer, &terminal).await;
        focus(&mut observer, &terminal, &later, true).await;
        focus(&mut observer, &terminal, &later, false).await;
    });
    if proxy {
        assert!(reports().is_empty());
    } else {
        assert!(
            wait_until(WAIT, || reports()
                .iter()
                .skip(earlier_reports)
                .filter(|report| report["kind"] == "change" && report["result"] == true)
                .count()
                >= 2),
            "the worker processed both later focus reports"
        );
    }
    assert_eq!(
        send_calls(),
        initial_sends + 1,
        "the focus hold was released once: {:?}",
        &effects()[initial_effects..]
    );
    assert_eq!(effects().last().expect("the blur wake")["delivered"], true);

    drop(socket);
    let report = daemon.teardown().expect("teardown");
    assert!(!report.processes_alive_at_drop);
}
