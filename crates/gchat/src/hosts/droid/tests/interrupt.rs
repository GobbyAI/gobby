use serde_json::{Value, json};

use super::permissions;
use super::{
    Fixture, PROMPT, completed, idle, initialized, notification, response, start_and_read_prompt,
    text,
};
use crate::caller_turn::CallerTurnEnd;
use crate::ws_config::ChatMode;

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
    fixture.fail_next_child_stop().await;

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
