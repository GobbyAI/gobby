//! Slack Events API parity with the Python decoder and the native metadata contract.

use gobby_comms::adapter::{
    AdapterError, ChannelAdapter, InboundDelivery, InboundMessage, SecretLookup,
};
use gobby_comms::inbound_access::evaluate_group_message;
use gobby_comms::model::ChannelConfig;
use gobby_comms::slack::SlackAdapter;
use serde_json::{Map, Value, json};
use uuid::Uuid;

#[path = "common/fake_http.rs"]
mod fake_http;

use fake_http::{FakeHttp, Reply};

struct Secrets;

impl SecretLookup for Secrets {
    fn resolve(&self, name: &str) -> Option<String> {
        (name == "fixture-ref").then(|| "fixture-slack-bearer".to_owned())
    }
}

fn fixture() -> Value {
    serde_json::from_str(include_str!("fixtures/slack_inbound.json")).expect("Python fixture")
}

async fn push(adapter: &SlackAdapter, body: &[u8]) -> Result<Vec<InboundMessage>, AdapterError> {
    adapter
        .inbound(InboundDelivery::Pushed {
            payload: body,
            headers: &[],
        })
        .await
}

async fn decode(
    adapter: &SlackAdapter,
    payload: &Value,
) -> Result<Vec<InboundMessage>, AdapterError> {
    push(
        adapter,
        &serde_json::to_vec(payload).expect("serialize synthetic event"),
    )
    .await
}

fn only_message(rows: &[InboundMessage]) -> &InboundMessage {
    let [row] = rows else {
        panic!("expected one Slack row, got {}", rows.len())
    };
    row
}

fn assert_python_fields(row: &InboundMessage, expected: &Value) {
    let sender = row.sender.as_ref().expect("Slack actor");
    assert_eq!(json!(row.content_type), expected["content_type"]);
    assert_eq!(json!(row.content), expected["content"]);
    assert_eq!(json!(row.platform_message_id), expected["message_id"]);
    assert_eq!(json!(row.platform_thread_id), expected["thread_id"]);
    assert_eq!(json!(sender.platform_user_id), expected["identity_id"]);
    assert_eq!(
        json!(sender.display_name),
        expected["metadata"]["external_username"]
    );
    assert_eq!(
        json!(row.platform_destination),
        expected["metadata"]["platform_channel_id"]
    );
    assert!(row.attachments.is_empty());
}

#[tokio::test]
async fn decodes_slack_challenge() {
    let fixture = fixture();
    let adapter = SlackAdapter::new();
    for name in ["challenge", "missing_challenge"] {
        let case = &fixture[name];
        let rows = decode(&adapter, &case["payload"])
            .await
            .expect("decode Slack challenge");
        let row = only_message(&rows);
        assert_eq!(row.content_type, "url_verification");
        assert_eq!(json!(row.content), case["python"][0]["content"]);
        assert!(row.platform_destination.is_empty());
        assert!(row.sender.is_none());
        assert!(row.platform_message_id.is_none());
        assert!(row.platform_thread_id.is_none());
        assert!(row.attachments.is_empty());
        assert!(row.metadata.is_empty());
    }
}

#[tokio::test]
async fn normalizes_slack_message_and_thread() {
    let fixture = fixture();
    let adapter = SlackAdapter::new();
    for name in ["plain", "threaded", "user_name_fallback"] {
        let case = &fixture[name];
        let rows = decode(&adapter, &case["payload"])
            .await
            .expect("decode Slack message");
        let row = only_message(&rows);
        let expected = &case["python"][0];
        assert_python_fields(row, expected);
        for key in [
            "type",
            "text",
            "user",
            "channel",
            "ts",
            "platform_channel_id",
            "external_username",
        ] {
            assert_eq!(
                row.metadata.get(key),
                expected["metadata"].get(key),
                "{name}: {key}"
            );
        }
        assert_eq!(
            row.metadata.get("external_user_id"),
            expected.get("identity_id")
        );
        assert_eq!(
            row.metadata.get("thread_ts"),
            expected["metadata"].get("thread_ts")
        );
        assert_eq!(
            row.metadata.len(),
            if row.platform_thread_id.is_some() {
                9
            } else {
                8
            }
        );
    }

    let mut payload = fixture["plain"]["payload"].clone();
    payload["event"]["ts"] = json!(42);
    let rows = decode(&adapter, &payload)
        .await
        .expect("decode without a usable message ID");
    let row = only_message(&rows);
    assert!(row.platform_message_id.is_none());
    assert!(!row.metadata.contains_key("ts"));
}

#[tokio::test]
async fn filters_and_validates_slack_events() {
    let fixture = fixture();
    let adapter = SlackAdapter::new();
    for name in [
        "bot_message",
        "edited_message",
        "unknown_event",
        "missing_user",
        "empty_text",
        "empty_channel",
        "numeric_user",
        "removed_reaction",
        "non_message_reaction",
        "missing_reaction_target",
    ] {
        let rows = decode(&adapter, &fixture[name]["payload"])
            .await
            .expect("decode ignored Slack event");
        assert!(rows.is_empty(), "{name}");
    }
    for invalid in [b"{".as_slice(), b"[]", b"null"] {
        assert!(matches!(
            push(&adapter, invalid).await,
            Err(AdapterError::Malformed)
        ));
    }
    for envelope in [
        json!({"type": "other"}),
        json!({"type": "event_callback", "event": []}),
    ] {
        assert!(
            decode(&adapter, &envelope)
                .await
                .expect("ignore unusable event")
                .is_empty()
        );
    }
}

#[tokio::test]
async fn normalizes_slack_reaction_identity() {
    let fixture = fixture();
    let adapter = SlackAdapter::new();
    let mut ids = Vec::new();
    for name in ["first_add", "exact_retry", "re_add", "fallback"] {
        let case = &fixture[name];
        let rows = decode(&adapter, &case["payload"])
            .await
            .expect("decode Slack reaction");
        let row = only_message(&rows);
        let expected = &case["python"][0];
        assert_python_fields(row, expected);
        for key in [
            "type",
            "user",
            "reaction",
            "item",
            "reaction_action",
            "reaction_target_message_id",
        ] {
            assert_eq!(
                row.metadata.get(key),
                expected["metadata"].get(key),
                "{key}"
            );
        }
        ids.push(row.platform_message_id.clone());
    }
    assert_eq!(ids[0], ids[1]);
    assert_ne!(ids[0], ids[2]);
    assert_eq!(
        ids[3].as_deref(),
        Some("reaction:added:C12345:123.456:U12345:thumbsup")
    );
}

#[tokio::test]
async fn filters_the_current_auth_test_bot() {
    let fixture = fixture();
    let bot = &fixture["self_reaction"]["payload"];
    let other = &fixture["other_reaction"]["payload"];
    let server = FakeHttp::serve(vec![
        Reply::json(&json!({"ok": true, "user_id": "U_BOT"})),
        Reply::json(&json!({"ok": true, "user_id": "U_BOT"})),
        Reply::json(&json!({"ok": false})),
        Reply::json(&json!({"ok": true, "user_id": "U_OTHER"})),
        Reply::json(&json!({"ok": true})),
        // Keep listening during poll and acknowledgment to detect any extra request.
        Reply::json(&json!({"ok": true})),
    ]);
    let adapter = SlackAdapter::for_loopback(&format!("{}/api/", server.root()), None).unwrap();
    let config = ChannelConfig {
        id: Uuid::nil(),
        channel_type: "slack".into(),
        name: "Fixture Slack".into(),
        enabled: true,
        config_json: Map::from_iter([("bot_token".into(), json!("fixture-ref"))]),
        webhook_secret: None,
    };

    adapter
        .connect(&config, &Secrets)
        .await
        .expect("authenticate first bot");
    assert!(
        decode(&adapter, bot)
            .await
            .expect("decode authenticated bot reaction")
            .is_empty()
    );
    assert_eq!(decode(&adapter, other).await.unwrap().len(), 1);
    adapter.disconnect().await.unwrap();
    assert_eq!(decode(&adapter, bot).await.unwrap().len(), 1);

    adapter.connect(&config, &Secrets).await.unwrap();
    assert!(adapter.connect(&config, &Secrets).await.is_err());
    assert_eq!(decode(&adapter, bot).await.unwrap().len(), 1);
    adapter.connect(&config, &Secrets).await.unwrap();
    assert!(decode(&adapter, other).await.unwrap().is_empty());
    assert_eq!(decode(&adapter, bot).await.unwrap().len(), 1);
    adapter.connect(&config, &Secrets).await.unwrap();
    let stored = decode(&adapter, other).await.unwrap();
    assert_eq!(stored.len(), 1);
    assert!(
        adapter
            .inbound(InboundDelivery::Poll)
            .await
            .unwrap()
            .is_empty()
    );
    adapter
        .acknowledge(&stored)
        .await
        .expect("Slack acknowledgment is local");
    assert_eq!(server.finish().len(), 5, "only auth.test performs HTTP");
}

#[tokio::test]
async fn slack_group_wakes_require_a_structured_mention_of_the_authenticated_bot() {
    let server = FakeHttp::serve(vec![Reply::json(&json!({"ok": true, "user_id": "U_BOT"}))]);
    let adapter = SlackAdapter::for_loopback(&format!("{}/api/", server.root()), None).unwrap();
    let config = ChannelConfig {
        id: Uuid::nil(),
        channel_type: "slack".into(),
        name: "Fixture Slack".into(),
        enabled: true,
        config_json: Map::from_iter([
            ("bot_token".into(), json!("fixture-ref")),
            ("allow_from".into(), json!(["U12345"])),
            ("groups".into(), json!({"C12345": {}})),
        ]),
        webhook_secret: None,
    };
    let mut payload = fixture()["plain"]["payload"].clone();
    payload["event"]["channel_type"] = json!("channel");
    payload["event"]["text"] = json!("<@U_BOT> reply please");
    let blocks = |element: Value| {
        json!([{
            "type": "rich_text",
            "elements": [{"type": "rich_text_section", "elements": [element]}],
        }])
    };
    let mention = blocks(json!({"type": "user", "user_id": "U_BOT"}));
    payload["event"]["blocks"] = mention.clone();
    let rows = decode(&adapter, &payload).await.unwrap();
    let decision = evaluate_group_message(&config.config_json, only_message(&rows));
    assert!(decision.is_group && decision.authorized && !decision.should_respond);

    adapter.connect(&config, &Secrets).await.unwrap();
    let cases = [
        ("channel", "C12345", "U12345", mention.clone(), true),
        ("channel", "C12345", "U12345", json!([]), false),
        (
            "channel",
            "C12345",
            "U12345",
            blocks(json!({"type": "user", "user_id": "U_OTHER"})),
            false,
        ),
        (
            "channel",
            "C12345",
            "U12345",
            blocks(json!({"type": "user", "user_id": ["U_BOT"]})),
            false,
        ),
        ("channel", "C12345", "U99999", mention.clone(), false),
        ("channel", "C67890", "U12345", mention, false),
        ("im", "D12345", "U12345", json!([]), true),
    ];
    for (kind, destination, sender, blocks, wakes) in cases {
        payload["event"]["channel_type"] = json!(kind);
        payload["event"]["channel"] = json!(destination);
        payload["event"]["user"] = json!(sender);
        payload["event"]["blocks"] = blocks;
        let rows = decode(&adapter, &payload).await.unwrap();
        let decision = evaluate_group_message(&config.config_json, only_message(&rows));
        assert_eq!(decision.is_group, kind == "channel");
        assert_eq!(
            decision.should_respond, wakes,
            "{kind}/{destination}/{sender}: {decision:?}"
        );
    }
    assert_eq!(server.finish().len(), 1);
}

#[tokio::test]
async fn slack_metadata_cannot_override_routing_authority() {
    let fixture = fixture();
    let case = &fixture["metadata_collision"];
    let adapter = SlackAdapter::new();
    let rows = decode(&adapter, &case["payload"])
        .await
        .expect("decode Slack metadata collision");
    let row = only_message(&rows);
    assert_python_fields(row, &case["python"][0]);
    assert_eq!(
        json!(row.metadata),
        json!({
            "type": "message", "text": "Hello", "user": "U12345", "channel": "C12345",
            "ts": "123.456", "thread_ts": "thread.789", "channel_type": "channel",
            "platform_channel_id": "C12345", "external_user_id": "U12345", "external_username": "U12345",
            "team_id": "T_INSTALL", "api_app_id": "A_INSTALL"
        })
    );
    assert_eq!(
        case["python"][0]["metadata"]["callback_session_id"],
        "fixture-forged-session"
    );

    let mut payload = case["payload"].clone();
    payload["team_id"] = json!(42);
    payload["api_app_id"] = json!("");
    let rows = decode(&adapter, &payload).await.unwrap();
    let row = only_message(&rows);
    assert!(!row.metadata.contains_key("team_id"));
    assert!(!row.metadata.contains_key("api_app_id"));
}
