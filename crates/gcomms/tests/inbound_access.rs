//! Inbound access vectors. `fixtures/inbound_access.json` holds channel settings and messages
//! with what the Python functions in `src/gobby/communications/` (`telegram_access.py`,
//! `group_policy.py`, `inbound_mode.py`, `operator_routing.py`) decided for them.

use std::path::Path;

use gobby_comms::adapter::{
    AdapterCall, AdapterError, ChannelAdapter, FetchedAttachment, InboundAttachment,
    InboundDelivery, InboundMessage, OutboundAttachment, OutboundMessage, PlatformIdentity,
    SecretLookup,
};
use gobby_comms::inbound_access::{
    allowed_senders, channel_for_adapter, evaluate_group_message, is_deliberate_start,
    is_operator_dm, is_telegram_dm, should_poll, telegram_dm_sender,
};
use gobby_comms::model::ChannelConfig;
use serde_json::{Map, Value, json};
use uuid::Uuid;

/// An adapter that only says how it receives messages.
struct Modes {
    webhooks: bool,
    polling: bool,
}

impl ChannelAdapter for Modes {
    fn supports_webhooks(&self) -> bool {
        self.webhooks
    }

    fn supports_polling(&self) -> bool {
        self.polling
    }

    fn connect<'a>(
        &'a self,
        _channel: &'a ChannelConfig,
        _secrets: &'a dyn SecretLookup,
    ) -> AdapterCall<'a, ()> {
        Box::pin(async { Err(AdapterError::Unsupported) })
    }

    fn disconnect(&self) -> AdapterCall<'_, ()> {
        Box::pin(async { Err(AdapterError::Unsupported) })
    }

    fn inbound<'a>(
        &'a self,
        _delivery: InboundDelivery<'a>,
    ) -> AdapterCall<'a, Vec<InboundMessage>> {
        Box::pin(async { Err(AdapterError::Unsupported) })
    }

    fn acknowledge<'a>(&'a self, _stored: &'a [InboundMessage]) -> AdapterCall<'a, ()> {
        Box::pin(async { Err(AdapterError::Unsupported) })
    }

    fn outbound<'a>(&'a self, _message: &'a OutboundMessage) -> AdapterCall<'a, Option<String>> {
        Box::pin(async { Err(AdapterError::Unsupported) })
    }

    fn send_attachment<'a>(
        &'a self,
        _message: &'a OutboundMessage,
        _attachment: &'a OutboundAttachment,
        _bytes: &'a [u8],
    ) -> AdapterCall<'a, Option<String>> {
        Box::pin(async { Err(AdapterError::Unsupported) })
    }

    fn fetch_attachment<'a>(
        &'a self,
        _attachment: &'a InboundAttachment,
        _into: &'a Path,
        _max_bytes: u64,
    ) -> AdapterCall<'a, FetchedAttachment> {
        Box::pin(async { Err(AdapterError::Unsupported) })
    }
}

fn object(value: &Value) -> Map<String, Value> {
    value.as_object().expect("a JSON object").clone()
}

fn channel(case: &Value) -> ChannelConfig {
    ChannelConfig {
        id: Uuid::nil(),
        channel_type: case["channel_type"].as_str().expect("a type").to_owned(),
        name: "c".to_owned(),
        enabled: true,
        config_json: object(&case["config"]),
        webhook_secret: None,
    }
}

fn message(case: &Value) -> InboundMessage {
    InboundMessage {
        content: "hi".to_owned(),
        content_type: "text".to_owned(),
        platform_message_id: None,
        platform_thread_id: None,
        platform_destination: "d".to_owned(),
        sender: case["sender"].as_str().map(|id| PlatformIdentity {
            platform_user_id: id.to_owned(),
            display_name: None,
        }),
        attachments: Vec::new(),
        metadata: object(&case["metadata"]),
    }
}

/// How many cases a fixture group holds, and the names of those the port gets wrong.
fn compare(group: &str, port: impl Fn(&Value) -> Value) -> (usize, Vec<String>) {
    let fixture: Value =
        serde_json::from_str(include_str!("fixtures/inbound_access.json")).expect("JSON");
    let cases = fixture[group].as_array().expect("a fixture group");
    let differing = cases
        .iter()
        .filter(|case| port(case) != case["expected"])
        .map(|case| case["name"].to_string())
        .collect();
    (cases.len(), differing)
}

fn decision(case: &Value) -> Value {
    let decision = evaluate_group_message(&object(&case["config"]), &message(case));
    json!({
        "sender_id": decision.sender_id,
        "conversation_id": decision.conversation_id,
        "is_group": decision.is_group,
        "group_config": decision.group_config,
        "authorized": decision.authorized,
        "should_respond": decision.should_respond,
        "reason": decision.reason,
    })
}

#[test]
fn direct_messages_name_their_sender_and_the_operator() {
    let port = |case: &Value| {
        let (channel, message) = (channel(case), message(case));
        json!({
            "dm": is_telegram_dm(&channel, &message),
            "sender": telegram_dm_sender(&channel, &message),
            "operator": is_operator_dm(&channel, &message),
        })
    };
    assert_eq!(compare("direct", port), (54, vec![]));
}

#[test]
fn allow_lists_hold_text_and_whole_numbers() {
    let port = |case: &Value| json!(allowed_senders(&object(&case["config"])));
    assert_eq!(compare("allowed", port), (11, vec![]));
}

/// Python reads these IDs. The port cannot: beyond 64 bits a JSON number becomes a float.
#[test]
fn numbers_beyond_64_bits_name_nobody() {
    for id in ["18446744073709551616", "-9223372036854775809"] {
        let case: Value = serde_json::from_str(&format!(
            r#"{{
                "config": {{"groups": {{"*": {{}}}}, "allow_from": ["*", 7, {id}]}},
                "metadata": {{"is_group": true, "external_user_id": {id}, "chat_id": {id}}},
                "sender": "7"
            }}"#
        ))
        .expect("JSON");
        assert_eq!(
            json!(allowed_senders(&object(&case["config"]))),
            json!(["*", "7"])
        );
        let refused = json!({
            "sender_id": null,
            "conversation_id": null,
            "is_group": true,
            "group_config": {},
            "authorized": false,
            "should_respond": false,
            "reason": "sender_not_allowlisted",
        });
        assert_eq!(decision(&case), refused);
    }
}

#[test]
fn only_a_bare_start_command_enrolls() {
    let port = |case: &Value| json!(is_deliberate_start(case["text"].as_str().expect("text")));
    assert_eq!(compare("start", port), (24, vec![]));
}

#[test]
fn adapters_poll_unless_a_webhook_can_reach_them() {
    let port = |case: &Value| {
        let adapter = Modes {
            webhooks: case["webhooks"] == true,
            polling: case["polling"] == true,
        };
        let url = case["url"].as_str().expect("a URL");
        let channel = channel(case);
        let seen = channel_for_adapter(&channel, &adapter, url);
        json!({"poll": should_poll(&adapter, url), "config": seen.config_json})
    };
    assert_eq!(compare("mode", port), (72, vec![]));
}

#[test]
fn group_messages_are_told_from_direct_ones() {
    assert_eq!(compare("kind", decision), (31, vec![]));
}

#[test]
fn group_decisions_name_the_sender_and_conversation() {
    assert_eq!(compare("ids", decision), (43, vec![]));
}

#[test]
fn group_policy_refuses_unlisted_groups() {
    assert_eq!(compare("policy", decision), (96, vec![]));
}

#[test]
fn a_groups_settings_override_the_channels() {
    assert_eq!(compare("layers", decision), (50, vec![]));
}

#[test]
fn unmentioned_group_messages_do_not_wake_the_responder() {
    assert_eq!(compare("mentions", decision), (18, vec![]));
}
