#[path = "tests/fixture.rs"]
mod fixture;
#[path = "tests/interrupt.rs"]
mod interrupt;
#[path = "tests/mode.rs"]
mod mode;
#[path = "tests/observation.rs"]
mod observation;
#[path = "tests/permissions.rs"]
mod permissions;

use serde_json::{Value, json};

use crate::caller_turn::CallerTurnEnd;
use crate::ws_config::ChatMode;

use self::fixture::Fixture;

const START: &str = "launch 1\n";
const PROMPT: &str = "private fixture prompt";
const PRIVATE_DIAGNOSTIC: &str = "private fixture diagnostic";

fn response(result: Value) -> Value {
    json!({
        "jsonrpc": "2.0", "type": "response", "factoryApiVersion": "1.0.0",
        "factoryProtocolVersion": "1.25.0", "id": "$request_id", "result": result
    })
}

fn notification(payload: Value) -> Value {
    json!({
        "jsonrpc": "2.0", "type": "notification", "factoryApiVersion": "1.0.0",
        "factoryProtocolVersion": "1.25.0", "method": "droid.session_notification",
        "params": {"notification": payload}
    })
}

fn idle() -> Value {
    notification(json!({"type":"droid_working_state_changed", "newState":"idle"}))
}

fn text() -> Value {
    notification(json!({
        "type":"assistant_text_delta", "messageId":"assistant-1", "blockIndex":0,
        "textDelta":"fixture answer"
    }))
}

fn initialized() -> Value {
    response(json!({"sessionId":"fixture-sdk-1", "settings":{"modelId":"fixture-model"}}))
}

fn start_and_read_prompt() -> String {
    format!(
        "{START}reply-json-rpc {}\nreply-json-rpc {}\n",
        initialized(),
        response(json!({}))
    )
}

fn success_script() -> String {
    format!(
        "{}stdout {}\nstdout {}\nhang\n",
        start_and_read_prompt(),
        text(),
        idle()
    )
}

fn prompt(sequence: usize, text: &str) -> Value {
    json!({
        "jsonrpc":"2.0", "type":"request", "factoryApiVersion":"1.0.0",
        "factoryProtocolVersion":"1.25.0", "id":format!("gobby-message-{sequence}"),
        "method":"droid.add_user_message", "params":{"text":text}
    })
}

fn completed(frames: &[Value], request: &str) -> usize {
    frames
        .iter()
        .filter(|frame| {
            frame["request_id"] == request
                && frame["type"] == "chat_stream"
                && frame["done"] == true
        })
        .count()
}

#[tokio::test]
async fn absent_launch_refuses_before_start_and_valid_launch_starts_one_child() {
    let fixture = Fixture::new(&success_script(), ChatMode::Bypass);
    fixture.reject_launch(true);
    assert_eq!(
        fixture.turn("unavailable", PROMPT).await,
        CallerTurnEnd::Finished
    );
    assert_eq!(fixture.frames()[0]["type"], "error");
    assert!(
        fixture.record(1).is_none(),
        "a refused launch must not start the child"
    );

    fixture.reject_launch(false);
    assert_eq!(
        fixture.turn("available", PROMPT).await,
        CallerTurnEnd::Finished
    );
    let child = fixture
        .record(1)
        .expect("a valid launch starts a local fixture child");
    assert!(fixture.record(2).is_none());
    assert!(
        child
            .argv
            .windows(2)
            .any(|pair| pair[0] == "--auto" && pair[1] == "low")
    );
    for key in ["GOBBY_HOOKS_DISABLED", "GOBBY_WEB_CHAT_CHILD"] {
        assert!(
            child
                .env
                .iter()
                .any(|(name, value)| name == key && value == "1"),
            "missing {key}"
        );
    }
    assert!(
        child
            .argv
            .iter()
            .all(|arg| !arg.to_string_lossy().contains(PROMPT))
    );
    assert_eq!(completed(&fixture.frames(), "available"), 1);
    fixture.stop().await;
}

#[tokio::test]
async fn connected_turn_delivers_text_and_one_terminal_frame() {
    let script = format!(
        "{}stdout {}\nstdout {}\nstdout {}\nhang\n",
        start_and_read_prompt(),
        text(),
        idle(),
        idle()
    );
    let fixture = Fixture::new(&script, ChatMode::Bypass);
    assert_eq!(
        fixture.turn("stream", PROMPT).await,
        CallerTurnEnd::Finished
    );

    let frames = fixture.frames();
    assert!(
        frames
            .iter()
            .any(|frame| frame["content"] == "fixture answer")
    );
    assert_eq!(completed(&frames, "stream"), 1);
    assert!(frames.iter().all(|frame| frame["type"] != "error"));
    assert_eq!(fixture.trace(), ["prompt delivered", "answer", "done"]);
    fixture.stop().await;
}

#[tokio::test]
async fn child_receives_compaction_context_on_both_prompts_with_persona_only_on_first() {
    let fixture = Fixture::new("", ChatMode::Bypass);
    let first = prompt(2, &fixture.expected_prompt("first fixture message", true));
    let second = prompt(3, &fixture.expected_prompt("second fixture message", false));
    fixture.set_script(&format!(
        "{START}reply-json-rpc {}\nexpect-stdin-json {first}\nstdout {}\nstdout {}\n\
         expect-stdin-json {second}\nstdout {}\nstdout {}\nhang\n",
        initialized(),
        text(),
        idle(),
        text(),
        idle(),
    ));
    assert_eq!(
        fixture.turn("first", "first fixture message").await,
        CallerTurnEnd::Finished
    );
    assert_eq!(
        fixture.turn("second", "second fixture message").await,
        CallerTurnEnd::Finished
    );
    let frames = fixture.frames();
    assert_eq!(completed(&frames, "first"), 1);
    assert_eq!(completed(&frames, "second"), 1);
    assert!(
        fixture.record(2).is_none(),
        "the live child owns both turns"
    );
    fixture.stop().await;
}

#[tokio::test]
async fn partial_prompt_write_does_not_acknowledge_or_consume_owed_context() {
    const OWED: &str = "private context staged by fixture hook";
    let fixture = Fixture::new("", ChatMode::Bypass);
    let retry = prompt(
        2,
        &fixture.expected_prompt(&format!("{OWED}\n\nnew message"), true),
    );
    let next = prompt(3, &fixture.expected_prompt("following message", false));
    let mut resume_reply = initialized();
    resume_reply["id"] = json!("gobby-init-1");
    fixture.set_script(&format!(
        "{START}reply-json-rpc {}\nexit-after-stdin-byte\n\
         launch 2\nexpect-stdin-json {}\nstdout {resume_reply}\n\
         expect-stdin-json {retry}\nstdout {}\nstdout {}\n\
         expect-stdin-json {next}\nstdout {}\nstdout {}\nhang\n",
        initialized(),
        fixture.expected_resume(),
        text(),
        idle(),
        text(),
        idle(),
    ));
    fixture.stage_context(OWED);

    assert_eq!(
        fixture.turn("broken-write", &"x".repeat(256 * 1024)).await,
        CallerTurnEnd::Finished
    );
    assert!(
        fixture.trace().is_empty(),
        "a partial write is never acknowledged"
    );
    assert_eq!(completed(&fixture.frames(), "broken-write"), 0);
    assert!(fixture.record(1).is_some());
    assert!(
        fixture.record(2).is_none(),
        "a partial prompt write is never replayed"
    );

    assert_eq!(
        fixture.turn("recovered", "new message").await,
        CallerTurnEnd::Finished
    );
    assert_eq!(
        fixture.turn("settled", "following message").await,
        CallerTurnEnd::Finished
    );
    let frames = fixture.frames();
    assert_eq!(completed(&frames, "recovered"), 1);
    assert_eq!(completed(&frames, "settled"), 1);
    assert_eq!(
        fixture
            .trace()
            .iter()
            .filter(|event| **event == "prompt delivered")
            .count(),
        2
    );
    assert!(!serde_json::to_string(&frames).unwrap().contains(OWED));
    fixture.stop().await;
}

#[tokio::test]
async fn correlated_usage_is_retained_in_terminal_completion() {
    let usage = notification(json!({
        "type":"session_token_usage_changed", "sessionId":"fixture-sdk-1",
        "tokenUsage":{"inputTokens":23,"outputTokens":7,"cacheReadTokens":3}
    }));
    let script = format!(
        "{}stdout {usage}\nstdout {}\nstdout {}\nhang\n",
        start_and_read_prompt(),
        text(),
        idle(),
    );
    let fixture = Fixture::new(&script, ChatMode::Bypass);
    assert_eq!(fixture.turn("usage", PROMPT).await, CallerTurnEnd::Finished);

    let frames = fixture.frames();
    let terminal = frames
        .iter()
        .find(|frame| frame["type"] == "chat_stream" && frame["done"] == true)
        .expect("a completed stream must deliver its terminal frame");
    assert_eq!(terminal["sdk_session_id"], "fixture-sdk-1");
    assert_eq!(terminal["usage"]["input_tokens"], 23);
    assert_eq!(terminal["usage"]["output_tokens"], 7);
    assert_eq!(terminal["usage"]["cache_read_input_tokens"], 3);
    fixture.stop().await;
}

#[tokio::test]
async fn refused_answer_output_finishes_with_error_instead_of_completion() {
    let fixture = Fixture::new(&success_script(), ChatMode::Bypass);
    fixture.refuse_answer();
    assert_eq!(
        fixture.turn("refused-output", PROMPT).await,
        CallerTurnEnd::Finished
    );

    let frames = fixture.frames();
    assert_eq!(fixture.trace(), ["prompt delivered"]);
    assert!(frames.iter().any(|frame| frame["type"] == "error"));
    assert_eq!(completed(&frames, "refused-output"), 0);
    fixture.stop().await;
}

#[tokio::test]
async fn provider_loss_after_prompt_reports_one_error_and_does_not_replay() {
    let script = format!(
        "{}stdout {}\nstderr {PRIVATE_DIAGNOSTIC}\nexit 7\nlaunch *\nexit 8\n",
        start_and_read_prompt(),
        text(),
    );
    let fixture = Fixture::new(&script, ChatMode::Bypass);
    assert_eq!(
        fixture.turn("dropped", PROMPT).await,
        CallerTurnEnd::Finished
    );

    let frames = fixture.frames();
    assert!(
        frames
            .iter()
            .any(|frame| frame["content"] == "fixture answer")
    );
    assert_eq!(
        frames
            .iter()
            .filter(|frame| frame["type"] == "error")
            .count(),
        1
    );
    assert_eq!(completed(&frames, "dropped"), 0);
    assert!(fixture.record(1).is_some());
    assert!(
        fixture.record(2).is_none(),
        "could have executed the first prompt"
    );
    let rendered = serde_json::to_string(&frames).unwrap();
    assert!(!rendered.contains(PRIVATE_DIAGNOSTIC));
    assert!(!rendered.contains(PROMPT));
    fixture.stop().await;
}
