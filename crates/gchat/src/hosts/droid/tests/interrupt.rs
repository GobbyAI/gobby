use serde_json::{Value, json};

use super::permissions;
#[cfg(unix)]
use super::success_script;
use super::{
    Fixture, PROMPT, completed, idle, initialized, notification, response, start_and_read_prompt,
    text,
};
use crate::caller_turn::CallerTurnEnd;
use crate::ws_config::ChatMode;

#[cfg(unix)]
#[tokio::test]
async fn cancelled_droid_start_retains_its_watchdog_until_reap() -> anyhow::Result<()> {
    assert!(held_droid_connect(HeldConnect::Start).await?);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn cancelled_droid_stream_connect_retains_its_watchdog_until_reap() -> anyhow::Result<()> {
    assert!(held_droid_connect(HeldConnect::Stream).await?);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn stop_during_reconnect_allows_the_next_droid_turn() -> anyhow::Result<()> {
    assert!(held_droid_connect(HeldConnect::RuntimeStop).await?);
    Ok(())
}

#[cfg(unix)]
#[derive(Clone, Copy)]
enum HeldConnect {
    Start,
    Stream,
    RuntimeStop,
}

#[cfg(unix)]
async fn held_droid_connect(phase: HeldConnect) -> anyhow::Result<bool> {
    use crate::hosts::tests::watchdog_fixture::{
        CHECK_PENDING, HeldWatchdog, WATCHDOG_LIMIT, process_exists,
    };
    let driver = std::env::var_os("GOBBY_TEST_FAKE_CHILD").expect("fake-child harness binary");
    let watchdog = HeldWatchdog::new(std::path::Path::new(&driver))?;
    let script = success_script();
    let fixture = Fixture::with_watchdog(
        &format!(
            "{script}{}{}",
            script.replacen("launch 1", "launch 2", 1),
            script.replacen("launch 1", "launch 3", 1)
        ),
        ChatMode::Bypass,
        None,
        None,
        Some(watchdog.executable()),
    );
    let reconnect = !matches!(phase, HeldConnect::Start);
    if reconnect {
        watchdog.release()?;
        if matches!(phase, HeldConnect::RuntimeStop) {
            assert_eq!(
                fixture.turn("warm-start", PROMPT).await,
                CallerTurnEnd::Finished
            );
        } else {
            assert!(fixture.prepare("warm-start").await.is_ok());
        }
        fixture.close_connection().await;
        watchdog.hold_next()?;
    }
    let drive_connect = async {
        if reconnect {
            Some(fixture.turn("held-stream", PROMPT).await)
        } else {
            let _ = fixture.prepare("held-start").await;
            None
        }
    };
    let mut drive_connect = Box::pin(drive_connect);
    let pid = tokio::select! {
        pid = watchdog.entered() => pid?,
        _ = &mut drive_connect => anyhow::bail!("Droid connect finished before the watchdog acknowledgement"),
    };
    if matches!(phase, HeldConnect::RuntimeStop) {
        fixture.interrupt().await;
        assert_eq!(drive_connect.await, Some(CallerTurnEnd::Interrupted));
        watchdog.require_reap_before_next_spawn(pid)?;
        watchdog.release()?;
        assert_eq!(
            fixture.turn("after-reconnect-stop", PROMPT).await,
            CallerTurnEnd::Finished
        );
        assert!(fixture.frames().iter().any(|frame| {
            frame["request_id"] == "after-reconnect-stop" && frame["content"] == "fixture answer"
        }));
        fixture.stop().await;
        return Ok(!process_exists(pid));
    }
    drop(drive_connect);
    if reconnect {
        fixture.settle_cancelled_turn().await;
    }
    assert!(
        !matches!(
            tokio::time::timeout(CHECK_PENDING, fixture.stop_attempt()).await,
            Ok(Ok(()))
        ),
        "Droid Stop confirmed before its watchdog was reaped"
    );
    assert!(process_exists(pid));
    assert!(!matches!(
        tokio::time::timeout(CHECK_PENDING, fixture.prepare("before-reap")).await,
        Ok(Ok(_))
    ));

    watchdog.release()?;
    assert!(
        tokio::time::timeout(WATCHDOG_LIMIT, fixture.stop_attempt())
            .await?
            .is_ok()
    );
    let reaped = !process_exists(pid);
    assert!(fixture.prepare("after-reap").await.is_ok());
    fixture.stop().await;
    Ok(reaped)
}

fn interrupt_request() -> Value {
    json!({
        "jsonrpc":"2.0", "type":"request", "factoryApiVersion":"1.0.0",
        "factoryProtocolVersion":"1.25.0", "id":"gobby-interrupt-3",
        "method":"droid.interrupt_session", "params":{}
    })
}

fn before_interrupt() -> String {
    format!(
        "{}stdout {}\nexpect-stdin-json {}\n",
        start_and_read_prompt(),
        text(),
        interrupt_request()
    )
}

#[tokio::test]
async fn failed_child_stop_retains_ownership_until_the_retry_reaps_it() {
    let script = format!(
        "{}stdout {}\nstdout {}\nhang\n",
        start_and_read_prompt(),
        text(),
        idle()
    );
    let fixture = Fixture::new(&script, ChatMode::Bypass);
    assert_eq!(
        fixture.turn("before-stop", PROMPT).await,
        CallerTurnEnd::Finished
    );
    assert_eq!(completed(&fixture.frames(), "before-stop"), 1);
    fixture.fail_child_stops(1);

    assert!(fixture.stop_attempt().await.is_err());
    let retained_after_failure = fixture.owns_child().await;
    fixture.stop().await;
    assert!(
        retained_after_failure,
        "Droid must keep the child until a stop succeeds"
    );
    assert!(!fixture.owns_child().await);
    assert!(fixture.record(1).is_some());
    assert!(fixture.record(2).is_none());
}

#[cfg(unix)]
#[tokio::test]
async fn failed_stop_refuses_a_fresh_turn_until_the_original_child_is_reaped() {
    let script = success_script();
    let fixture = Fixture::new(
        &format!("{script}{}", script.replacen("launch 1", "launch 2", 1)),
        ChatMode::Bypass,
    );
    assert_eq!(
        fixture.turn("before-stop", PROMPT).await,
        CallerTurnEnd::Finished
    );
    assert_eq!(completed(&fixture.frames(), "before-stop"), 1);
    let first_pid = fixture.child_id().await;
    assert!(child_exists(first_pid));
    fixture.fail_child_stops(2);

    assert!(fixture.stop_attempt().await.is_err());
    assert_eq!(
        fixture.turn("blocked-by-stop", PROMPT).await,
        CallerTurnEnd::Finished
    );
    assert_eq!(completed(&fixture.frames(), "blocked-by-stop"), 0);
    assert!(
        fixture.record(2).is_none(),
        "Droid must not launch a replacement while stop remains unconfirmed"
    );

    fixture.stop().await;
    assert!(!child_exists(first_pid));
    assert_eq!(
        fixture.turn("after-stop", PROMPT).await,
        CallerTurnEnd::Finished
    );
    assert_eq!(completed(&fixture.frames(), "after-stop"), 1);
    assert!(fixture.record(2).is_some());
    assert!(fixture.record(3).is_none());
    fixture.stop().await;
}

#[cfg(unix)]
fn signal_child(signal: &str, pid: u32) -> bool {
    std::process::Command::new("kill")
        .args([signal, &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .expect("signal fixture child")
        .success()
}

#[cfg(unix)]
fn child_exists(pid: u32) -> bool {
    signal_child("-0", pid)
}

#[cfg(unix)]
fn parent_pid(pid: u32) -> u32 {
    let parent = std::process::Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "ppid="])
        .output()
        .expect("query fixture parent PID");
    assert!(parent.status.success());
    std::str::from_utf8(&parent.stdout)
        .unwrap()
        .trim()
        .parse()
        .expect("fixture parent PID")
}

#[cfg(unix)]
struct PausedWatchdog(u32);

#[cfg(unix)]
impl Drop for PausedWatchdog {
    fn drop(&mut self) {
        signal_child("-CONT", self.0);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn retry_confirms_the_same_watchdog_stop_before_replacement() {
    let script = success_script();
    let fixture = Fixture::new(
        &format!("{script}{}", script.replacen("launch 1", "launch 2", 1)),
        ChatMode::Bypass,
    );
    assert_eq!(
        fixture.turn("before-watchdog-stop", PROMPT).await,
        CallerTurnEnd::Finished
    );
    assert_eq!(completed(&fixture.frames(), "before-watchdog-stop"), 1);
    let first_pid = fixture.child_id().await;
    let watchdog_pid = parent_pid(first_pid);
    assert!(watchdog_pid > 1 && watchdog_pid != std::process::id());
    assert_eq!(parent_pid(watchdog_pid), std::process::id());
    assert!(signal_child("-STOP", watchdog_pid));
    let watchdog = PausedWatchdog(watchdog_pid);
    let no_receipt = std::time::Duration::from_millis(100);

    assert!(
        tokio::time::timeout(no_receipt, fixture.stop_attempt())
            .await
            .is_err(),
        "stop must stay pending without confirmation"
    );
    assert!(child_exists(first_pid));
    assert!(!matches!(
        tokio::time::timeout(no_receipt, fixture.prepare("before-confirmed-reap")).await,
        Ok(Ok(_))
    ));
    assert!(fixture.record(2).is_none());

    drop(watchdog);
    fixture.stop().await;
    assert!(!child_exists(first_pid));
    let (_, started) = fixture.prepare("after-confirmed-reap").await.unwrap();
    assert!(started);
    assert!(fixture.record(2).is_some());
    assert!(fixture.record(3).is_none());
    fixture.stop().await;
}

async fn interrupt_active_turn(fixture: &Fixture) {
    let turn = fixture.turn("interrupted", PROMPT);
    tokio::pin!(turn);
    let first_frame = tokio::select! {
        _ = &mut turn => panic!("the fake child must still be streaming when Stop arrives"),
        frame = fixture.frame_of_type("chat_stream") => frame,
    };
    assert_eq!(first_frame["content"], "fixture answer");
    fixture.interrupt().await;
    assert_eq!(turn.await, CallerTurnEnd::Interrupted);
    assert_eq!(completed(&fixture.frames(), "interrupted"), 0);
}

fn next_prompt() -> String {
    format!(
        "reply-json-rpc {}\nstdout {}\nstdout {}\nhang\n",
        response(json!({})),
        text(),
        idle()
    )
}

#[tokio::test]
async fn matching_interrupt_response_and_idle_reuse_child_without_late_output() {
    let mut acknowledgement = response(json!({}));
    acknowledgement["id"] = json!("gobby-interrupt-3");
    let late = notification(json!({
        "type":"assistant_text_delta", "messageId":"interrupted-output", "blockIndex":0,
        "textDelta":"late fixture output"
    }));
    let script = format!(
        "{}stdout {acknowledgement}\nstdout {late}\nstdout {}\n{}",
        before_interrupt(),
        idle(),
        next_prompt(),
    );
    let fixture = Fixture::new(&script, ChatMode::Bypass);
    interrupt_active_turn(&fixture).await;
    assert_eq!(
        fixture.turn("after-stop", PROMPT).await,
        CallerTurnEnd::Finished
    );
    let frames = fixture.frames();
    assert_eq!(completed(&frames, "after-stop"), 1);
    assert!(
        frames
            .iter()
            .all(|frame| frame["content"] != "late fixture output")
    );
    assert!(fixture.record(1).is_some());
    assert!(fixture.record(2).is_none());
    fixture.stop().await;
}

async fn wait_for_replacement(first_child_end: &str) -> (bool, usize) {
    let fixture = Fixture::new("", ChatMode::Bypass);
    let mut init_reply = initialized();
    init_reply["id"] = json!("gobby-init-1");
    fixture.set_script(&format!(
        "{}{first_child_end}\nlaunch 2\nexpect-stdin-json {}\nstdout {init_reply}\n{}",
        before_interrupt(),
        fixture.expected_resume(),
        next_prompt(),
    ));
    interrupt_active_turn(&fixture).await;
    assert_eq!(
        fixture.turn("replacement", PROMPT).await,
        CallerTurnEnd::Finished
    );
    assert!(fixture.record(1).is_some());
    let launched = fixture.record(2).is_some();
    let completions = completed(&fixture.frames(), "replacement");
    assert!(fixture.record(3).is_none());
    fixture.stop().await;
    (launched, completions)
}

#[tokio::test]
async fn rejected_interrupt_invalidates_child_even_if_idle_follows() {
    let rejected = json!({
        "jsonrpc":"2.0", "type":"response", "factoryApiVersion":"1.0.0",
        "factoryProtocolVersion":"1.25.0", "id":"gobby-interrupt-3",
        "error":{"code":-32601,"message":"fixture method refused"}
    });
    let replacement =
        wait_for_replacement(&format!("stdout {rejected}\nstdout {}\nhang", idle())).await;
    assert_eq!(replacement, (true, 1));
}

#[tokio::test]
async fn silent_interrupt_invalidates_child_even_when_already_idle() {
    assert_eq!(
        wait_for_replacement(&format!("stdout {}\nhang", idle())).await,
        (true, 1)
    );
}

#[tokio::test]
async fn unrelated_successful_response_cannot_settle_the_interrupt() {
    let mut unrelated = response(json!({}));
    unrelated["id"] = json!("gobby-other-3");
    let replacement =
        wait_for_replacement(&format!("stdout {unrelated}\nstdout {}\nhang", idle())).await;
    assert_eq!(replacement, (true, 1));
}

#[tokio::test]
async fn pending_permission_is_cancelled_before_interrupt_is_sent() {
    let mut acknowledgement = response(json!({}));
    acknowledgement["id"] = json!("gobby-interrupt-3");
    let script = format!(
        "{}stdout {}\nexpect-stdin-json {}\nexpect-stdin-json {}\n\
         stdout {acknowledgement}\nstdout {}\n{}",
        start_and_read_prompt(),
        permissions::request(vec![permissions::read("pending-read")]),
        permissions::reply("cancel"),
        interrupt_request(),
        idle(),
        next_prompt(),
    );
    let fixture = Fixture::new(&script, ChatMode::Bypass);
    fixture.answer_before_tool(json!({"decision":"ask"}));
    let turn = fixture.turn("pending-permission", PROMPT);
    tokio::pin!(turn);
    let frame = tokio::select! {
        _ = &mut turn => panic!("permission must still be pending when Stop arrives"),
        frame = fixture.frame_of_type("tool_status") => frame,
    };
    assert_eq!(frame["tool_call_id"], "pending-read");
    assert_eq!(frame["status"], "pending_approval");
    fixture.interrupt().await;
    assert_eq!(turn.await, CallerTurnEnd::Interrupted);
    assert_eq!(completed(&fixture.frames(), "pending-permission"), 0);
    assert_eq!(fixture.turn("next", PROMPT).await, CallerTurnEnd::Finished);
    assert_eq!(completed(&fixture.frames(), "next"), 1);
    assert!(fixture.record(1).is_some());
    assert!(fixture.record(2).is_none());
    fixture.stop().await;
}
