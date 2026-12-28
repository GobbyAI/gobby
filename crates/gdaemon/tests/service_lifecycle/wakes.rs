//! Wakes and receipts wait for the generation's open: a won receipt marks its message once, an
//! acknowledgement written while the gate is shut is consumed only after the open, a hook the gate
//! refused after bind is dispatched once after the open, a refused tool decision is discarded, and
//! a live wake with no channel leaves the message for the next hook.

use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use gobby_core::bootstrap::RouteBackend;
use gobby_test_support::full_daemon::FullDaemon;
use gobby_test_support::http_sender::{agent, request_timeout};
use serde_json::{Value, json};

use super::{
    Case, SESSION_STEP, WAIT, admission_state, boots, checkout_python, gated, held, home_of,
    json_lines, op_records, post, release, run_wake_seed, start, test_hub, wait_open, wait_until,
};

mod viewer_focus;

const INBOX: &str = "hooks/inbox";
const DISPATCHES: &str = "service-dispatches.jsonl";
const WAKES: &str = "service-wakes.jsonl";
const SDK_WAKES: &str = "service-sdk-wakes.jsonl";
const TERMINAL_WAKES: &str = "service-terminal-wakes.jsonl";
/// The park bootstrap's pane log: one record per worker start for each pane it opens or finds.
const PANES: &str = "recovery-panes.jsonl";
/// The provider session id of the session whose managed terminal is a live pane.
const PANE_SESSION: &str = "5c0e7a1d-2b4f-4c8e-9a6d-3f1b0e2d4c18";
const DRAIN_PASSES: &str = "service-drain-passes.jsonl";
const CONTENT: &str = "service lifecycle probe";
const DROP_LISTENER: &str = "service-drop-listener";
const HOOKS_ENDPOINT: &str = "/api/hooks/execute";
const ENVELOPE_HEADER: &str = "X-Gobby-Envelope-Id";
const RECEIPT_FIELD: &str = "_gobby_delivery_receipt";
const CLASSIFICATION: &str = "hook_barrier_classification";
const DRAIN: &str = "hook_inbox_drain";
const SEND_MESSAGE: &str = "/api/mcp/gobby-agents/tools/send_message";

pub(super) fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("the clock is after the epoch")
        .as_millis()
}

/// A ghook-shaped envelope id stamped `ms`.
pub(super) fn envelope_id(ms: u128) -> String {
    format!("n-{ms}-{}", uuid::Uuid::new_v4())
}

fn inbox(home: &Path) -> PathBuf {
    home.join(INBOX)
}

fn machine_id(home: &Path) -> String {
    std::fs::read_to_string(home.join("machine_id"))
        .expect("the harness home names its machine")
        .trim()
        .to_owned()
}

pub(super) fn seed_command(daemon: &FullDaemon, command: &[&str]) -> Value {
    run_wake_seed(&checkout_python(), &home_of(daemon), command).expect("the wake seed runs")
}

/// A provider session id: Claude's are UUIDs, and the hook route keys a receipt to one.
fn provider_session_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// A PreToolUse hook envelope from the session with `external_id`.
pub(super) fn pre_tool_use(daemon: &FullDaemon, external_id: &str) -> Value {
    let home = home_of(daemon);
    let project = daemon.home().join("project");
    json!({
        "schema_version": 1,
        "enqueued_at": "2026-11-28T00:00:00Z",
        "critical": false,
        "response_capability": "hook-response.v1",
        "hook_type": "PreToolUse",
        "source": "claude",
        "input_data": {
            "hook_event_name": "PreToolUse",
            "session_id": external_id,
            "machine_id": machine_id(&home),
            "cwd": project.display().to_string(),
            "tool_name": "Read",
            "tool_input": {"file_path": project.join("README.md").display().to_string()},
        },
    })
}

/// Writes `envelope` to the inbox as ghook enqueues it before delivery.
pub(super) fn enqueue(home: &Path, id: &str, envelope: &Value) {
    let dir = inbox(home);
    std::fs::create_dir_all(&dir).expect("create the hook inbox");
    std::fs::write(dir.join(format!("{id}.json")), envelope.to_string()).expect("enqueue");
}

/// Overwrites the delivered envelope's inbox file with its delivery acknowledgement, as ghook
/// does once the hook output is flushed.
fn acknowledge(home: &Path, carrier: &str, receipt: &Value) {
    let original = receipt["original_envelope_id"]
        .as_str()
        .expect("the receipt names its envelope");
    let ack = json!({
        "schema_version": 1,
        "kind": "delivery-receipt",
        "enqueued_at": "2026-11-28T00:00:00Z",
        "receipt_id": receipt["receipt_id"],
        "original_envelope_id": original,
        "delivery_generation": receipt["delivery_generation"],
    });
    let dir = inbox(home);
    std::fs::create_dir_all(&dir).expect("create the hook inbox");
    std::fs::write(dir.join(format!("{carrier}.json")), ack.to_string()).expect("acknowledge");
}

/// A live hook delivery from the provider session `external_id`: the envelope is enqueued, then
/// posted with its id. On a 200 the inbox file is removed, or replaced by the acknowledgement
/// when the answer carries a receipt, which is returned with the body.
pub(super) fn deliver_for_session(
    daemon: &FullDaemon,
    external_id: &str,
    credential: Option<&super::auth::Credentials>,
) -> (Option<(u16, Value)>, Option<Value>) {
    let home = home_of(daemon);
    let id = envelope_id(now_ms());
    let envelope = pre_tool_use(daemon, external_id);
    enqueue(&home, &id, &envelope);
    let answer = post_hook_for_session(daemon, &id, &envelope, credential);
    let receipt = answer
        .as_ref()
        .filter(|(status, _)| *status == 200)
        .map(|(_, body)| body[RECEIPT_FIELD].clone())
        .filter(|receipt| !receipt.is_null());
    match (&answer, &receipt) {
        (_, Some(receipt)) => acknowledge(&home, &id, receipt),
        (Some((200, _)), None) => {
            let _ = std::fs::remove_file(inbox(&home).join(format!("{id}.json")));
        }
        _ => {}
    }
    (answer, receipt)
}

fn post_hook(daemon: &FullDaemon, id: &str, envelope: &Value) -> Option<(u16, Value)> {
    post_hook_for_session(daemon, id, envelope, None)
}

fn post_hook_for_session(
    daemon: &FullDaemon,
    id: &str,
    envelope: &Value,
    credential: Option<&super::auth::Credentials>,
) -> Option<(u16, Value)> {
    let url = format!("{}{HOOKS_ENDPOINT}", daemon.front_door());
    let hook_type = envelope["hook_type"].as_str();
    let mut request = agent()
        .post(&url)
        .timeout(request_timeout("POST", HOOKS_ENDPOINT, hook_type))
        .set(ENVELOPE_HEADER, id)
        .set("Content-Type", "application/json");
    if let Some(credential) = credential {
        for (name, value) in super::auth::live_agent(credential) {
            request = request.set(name, &value);
        }
    } else {
        request = request.set(
            "Authorization",
            &format!("Bearer {}", daemon.operator_key()),
        );
    }
    let sent = Instant::now();
    let result = request.send_string(&envelope.to_string());
    let response = match result {
        Ok(response) => response,
        Err(error) => {
            let elapsed = sent.elapsed();
            let kind = error.kind();
            let io = std::error::Error::source(&error)
                .and_then(|source| source.downcast_ref::<std::io::Error>())
                .map(std::io::Error::kind);
            let Some(response) = error.into_response() else {
                eprintln!("hook post without an answer: {kind:?}, io {io:?}, after {elapsed:?}");
                return None;
            };
            response
        }
    };
    let status = response.status();
    let body = response
        .into_string()
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or(Value::Null);
    Some((status, body))
}

/// The registered session's id and one undelivered message to it.
fn session_with_message(daemon: &FullDaemon, external_id: &str) -> (String, String) {
    let session = seed_command(daemon, &["session", external_id])["session_id"]
        .as_str()
        .expect("the session id")
        .to_owned();
    let message = seed_command(daemon, &["message", &session])["message_id"]
        .as_str()
        .expect("the message id")
        .to_owned();
    (session, message)
}

fn delivered_at(daemon: &FullDaemon, message: &str) -> Value {
    seed_command(daemon, &["message-state", message])["delivered_at"].clone()
}

/// The hook route's executions of envelope `id`.
fn dispatches_of(home: &Path, id: &str) -> Vec<Value> {
    json_lines(home, DISPATCHES)
        .into_iter()
        .filter(|record| record["envelope_id"] == json!(id) && record["executed"] == json!(true))
        .collect()
}

/// The ms the first hook-route execution of envelope `id` was recorded at.
fn first_dispatch_ms(home: &Path, id: &str) -> u64 {
    dispatches_of(home, id)
        .first()
        .and_then(|record| record["ms"].as_u64())
        .expect("the envelope was dispatched")
}

/// Waits until an inbox drain pass that started after `after_ms` has returned. The periodic
/// drain runs once at the open and then every minute; a pass begun after a dispatch is the
/// replay that would repeat an envelope whose processed mark was lost.
fn a_drain_pass_after(home: &Path, after_ms: u64) -> bool {
    wait_until(WAIT, || {
        json_lines(home, DRAIN_PASSES).iter().any(|pass| {
            pass["started_ms"]
                .as_u64()
                .is_some_and(|started| started > after_ms)
        })
    })
}

/// The first post-open hook delivers BACK and leaves the acknowledged message consumed.
fn assert_back_after_open(
    daemon: &FullDaemon,
    external: &str,
    session: &str,
    message: &str,
    old_receipt: &Value,
    credential: Option<&super::auth::Credentials>,
) {
    // BACK is sent off the supervisor after the open. Observe the queued message
    // without issuing a hook that could consume it before the assertion.
    assert!(
        wait_until(WAIT, || {
            let latest = seed_command(daemon, &["latest-message", session]);
            latest["message_id"]
                .as_str()
                .is_some_and(|id| id != message)
                && latest["delivered_at"].is_null()
        }),
        "the new generation queued a notice for the session"
    );
    let (answer, receipt) = deliver_for_session(daemon, external, credential);
    let Some((200, body)) = &answer else {
        panic!("the first post-open hook succeeded: {answer:?}");
    };
    let context = body["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap_or_default();
    assert!(
        !context.contains(message) && !context.contains(CONTENT),
        "the acknowledged message stays consumed: {body}"
    );
    let mut lines = context.lines();
    assert_eq!(
        lines.next(),
        Some("[Pending P2P messages from other sessions]:")
    );
    assert!(
        lines.next().is_some_and(|line| {
            line.contains("DAEMON BACK: the daemon is healthy. Resume task work.")
                && line.contains("type=daemon_notice")
        }) && lines.next().is_none(),
        "the first post-open hook injects exactly one BACK notice: {body}"
    );
    let receipt = receipt.unwrap_or_else(|| panic!("BACK won a receipt: {body}"));
    assert_ne!(receipt["receipt_id"], old_receipt["receipt_id"]);
    assert_ne!(
        receipt["original_envelope_id"], old_receipt["original_envelope_id"],
        "the post-open receipt belongs to BACK"
    );
}

/// Ends the open generation's listener and waits for the replacement to open.
fn replace_generation(daemon: &FullDaemon) {
    let home = home_of(daemon);
    std::fs::write(home.join(DROP_LISTENER), "").expect("ask the worker to end its listener");
    let reopened = wait_until(WAIT, || {
        boots(&home) >= 2 && admission_state(daemon).as_deref() == Some("open")
    });
    assert!(reopened, "the replacement generation opened");
}

/// A receipt the hook won marks its message delivered once: a repeated acknowledgement marks
/// nothing more, in the same generation or in the replacement.
#[test]
fn a_won_receipt_marks_its_message_once_and_a_later_generation_marks_nothing() {
    let Some(_url) = test_hub() else { return };
    let daemon = start(Case {
        directives: json!({"drop_listener": true}),
        ..Case::default()
    });
    let home = home_of(&daemon);
    assert!(wait_open(&daemon), "the generation opened");
    let credential = super::auth::native_hooks(&home).then(|| super::auth::credentials(&daemon));
    let external = credential
        .as_ref()
        .map_or_else(provider_session_id, |value| value.external_id.clone());
    let (session, message) = credential.as_ref().map_or_else(
        || session_with_message(&daemon, &external),
        |value| {
            let message = seed_command(&daemon, &["message", &value.session_id]);
            (
                value.session_id.clone(),
                message["message_id"]
                    .as_str()
                    .expect("the message id")
                    .to_owned(),
            )
        },
    );
    let (answer, receipt) = deliver_for_session(&daemon, &external, credential.as_ref());
    let receipt = receipt.unwrap_or_else(|| panic!("the hook won a receipt: {answer:?}"));
    let first_carrier = receipt["original_envelope_id"]
        .as_str()
        .expect("the first receipt names its initial envelope");
    let (second, _) = deliver_for_session(&daemon, &external, credential.as_ref());
    if credential.is_some() {
        assert!(wait_until(WAIT, || !delivered_at(&daemon, &message).is_null()));
    }
    let marked = delivered_at(&daemon, &message);
    assert!(
        !marked.is_null(),
        "the next hook's sweep marked the message delivered: {second:?}"
    );
    acknowledge(&home, first_carrier, &receipt);
    deliver_for_session(&daemon, &external, credential.as_ref());
    assert_eq!(
        delivered_at(&daemon, &message),
        marked,
        "a repeated acknowledgement marks nothing more"
    );
    replace_generation(&daemon);
    acknowledge(&home, first_carrier, &receipt);
    assert_back_after_open(
        &daemon,
        &external,
        &session,
        &message,
        &receipt,
        credential.as_ref(),
    );
    assert_eq!(
        delivered_at(&daemon, &message),
        marked,
        "the replacement generation marks nothing for the old receipt"
    );
    let report = daemon.teardown().expect("teardown");
    assert!(!report.processes_alive_at_drop);
}

#[test]
fn native_grok_briefing_queues_selected_mail_until_a_rendered_receipt_is_acknowledged() {
    let Some(_url) = test_hub() else { return };
    let daemon = start(Case {
        seed_commands: vec![vec!["config", "hooks.grok_pending_message_selection=2"]],
        ..Case::default()
    });
    let home = home_of(&daemon);
    if !super::auth::native_hooks(&home) {
        return;
    }
    assert!(wait_open(&daemon));
    let credentials = super::auth::credentials_for(&daemon, "grok", "0");
    let session = &credentials.session_id;
    let settle_preparatory_receipt = |stage: &str, id: &str, response: &Value| {
        let Some(receipt) = response
            .get(RECEIPT_FIELD)
            .filter(|receipt| !receipt.is_null())
        else {
            println!("Grok fixture {stage}: no preparatory receipt");
            return;
        };
        acknowledge(&home, id, receipt);
        assert!(
            wait_until(WAIT, || {
                seed_command(&daemon, &["receipt-state", session, id])["state"] == "acknowledged"
            }),
            "Grok fixture {stage}: expected the preparatory receipt to be acknowledged"
        );
        println!("Grok fixture {stage}: preparatory receipt acknowledged");
    };
    let messages = (0..3)
        .map(|_| {
            seed_command(&daemon, &["message", session])["message_id"]
                .as_str()
                .expect("message id")
                .to_owned()
        })
        .collect::<Vec<_>>();
    let briefing = || seed_command(&daemon, &["grok-briefing", session])["ids"].clone();
    let mut tool = pre_tool_use(&daemon, &credentials.external_id);
    tool["source"] = json!("grok");
    let mut stop = tool.clone();
    stop["hook_type"] = json!("Stop");
    stop["input_data"]["hook_event_name"] = json!("Stop");
    let id = envelope_id(now_ms());
    let (status, response) = post_hook_for_session(&daemon, &id, &stop, Some(&credentials))
        .expect("Grok's stop hook answered");
    assert_eq!(status, 200);
    assert!(response["hookSpecificOutput"]["additionalContext"].is_null());
    assert_eq!(
        briefing(),
        json!([]),
        "Stop never queues fresh mailbox entries"
    );
    for message in &messages {
        assert!(delivered_at(&daemon, message).is_null());
    }
    settle_preparatory_receipt("Stop", &id, &response);
    let mut prompt = tool.clone();
    prompt["hook_type"] = json!("UserPromptSubmit");
    prompt["input_data"]["hook_event_name"] = json!("UserPromptSubmit");
    prompt["input_data"]["prompt"] = json!("Inspect the fixture context");
    let expected_mailbox = [
        format!("p2p:{}", messages[0]),
        format!("p2p:{}", messages[1]),
    ];
    for (prompt_number, stage) in ["first prompt", "second prompt"].into_iter().enumerate() {
        let id = envelope_id(now_ms());
        let (status, response) = post_hook_for_session(&daemon, &id, &prompt, Some(&credentials))
            .expect("Grok's prompt hook answered");
        assert_eq!(status, 200);
        assert!(response["hookSpecificOutput"]["additionalContext"].is_null());
        let snapshot = briefing();
        let ids = snapshot
            .as_array()
            .expect("briefing IDs are an array")
            .iter()
            .map(|value| value.as_str().expect("a briefing component ID"))
            .collect::<Vec<_>>();
        if prompt_number == 0 {
            let turn = format!("turn:{id}");
            assert_eq!(ids.iter().filter(|&&item| item == turn.as_str()).count(), 1);
        }
        let mailbox = ids
            .into_iter()
            .filter(|id| id.starts_with("p2p:"))
            .collect::<Vec<_>>();
        assert_eq!(mailbox, expected_mailbox);
        settle_preparatory_receipt(stage, &id, &response);
    }
    let id = envelope_id(now_ms());
    enqueue(&home, &id, &tool);
    let (status, response) = post_hook_for_session(&daemon, &id, &tool, Some(&credentials))
        .expect("Grok's pre-tool hook answered");
    assert_eq!(status, 200);
    let text = response["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .expect("Grok rendered its briefing");
    for message in &messages[..2] {
        assert_eq!(text.matches(message).count(), 1);
        assert!(delivered_at(&daemon, message).is_null());
    }
    assert!(!text.contains(&messages[2]));
    let receipt = &response[RECEIPT_FIELD];
    assert_eq!(receipt["original_envelope_id"], id);
    acknowledge(&home, &id, receipt);
    assert!(wait_until(WAIT, || briefing() == json!([])));
    let delivery_times = [&messages[0], &messages[1]].map(|message| delivered_at(&daemon, message));
    assert!(delivery_times.iter().all(|time| !time.is_null()));
    assert!(delivered_at(&daemon, &messages[2]).is_null());
    let (status, duplicate) = post_hook_for_session(&daemon, &id, &tool, Some(&credentials))
        .expect("the repeated Grok delivery answered");
    assert_eq!(status, 200);
    assert_eq!(duplicate, response);
    assert_eq!(briefing(), json!([]));
    for (message, time) in messages[..2].iter().zip(delivery_times) {
        assert_eq!(delivered_at(&daemon, message), time);
    }

    let fresh_id = envelope_id(now_ms());
    assert_ne!(fresh_id, id);
    let (status, fresh) = post_hook_for_session(&daemon, &fresh_id, &tool, Some(&credentials))
        .expect("the fresh Grok pre-tool hook answered");
    assert_eq!(status, 200);
    let fresh = fresh["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap_or_default();
    for message in &messages[..2] {
        assert!(!fresh.contains(message), "Grok repeated {message}: {fresh}");
    }
    let report = daemon.teardown().expect("teardown");
    assert!(!report.processes_alive_at_drop);
}

#[test]
fn native_agy_delivers_mail_at_the_first_model_invocation() {
    if let Some((marked, after_next_call)) = agy_mail_at_invocation(0) {
        assert_eq!(marked, after_next_call);
    }
}

#[test]
fn native_agy_delivers_mail_that_arrives_during_a_turn() {
    if let Some((marked, after_next_call)) = agy_mail_at_invocation(2) {
        assert_eq!(marked, after_next_call);
    }
}

#[test]
fn an_exhausted_agy_continuation_leaves_mail_for_the_next_ordinary_invocation() {
    let Some(_url) = test_hub() else { return };
    let daemon = start(Case::default());
    let home = home_of(&daemon);
    assert!(super::auth::native_hooks(&home));
    assert!(wait_open(&daemon));
    let credentials = super::auth::credentials_for(&daemon, "agy", "0");

    const RULE: &str = "fixture-agy-turn-budget";
    let (status, response) = post(
        &daemon,
        "/api/rules",
        &json!({
            "name": RULE,
            "definition": {
                "event": "after_agent",
                "effects": [{"type": "block", "reason": "fixture requests another invocation"}],
            },
        }),
    )
    .expect("create the continuation fixture rule");
    assert_eq!(status, 201, "{response}");
    let tagged = agent()
        .request("PUT", &format!("{}/api/rules/{RULE}", daemon.front_door()))
        .set(
            "Authorization",
            &format!("Bearer {}", daemon.operator_key()),
        )
        .set("Content-Type", "application/json")
        .send_string(r#"{"tags":["default"]}"#)
        .expect("make the fixture rule visible to the session");
    assert_eq!(tagged.status(), 200);

    let mut hook = pre_tool_use(&daemon, &credentials.external_id);
    hook["enqueued_at"] = json!(chrono::Utc::now().to_rfc3339());
    hook["source"] = json!("agy");
    hook["hook_type"] = json!("PostInvocation");
    hook["input_data"] = json!({
        "conversationId": credentials.external_id,
        "workspacePaths": [daemon.home().join("project")],
        "machine_id": machine_id(&home),
        "executionNum": 7,
    });
    let deliver = |id: &str, hook: &Value| {
        let (status, response) = post_hook_for_session(&daemon, id, hook, Some(&credentials))
            .expect("the native AGY hook answered");
        assert_eq!(status, 200, "{} {response}", hook["hook_type"]);
        response
    };
    let assert_acknowledged = |id: &str| {
        assert_eq!(
            seed_command(&daemon, &["receipt-state", &credentials.session_id, id])["state"],
            "acknowledged",
            "the next native invocation settled receipt {id}"
        );
    };
    let seed = seed_command(&daemon, &["message", &credentials.session_id]);
    let message = seed["message_id"].as_str().expect("message id");
    let mut prior_id = None::<String>;
    for invocation in 0..10 {
        hook["input_data"]["invocationNum"] = json!(invocation);
        let id = envelope_id(now_ms());
        enqueue(&home, &id, &hook);
        let response = if invocation == 0 {
            let refused = agent()
                .post(&format!("{}{HOOKS_ENDPOINT}", daemon.front_door()))
                .set(ENVELOPE_HEADER, &id)
                .set("Content-Type", "application/json")
                .set("Authorization", "Bearer expired-fixture-session-token")
                .send_string(&hook.to_string())
                .expect_err("the expired session token must be refused");
            assert_eq!(refused.into_response().expect("401 response").status(), 401);
            let (status, response) =
                post_hook(&daemon, &id, &hook).expect("unbound retry answered");
            assert_eq!(status, 200, "{response}");
            response
        } else {
            deliver(&id, &hook)
        };
        // A live invocation sweeps the preceding ack before preparing its own receipt.
        if let Some(prior) = prior_id.as_deref() {
            assert_acknowledged(prior);
            assert!(delivered_at(&daemon, message).is_null());
        }
        assert_eq!(
            response["terminationBehavior"], "force_continue",
            "{response}"
        );
        let receipt = &response[RECEIPT_FIELD];
        assert_eq!(receipt["original_envelope_id"], id);
        if invocation == 0 {
            let first = seed_command(&daemon, &["receipt-budgets", &id]);
            // The same envelope and enqueue timestamp are retried after losing the reply.
            let duplicate = deliver(&id, &hook);
            let repeated = seed_command(&daemon, &["receipt-budgets", &id]);
            assert_eq!(
                first["rows"],
                json!([{
                    "session_id": credentials.session_id,
                    "original_envelope_id": id,
                    "current_envelope_id": id,
                    "state": "prepared",
                    "delivery_generation": 1,
                    "execution_num": 0,
                    "count": 1,
                }]),
                "fallback and bound retry receipt states: {first} / {repeated}"
            );
            assert_eq!(first, repeated, "the bound retry spends no additional slot");
            assert_eq!(&duplicate[RECEIPT_FIELD], receipt);
            assert_ne!(
                duplicate["terminationBehavior"], "force_continue",
                "{duplicate}"
            );
            assert!(!duplicate.to_string().contains(CONTENT), "{duplicate}");
            acknowledge(&home, &id, &duplicate[RECEIPT_FIELD]);
        } else {
            acknowledge(&home, &id, receipt);
        }
        prior_id = Some(id);
    }

    let previous = envelope_id(now_ms());
    seed_command(
        &daemon,
        &["old-receipt", &credentials.session_id, &previous, message],
    );
    hook["input_data"]["invocationNum"] = json!(10);
    let exhausted_id = envelope_id(now_ms());
    enqueue(&home, &exhausted_id, &hook);
    let exhausted = deliver(&exhausted_id, &hook);
    assert_acknowledged(prior_id.as_deref().expect("tenth receipt"));
    let carried = &exhausted[RECEIPT_FIELD];
    assert_eq!(carried["original_envelope_id"], previous);
    assert_eq!(carried["delivery_generation"], 2);
    assert_ne!(
        exhausted["terminationBehavior"], "force_continue",
        "{exhausted}"
    );
    assert!(!exhausted.to_string().contains(CONTENT), "{exhausted}");
    assert!(delivered_at(&daemon, message).is_null());
    acknowledge(&home, &exhausted_id, carried);

    hook["hook_type"] = json!("PreInvocation");
    hook["input_data"]["invocationNum"] = json!(11);
    let ordinary_id = envelope_id(now_ms());
    enqueue(&home, &ordinary_id, &hook);
    let ordinary = deliver(&ordinary_id, &hook);
    assert_acknowledged(&exhausted_id);
    assert!(ordinary.to_string().contains(CONTENT), "{ordinary}");
    assert!(delivered_at(&daemon, message).is_null());
    acknowledge(&home, &ordinary_id, &ordinary[RECEIPT_FIELD]);
    assert!(wait_until(WAIT, || !delivered_at(&daemon, message).is_null()));
    let marked = delivered_at(&daemon, message);
    hook["input_data"]["invocationNum"] = json!(12);
    let later = deliver(&envelope_id(now_ms()), &hook);
    assert!(!later.to_string().contains(CONTENT), "{later}");
    assert_eq!(delivered_at(&daemon, message), marked);
    let report = daemon.teardown().expect("teardown");
    assert!(!report.processes_alive_at_drop);
}

fn agy_mail_at_invocation(invocation: u32) -> Option<(Value, Value)> {
    let _url = test_hub()?;
    let daemon = start(Case::default());
    let home = home_of(&daemon);
    assert!(super::auth::native_hooks(&home));
    assert!(wait_open(&daemon));
    let credentials = super::auth::credentials_for(&daemon, "agy", "0");
    let mut envelope = pre_tool_use(&daemon, &credentials.external_id);
    envelope["source"] = json!("agy");
    envelope["hook_type"] = json!("PreInvocation");
    envelope["input_data"] = json!({
        "conversationId": credentials.external_id,
        "workspacePaths": [daemon.home().join("project")],
        "machine_id": machine_id(&home),
        "prompt": "Inspect the fixture context",
        "executionNum": 1,
        "invocationNum": 0,
    });
    let post = |id: &str, hook: &Value| {
        let (status, response) = post_hook_for_session(&daemon, id, hook, Some(&credentials))
            .expect("the native AGY hook answered");
        assert_eq!(status, 200, "{} {response}", hook["hook_type"]);
        response
    };
    let first = (invocation > 0).then(|| {
        let id = envelope_id(now_ms());
        let response = post(&id, &envelope);
        (id, response)
    });
    let seed = seed_command(&daemon, &["message", &credentials.session_id]);
    let message = seed["message_id"].as_str().expect("message id");
    let assert_preliminary_delivery = |id: &str, event: &str, response: &Value| {
        assert!(!response.to_string().contains(message), "{event}");
        let state = seed_command(&daemon, &["receipt-state", &credentials.session_id, id]);
        assert!(state["staged_payload"]["pending_message_ids"].is_null());
        assert!(delivered_at(&daemon, message).is_null());
        if let Some(receipt) = response.get(RECEIPT_FIELD).filter(|value| !value.is_null()) {
            acknowledge(&home, id, receipt);
            assert!(
                wait_until(WAIT, || {
                    seed_command(&daemon, &["receipt-state", &credentials.session_id, id])["state"]
                        == "acknowledged"
                }),
                "{event}: the preliminary receipt was acknowledged"
            );
            assert!(delivered_at(&daemon, message).is_null(), "{event}");
        }
    };
    if let Some((id, response)) = first {
        assert_preliminary_delivery(&id, "initial PreInvocation", &response);
        for event in ["PostInvocation", "PreToolUse", "PostToolUse"] {
            let mut other = envelope.clone();
            other["hook_type"] = json!(event);
            other["input_data"]["toolCall"] = json!({
                "name": "view_file", "args": {"file_path": "README.md"},
            });
            let id = envelope_id(now_ms());
            let response = post(&id, &other);
            assert_preliminary_delivery(&id, event, &response);
        }
    }
    envelope["input_data"]["invocationNum"] = json!(invocation);
    let id = envelope_id(now_ms());
    enqueue(&home, &id, &envelope);
    let response = post(&id, &envelope);
    let mail_count = response["injectSteps"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|step| step["ephemeralMessage"].as_str())
        .map(|text| text.matches(message).count())
        .sum::<usize>();
    assert_eq!(mail_count, 1, "invocation {invocation}: {response}");
    assert!(response.to_string().contains(CONTENT));
    let receipt = &response[RECEIPT_FIELD];
    assert_eq!(receipt["original_envelope_id"], id);
    assert!(delivered_at(&daemon, message).is_null());
    acknowledge(&home, &id, receipt);
    assert!(wait_until(WAIT, || !delivered_at(&daemon, message).is_null()));
    let marked = delivered_at(&daemon, message);
    envelope["input_data"]["invocationNum"] = json!(invocation + 1);
    let next = post(&envelope_id(now_ms()), &envelope);
    assert!(!next.to_string().contains(message), "{next}");
    let after_next_call = delivered_at(&daemon, message);
    let report = daemon.teardown().expect("teardown");
    assert!(!report.processes_alive_at_drop);
    Some((marked, after_next_call))
}

#[test]
fn native_mail_overlap_keeps_the_older_receipt_and_preserves_the_regular_receipt() {
    let Some(_url) = test_hub() else { return };
    let daemon = start(Case::default());
    let home = home_of(&daemon);
    if !super::auth::native_hooks(&home) {
        return;
    }
    assert!(wait_open(&daemon));
    let credentials = super::auth::credentials(&daemon);
    let session = &credentials.session_id;
    let seed = seed_command(&daemon, &["message", session]);
    let message = seed["message_id"].as_str().expect("message id");
    let older = envelope_id(now_ms());
    let older_receipt = seed_command(&daemon, &["old-receipt", session, &older, message]);
    let newer = envelope_id(now_ms());
    let regular_receipt = seed_command(&daemon, &["old-receipt", session, &newer]);
    let envelope = pre_tool_use(&daemon, &credentials.external_id);
    let first = envelope_id(now_ms());
    let (status, response) = post_hook_for_session(&daemon, &first, &envelope, Some(&credentials))
        .expect("the Open hook answered");
    assert_eq!(status, 200);
    assert!(!response.to_string().contains(message));
    assert_eq!(
        response[RECEIPT_FIELD],
        json!({
            "receipt_id": regular_receipt["receipt_id"],
            "original_envelope_id": newer,
            "delivery_generation": 2,
        })
    );
    let regular = seed_command(&daemon, &["receipt-state", session, &first]);
    assert_eq!(regular["staged_payload"]["session_id"], session.as_str());
    assert!(regular["staged_payload"]["pending_message_ids"].is_null());
    let old = seed_command(&daemon, &["receipt-state", session, &older]);
    assert_eq!(old["state"], "prepared");
    assert_eq!(
        old["staged_payload"]["pending_message_ids"],
        json!([message])
    );
    assert!(delivered_at(&daemon, message).is_null());

    let second = envelope_id(now_ms());
    enqueue(&home, &second, &envelope);
    let (status, response) = post_hook_for_session(&daemon, &second, &envelope, Some(&credentials))
        .expect("the next Open hook answered");
    assert_eq!(status, 200);
    assert_eq!(response.to_string().matches(message).count(), 1);
    let receipt = &response[RECEIPT_FIELD];
    assert_eq!(receipt["receipt_id"], older_receipt["receipt_id"]);
    assert_eq!(receipt["original_envelope_id"], older);
    let inbox_dir = inbox(&home);
    let ack_path = inbox_dir.join(format!("{second}.json"));
    let claim_suffix = format!(".{second}.json");
    let ack_consumed = || {
        if ack_path.exists() {
            return false;
        }
        // The drain moves an ACK into a private claim before settling it.
        let claims = std::fs::read_dir(inbox_dir.join(".drain-claims"))
            .expect("the Native drain created its claims directory");
        !claims.into_iter().any(|entry| {
            entry
                .expect("read the drain claim")
                .file_name()
                .to_string_lossy()
                .ends_with(&claim_suffix)
        }) && !ack_path.exists()
    };
    acknowledge(&home, &second, receipt);
    assert!(wait_until(WAIT, || !delivered_at(&daemon, message).is_null()));
    assert!(wait_until(WAIT, ack_consumed));
    let delivered = delivered_at(&daemon, message);
    acknowledge(&home, &second, receipt);
    assert!(wait_until(WAIT, ack_consumed));
    assert_eq!(delivered_at(&daemon, message), delivered);
    let next = envelope_id(now_ms());
    let (status, response) = post_hook_for_session(&daemon, &next, &envelope, Some(&credentials))
        .expect("the hook following the successful retry answered");
    assert_eq!(status, 200);
    assert!(
        !response.to_string().contains(message),
        "repeated mailbox delivery: {response}"
    );
    assert_eq!(delivered_at(&daemon, message), delivered);
    let report = daemon.teardown().expect("teardown");
    assert!(!report.processes_alive_at_drop);
}

/// An acknowledgement written while the replacement's gate is shut stays in the inbox; after the
/// open the first receipted hook's sweep consumes it and marks the message.
#[test]
fn a_receipt_acknowledged_while_gated_is_consumed_after_the_open() {
    let Some(_url) = test_hub() else { return };
    let daemon = start(Case {
        directives: json!({
            "drop_listener": true,
            "hold": {"step": SESSION_STEP, "boots": [2]},
        }),
        ..Case::default()
    });
    let home = home_of(&daemon);
    assert!(wait_open(&daemon), "the first generation opened");
    let credential = super::auth::credentials(&daemon);
    let external = &credential.external_id;
    let session = &credential.session_id;
    let seeded = seed_command(&daemon, &["message", session]);
    let message = seeded["message_id"].as_str().expect("the message id");
    let id = envelope_id(now_ms());
    let envelope = pre_tool_use(&daemon, external);
    enqueue(&home, &id, &envelope);
    let answer = post_hook_for_session(&daemon, &id, &envelope, Some(&credential));
    let receipt = answer
        .as_ref()
        .map(|(_, body)| body[RECEIPT_FIELD].clone())
        .filter(|receipt| !receipt.is_null())
        .unwrap_or_else(|| panic!("the hook won a receipt: {answer:?}"));
    let Some((200, body)) = answer else {
        panic!("the first Open hook succeeded: {answer:?}");
    };
    let context = body["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .expect("the hook carried the seeded message");
    assert!(context.contains(CONTENT) && context.contains(message));
    assert_eq!(receipt["original_envelope_id"], id);
    let prepared = seed_command(&daemon, &["receipt-state", session, &id]);
    assert_eq!(prepared["session_id"], session.as_str());
    assert_eq!(prepared["state"], "prepared");
    assert_eq!(
        prepared["delivery_generation"],
        receipt["delivery_generation"]
    );
    assert_eq!(
        prepared["staged_payload"]["pending_message_ids"],
        json!([message])
    );
    std::fs::write(home.join(DROP_LISTENER), "").expect("ask the worker to end its listener");
    assert!(
        wait_until(WAIT, || held(&home, 2, SESSION_STEP).exists()),
        "the replacement reached its held session reconciliation"
    );
    acknowledge(&home, &id, &receipt);
    let ack = inbox(&home).join(format!("{id}.json"));
    let state = admission_state(&daemon);
    let still_gated = gated(&post(&daemon, "/api/service-lifecycle/probe", &json!({})));
    let fresh_id = envelope_id(now_ms());
    let refused = post_hook_for_session(&daemon, &fresh_id, &envelope, Some(&credential));
    assert!(
        gated(&refused),
        "the shut gate refused the fresh unmarked hook"
    );
    let (_, refusal) = refused.expect("the gated hook answered");
    assert!(refusal[RECEIPT_FIELD].is_null());
    // A negative window: while the gate is shut neither the hook route's sweep nor the periodic
    // drain, which starts at the open, can consume the acknowledgement, so a few seconds show
    // that nothing else does.
    let waiting = !wait_until(std::time::Duration::from_secs(5), || !ack.exists());
    let unmarked = delivered_at(&daemon, message);
    release(&home, 2, SESSION_STEP);
    assert_eq!(
        state.as_deref(),
        Some("sealed"),
        "the held replacement was sealed when the acknowledgement was written"
    );
    assert!(
        still_gated,
        "the replacement's gate is shut while held: {state:?}"
    );
    assert!(
        waiting,
        "the acknowledgement waits in the inbox while gated"
    );
    assert!(
        unmarked.is_null(),
        "nothing marks the message while gated: {unmarked}"
    );
    assert!(wait_open(&daemon), "the replacement opened");
    if super::auth::native_hooks(&home) {
        assert!(
            wait_until(WAIT, || !ack.exists()
                && !delivered_at(&daemon, message).is_null()),
            "the Open generation consumed the waiting acknowledgement"
        );
    }
    assert_back_after_open(
        &daemon,
        external,
        session,
        message,
        &receipt,
        Some(&credential),
    );
    let marked = wait_until(WAIT, || !delivered_at(&daemon, message).is_null());
    assert!(
        marked,
        "the first hook after the open consumed the acknowledgement"
    );
    assert!(!ack.exists(), "the acknowledgement left the inbox");
    let acknowledged = seed_command(&daemon, &["receipt-state", session, &id]);
    assert_eq!(acknowledged["state"], "acknowledged");
    assert_eq!(
        acknowledged["delivery_generation"],
        receipt["delivery_generation"]
    );
    let report = daemon.teardown().expect("teardown");
    assert!(!report.processes_alive_at_drop);
}

/// Starts a daemon whose gate refuses the live hook `envelope` builds while the barrier's drain is
/// held, then lets the generation open. Returns the daemon and the hook's envelope id.
fn open_after_refusing(envelope: impl FnOnce(&FullDaemon) -> Value) -> (FullDaemon, String) {
    let daemon = start(Case {
        directives: json!({"hold": {"step": DRAIN}}),
        hooks_backend: Some(RouteBackend::Proxy),
        ..Case::default()
    });
    let home = home_of(&daemon);
    assert!(
        wait_until(WAIT, || held(&home, 1, DRAIN).exists()),
        "the generation reached its held barrier drain"
    );
    let id = envelope_id(now_ms());
    let envelope = envelope(&daemon);
    enqueue(&home, &id, &envelope);
    let refused = post_hook(&daemon, &id, &envelope);
    release(&home, 1, DRAIN);
    assert!(
        gated(&refused),
        "the live hook got the gate's 503: {refused:?}"
    );
    assert!(wait_open(&daemon), "the generation opened");
    (daemon, id)
}

/// A refused tool decision is stale once its host has stopped waiting, so the drain after the open
/// discards it: it leaves the inbox without being dispatched or quarantined.
#[test]
fn a_tool_decision_refused_at_ingress_after_bind_is_discarded_after_the_open() {
    let Some(_url) = test_hub() else { return };
    let (daemon, id) =
        open_after_refusing(|daemon| pre_tool_use(daemon, "service-refused-decision"));
    let home = home_of(&daemon);
    let file = format!("{id}.json");
    assert!(
        wait_until(WAIT, || !inbox(&home).join(&file).exists()),
        "the refused tool decision left the inbox after the open"
    );
    let gone = u64::try_from(now_ms()).expect("the clock fits u64");
    assert!(
        a_drain_pass_after(&home, gone),
        "a periodic drain pass ran after the discard"
    );
    assert!(
        !inbox(&home).join("quarantine").join(&file).exists(),
        "the refused tool decision was not quarantined"
    );
    assert!(
        dispatches_of(&home, &id).is_empty(),
        "the refused tool decision was never dispatched"
    );
    let report = daemon.teardown().expect("teardown");
    assert!(!report.processes_alive_at_drop);
}

/// A live hook the gate refuses after bind stays in the inbox, is left alone by the barrier's
/// drain, and is dispatched exactly once after the open.
#[test]
fn a_hook_refused_at_ingress_after_bind_is_dispatched_once_after_the_open() {
    let Some(_url) = test_hub() else { return };
    let (daemon, id) = open_after_refusing(|daemon| notification(&home_of(daemon)));
    let home = home_of(&daemon);
    let dispatched = wait_until(WAIT, || !dispatches_of(&home, &id).is_empty());
    assert!(dispatched, "the refused hook was dispatched after the open");
    let first = first_dispatch_ms(&home, &id);
    assert!(
        a_drain_pass_after(&home, first),
        "a periodic drain pass ran after the dispatch"
    );
    assert_eq!(
        dispatches_of(&home, &id).len(),
        1,
        "the refused hook was dispatched exactly once, a later drain pass replaying nothing"
    );
    let report = daemon.teardown().expect("teardown");
    assert!(!report.processes_alive_at_drop);
}

/// A live wake to a session with no live channel reports `no_live_wake_channel` and leaves the
/// message for the session's next hook, whose receipt marks it delivered.
#[test]
fn a_wake_with_no_live_channel_waits_for_the_next_hook_and_its_receipt() {
    let Some(_url) = test_hub() else { return };
    let daemon = start(Case::default());
    let home = home_of(&daemon);
    assert!(wait_open(&daemon), "the generation opened");
    let credential = super::auth::native_hooks(&home)
        .then(|| super::auth::credentials_for(&daemon, "claude", "1"));
    let external = credential
        .as_ref()
        .map_or_else(provider_session_id, |value| value.external_id.clone());
    // A spawned agent's session: past the top-level no-terminal refusal to the SDK branch.
    let session = credential.as_ref().map_or_else(
        || {
            seed_command(&daemon, &["session", &external, "1"])["session_id"]
                .as_str()
                .expect("the session id")
                .to_owned()
        },
        |value| value.session_id.clone(),
    );
    // The operator's own terminal sends: a seat with no definition admits only that sender.
    let operator = seed_command(&daemon, &["session", &provider_session_id()])["session_id"]
        .as_str()
        .expect("the operator session id")
        .to_owned();
    let sent = post(
        &daemon,
        SEND_MESSAGE,
        &json!({
            "target": "session",
            "target_id": session,
            "from_session": operator,
            "content": "service lifecycle probe",
            "wake": true,
        }),
    );
    let woken = wait_until(WAIT, || {
        json_lines(&home, WAKES)
            .iter()
            .any(|wake| wake["session_id"] == json!(session))
    });
    let wakes = json_lines(&home, WAKES);
    assert!(woken, "the send attempted a live wake: {sent:?}");
    assert!(
        wakes.iter().any(|wake| wake["session_id"] == json!(session)
            && wake["delivered"] == json!(false)
            && wake["error_code"] == json!("no_live_wake_channel")
            && wake["error_message"]
                == json!("No live wake channel is available for this session")),
        "the wake found no live channel on the SDK branch: {wakes:?}"
    );
    let sdk = json_lines(&home, SDK_WAKES);
    assert!(
        sdk.iter()
            .any(|wake| wake["session_id"] == json!(session) && wake["routed"] == json!(false)),
        "the wake tried the SDK resume route and found none: {sdk:?}"
    );
    let (answer, receipt) = deliver_for_session(&daemon, &external, credential.as_ref());
    assert!(
        receipt.is_some(),
        "the next hook delivered the message with a receipt: {answer:?}"
    );
    deliver_for_session(&daemon, &external, credential.as_ref());
    if credential.is_some() {
        assert!(wait_until(WAIT, || !seed_command(
            &daemon,
            &["latest-message", &session]
        )["delivered_at"]
            .is_null()));
    }
    let latest = seed_command(&daemon, &["latest-message", &session]);
    assert!(
        !latest["delivered_at"].is_null(),
        "the receipt marked the woken message delivered: {latest}"
    );
    let report = daemon.teardown().expect("teardown");
    assert!(!report.processes_alive_at_drop);
}

/// The records of `name` for `session`.
fn records_for(home: &Path, name: &str, session: &str) -> Vec<Value> {
    json_lines(home, name)
        .into_iter()
        .filter(|record| record["session_id"] == json!(session))
        .collect()
}

/// A live wake to a session whose managed terminal is a live pane on the worker's terminal host
/// reaches the pane through the host once and records `live_wake_sent_at`; a second wake inside
/// the debounce sends nothing and leaves the recorded time unchanged.
#[test]
fn a_wake_reaches_a_managed_terminal_once_and_records_its_live_wake() {
    let Some(_url) = test_hub() else { return };
    let daemon = start(Case {
        seed_commands: vec![vec!["pane-session", PANE_SESSION]],
        ..Case::default()
    });
    let home = home_of(&daemon);
    assert!(wait_open(&daemon), "the generation opened");
    let opened = wait_until(WAIT, || {
        json_lines(&home, PANES)
            .iter()
            .any(|pane| pane["opened"] == json!(true) && pane["state"] == json!("live"))
    });
    let panes = json_lines(&home, PANES);
    assert!(
        opened,
        "the worker opened a live pane on its terminal host: {panes:?}"
    );
    let session = panes
        .iter()
        .find_map(|pane| pane["session_id"].as_str())
        .expect("the pane's session")
        .to_owned();
    let operator = seed_command(&daemon, &["session", &provider_session_id()])["session_id"]
        .as_str()
        .expect("the operator session id")
        .to_owned();
    let wake = || {
        post(
            &daemon,
            SEND_MESSAGE,
            &json!({
                "target": "session",
                "target_id": session,
                "from_session": operator,
                "content": CONTENT,
                "wake": true,
            }),
        )
    };
    let live_wake = || seed_command(&daemon, &["live-wake", &session])["live_wake_sent_at"].clone();
    let first = wake();
    let sent = wait_until(WAIT, || {
        !records_for(&home, TERMINAL_WAKES, &session).is_empty()
    });
    assert!(sent, "the wake was sent to the managed terminal: {first:?}");
    let terminal = records_for(&home, TERMINAL_WAKES, &session);
    assert!(
        terminal.iter().all(|wake| wake["delivered"] == json!(true)),
        "the terminal wake was delivered: {terminal:?}"
    );
    let recorded = wait_until(WAIT, || !live_wake().is_null());
    assert!(recorded, "the delivered wake recorded live_wake_sent_at");
    let stamp = live_wake();
    let second = wake();
    let attempted = wait_until(WAIT, || records_for(&home, WAKES, &session).len() >= 2);
    let wakes = records_for(&home, WAKES, &session);
    assert!(
        attempted,
        "the second send attempted a live wake: {second:?}"
    );
    assert_eq!(
        wakes[1]["skipped"],
        json!("debounced"),
        "the second wake inside the debounce was skipped: {wakes:?}"
    );
    assert_eq!(
        records_for(&home, TERMINAL_WAKES, &session).len(),
        1,
        "the managed terminal was sent one wake"
    );
    assert_eq!(live_wake(), stamp, "live_wake_sent_at was recorded once");
    let report = daemon.teardown().expect("teardown");
    assert!(!report.processes_alive_at_drop);
}

/// A Notification envelope, the shape a restart's residue takes.
pub(super) fn notification(home: &Path) -> Value {
    json!({
        "schema_version": 1,
        "enqueued_at": "2026-11-28T00:00:00Z",
        "critical": false,
        "response_capability": "hook-response.v1",
        "hook_type": "Notification",
        "source": "claude",
        "input_data": {"machine_id": machine_id(home), "message": "service lifecycle probe"},
        "headers": {},
    })
}

/// The respawn horizon: of two envelopes, the one stamped before the replacement's bind is
/// drained by its barrier before the open, and the one stamped after is left for the open and
/// dispatched exactly once then.
#[test]
fn the_replacement_barrier_drains_only_envelopes_from_before_its_bind() {
    let Some(_url) = test_hub() else { return };
    let daemon = start(Case {
        directives: json!({
            "fail_entry": "coordination_waits",
            "hold": [
                {"step": DRAIN, "boots": [2]},
                {"step": CLASSIFICATION, "boots": [2]},
            ],
        }),
        hooks_backend: Some(RouteBackend::Proxy),
        ..Case::default()
    });
    let home = home_of(&daemon);
    let before = envelope_id(now_ms());
    enqueue(&home, &before, &notification(&home));
    assert!(
        wait_until(WAIT, || held(&home, 2, DRAIN).exists()),
        "the replacement reached its held barrier drain"
    );
    let after = envelope_id(now_ms());
    enqueue(&home, &after, &notification(&home));
    release(&home, 2, DRAIN);
    assert!(
        wait_until(WAIT, || held(&home, 2, CLASSIFICATION).exists()),
        "the replacement's drain ended and its classification is held"
    );
    let drained_before = dispatches_of(&home, &before);
    let drained_after = dispatches_of(&home, &after);
    let state = admission_state(&daemon);
    release(&home, 2, CLASSIFICATION);
    assert_eq!(
        state.as_deref(),
        Some("pending"),
        "the barrier ran before the open"
    );
    assert_eq!(
        drained_before.len(),
        1,
        "the barrier drained the envelope from before the bind once: {drained_before:?}"
    );
    assert!(
        drained_after.is_empty(),
        "the barrier left the envelope from after the bind: {drained_after:?}"
    );
    assert!(wait_open(&daemon), "the replacement opened");
    let dispatched = wait_until(WAIT, || !dispatches_of(&home, &after).is_empty());
    assert!(
        dispatched,
        "the later envelope was dispatched after the open"
    );
    let first = first_dispatch_ms(&home, &after);
    assert!(
        a_drain_pass_after(&home, first),
        "a periodic drain pass ran after the dispatch"
    );
    assert_eq!(
        dispatches_of(&home, &after).len(),
        1,
        "dispatched exactly once"
    );
    assert_eq!(
        dispatches_of(&home, &before).len(),
        1,
        "never dispatched again"
    );
    let report = daemon.teardown().expect("teardown");
    assert!(!report.processes_alive_at_drop);
}

pub(super) const CHANNEL_TYPE: &str = "service_lifecycle_synthetic";
pub(super) const CHANNEL: &str = "service-lifecycle-inbound";
pub(super) const FETCHES: &str = "service-inbound-fetches.jsonl";
pub(super) const INBOUND_EVENTS: &str = "service-inbound-events.jsonl";
pub(super) const INBOUND_OPEN: &str = "communications_inbound_open";
pub(super) const RECEIVED: &str = "comms.message_received";

/// Inbound communications wait for the open: the polling adapter fetches nothing and nothing is
/// stored or fanned out while the barrier is held or in a generation sealed incomplete; the
/// replacement fetches only once its inbound open has begun, and the one message it returns is
/// stored once, and its one event fanned out once, through a later poll.
#[test]
fn inbound_polling_waits_for_the_open_and_stores_one_message() {
    let Some(_url) = test_hub() else { return };
    let daemon = start(Case {
        directives: json!({
            "inbound": {"channel_type": CHANNEL_TYPE},
            "hold": {"step": DRAIN},
        }),
        park: json!({"step": CLASSIFICATION, "action": "raise", "once": true}),
        seed_commands: vec![vec!["channel", CHANNEL_TYPE, CHANNEL]],
        hooks_backend: Some(RouteBackend::Proxy),
        ..Case::default()
    });
    let home = home_of(&daemon);
    let stored = |daemon: &FullDaemon| {
        seed_command(daemon, &["inbound-state", CHANNEL])["stored"]
            .as_u64()
            .unwrap_or(0)
    };
    let received = |home: &Path| {
        json_lines(home, INBOUND_EVENTS)
            .into_iter()
            .filter(|event| event["event"] == json!(RECEIVED))
            .count()
    };
    assert!(
        wait_until(WAIT, || held(&home, 1, DRAIN).exists()),
        "the generation reached its held barrier drain"
    );
    // A negative window: a started poller polls at once, so a fetch the held barrier failed to
    // stop would be recorded within these seconds.
    let fetched_while_held = wait_until(std::time::Duration::from_secs(5), || {
        !json_lines(&home, FETCHES).is_empty()
    });
    let while_held = json_lines(&home, FETCHES);
    let stored_while_held = stored(&daemon);
    let received_while_held = received(&home);
    release(&home, 1, DRAIN);
    assert!(
        !fetched_while_held
            && while_held.is_empty()
            && stored_while_held == 0
            && received_while_held == 0,
        "nothing was fetched, stored or fanned out while the barrier was held: \
         {while_held:?}, {stored_while_held} stored, {received_while_held} event(s)"
    );
    let first = json_lines(&home, super::BOOTS)
        .first()
        .map(|boot| boot["pid"].clone())
        .unwrap_or_default();
    assert!(
        wait_until(WAIT, || boots(&home) >= 2),
        "the incomplete generation was replaced"
    );
    assert!(wait_open(&daemon), "the replacement opened");
    let replacement = json_lines(&home, super::BOOTS)
        .get(1)
        .map(|boot| boot["pid"].clone())
        .unwrap_or_default();
    let fetched = wait_until(WAIT, || !json_lines(&home, FETCHES).is_empty());
    assert!(fetched, "the replacement's adapter fetched after the open");
    let opened_at = op_records(&home, INBOUND_OPEN)
        .iter()
        .filter(|record| record["pid"] == replacement)
        .find_map(|record| record["started_ms"].as_u64());
    let fetches = json_lines(&home, FETCHES);
    assert!(
        fetches.iter().all(|fetch| fetch["pid"] != first),
        "the generation sealed incomplete never fetched: {fetches:?}"
    );
    assert!(
        opened_at.is_some_and(|opened| fetches
            .iter()
            .all(|fetch| { fetch["ms"].as_u64().is_some_and(|ms| ms >= opened) })),
        "every fetch came once the replacement's inbound open had begun at {opened_at:?}: \
         {fetches:?}"
    );
    assert!(
        wait_until(WAIT, || stored(&daemon) >= 1),
        "the fetched message is stored"
    );
    // Settle on a later poll, so a duplicate the next fetch would store is counted.
    let polled_again = wait_until(WAIT, || json_lines(&home, FETCHES).len() > fetches.len());
    assert!(polled_again, "the adapter polled again after the store");
    assert_eq!(stored(&daemon), 1, "the one fetched message is stored once");
    assert_eq!(
        received(&home),
        1,
        "the stored message's event is fanned out once: {:?}",
        json_lines(&home, INBOUND_EVENTS)
    );
    let report = daemon.teardown().expect("teardown");
    assert!(!report.processes_alive_at_drop);
}
