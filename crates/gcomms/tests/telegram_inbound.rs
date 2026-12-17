//! Telegram update vectors. `fixtures/telegram_inbound.json` holds each update with what
//! the Python parser (`parse_telegram_update` in
//! `src/gobby/communications/adapters/telegram_inbound.py`) returned for it.

use gobby_comms::adapter::{InboundAttachment, InboundMessage, PlatformIdentity};
use gobby_comms::telegram_callbacks::{KeyboardScope, TelegramCallbackRegistry};
use gobby_comms::telegram_inbound::{TelegramBot, parse_telegram_update, parse_telegram_webhook};
use serde_json::{Value, json};
use uuid::Uuid;

const BOT: TelegramBot<'static> = TelegramBot {
    username: Some("Kiss_Bot1"),
    user_id: Some("900"),
};

fn text(value: &Value) -> Option<String> {
    value.as_str().map(str::to_owned)
}

/// Python's message in the adapter's shape. Python writes a missing message ID as an empty
/// string, which the port leaves out.
fn expected_message(python: &Value) -> Option<InboundMessage> {
    let metadata = python.get("metadata")?.as_object()?.clone();
    let files = match metadata.get("telegram_attachment") {
        Some(file) => vec![file.clone()],
        None => metadata
            .get("telegram_attachments")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
    };
    Some(InboundMessage {
        content: text(&python["content"])?,
        content_type: text(&python["content_type"])?,
        platform_message_id: text(&python["platform_message_id"]).filter(|id| !id.is_empty()),
        platform_thread_id: text(&python["platform_thread_id"]),
        platform_destination: text(&metadata["chat_id"])?,
        sender: text(&python["identity_id"]).map(|platform_user_id| PlatformIdentity {
            platform_user_id,
            display_name: metadata.get("external_username").and_then(text),
        }),
        attachments: files
            .iter()
            .map(|file| InboundAttachment {
                platform_file_id: text(&file["file_id"]).unwrap_or_default(),
                filename: text(&file["filename"]),
                content_type: text(&file["content_type"]),
            })
            .collect(),
        metadata,
    })
}

/// How many cases a fixture group holds, and the names of those the port gets wrong.
fn compare(group: &str) -> (usize, Vec<String>) {
    let fixture: Value = serde_json::from_str(include_str!("fixtures/telegram_inbound.json"))
        .expect("the fixture is JSON");
    let cases = fixture[group].as_array().expect("a fixture group");
    let differing = cases
        .iter()
        .filter(|case| {
            let bot = match case.get("bot") {
                Some(bot) => TelegramBot {
                    username: bot["username"].as_str(),
                    user_id: bot["user_id"].as_str(),
                },
                None => BOT,
            };
            let python = &case["expected"];
            let expected = expected_message(python);
            let actual =
                parse_telegram_update(&case["payload"], bot, &mut TelegramCallbackRegistry::new());
            // An expected message this helper cannot read counts as a difference.
            expected.is_none() != python.is_null() || actual != expected
        })
        .map(|case| case["name"].to_string())
        .collect();
    (cases.len(), differing)
}

#[test]
fn text_messages_carry_their_chat_sender_and_thread() {
    assert_eq!(compare("text"), (29, vec![]));
}

#[test]
fn mentions_are_the_bots_name_or_a_reply_to_it() {
    assert_eq!(compare("mentions"), (35, vec![]));
}

#[test]
fn hidden_characters_stay_only_in_direct_unforwarded_text() {
    assert_eq!(compare("trust"), (18, vec![]));
}

#[test]
fn files_and_photos_become_one_attachment() {
    assert_eq!(compare("media"), (20, vec![]));
}

#[test]
fn stickers_carry_their_image_and_thumbnail() {
    assert_eq!(compare("stickers"), (19, vec![]));
}

#[test]
fn unsupported_content_is_recorded_by_kind() {
    assert_eq!(compare("unsupported"), (6, vec![]));
}

#[test]
fn reaction_changes_become_messages() {
    assert_eq!(compare("reactions"), (18, vec![]));
}

#[test]
fn reaction_counts_become_messages() {
    assert_eq!(compare("counts"), (7, vec![]));
}

#[test]
fn the_first_usable_part_of_an_update_wins() {
    assert_eq!(compare("dispatch"), (12, vec![]));
}

fn hello() -> Value {
    json!({"message": {
        "message_id": 3,
        "chat": {"id": 1, "type": "private"},
        "from": {"id": 2},
        "text": "hello",
    }})
}

#[test]
fn a_webhook_body_parses_like_the_update_it_holds() {
    let webhook =
        |body: &[u8]| parse_telegram_webhook(body, BOT, &mut TelegramCallbackRegistry::new());
    let message = webhook(hello().to_string().as_bytes());
    assert_eq!(
        message.as_ref().map(|message| message.content.as_str()),
        Some("hello")
    );
    assert_eq!(
        message,
        parse_telegram_update(&hello(), BOT, &mut TelegramCallbackRegistry::new())
    );
    for body in [
        &b""[..],
        b"{",
        b"[]",
        b"3",
        // Accepted rulings: Python raises on invalid UTF-8 and keeps a lone surrogate.
        b"{\"message\": {\"text\": \"\xff\"}}",
        b"{\"message\": {\"text\": \"\\ud800\"}}",
    ] {
        assert_eq!(webhook(body), None, "{}", String::from_utf8_lossy(body));
    }
}

#[test]
fn a_button_press_resolves_through_the_registry() {
    let mut callbacks = TelegramCallbackRegistry::new();
    let scope = KeyboardScope {
        session_id: Some("session-1"),
        chat_id: "1",
        ..KeyboardScope::default()
    };
    let markup = callbacks
        .register_keyboard(
            &json!([[{"text": "Yes", "value": "approve"}]]),
            &json!(30),
            &scope,
        )
        .expect("a valid keyboard");
    callbacks.bind_keyboard(&markup, "5");
    let press = json!({"callback_query": {
        "id": "q",
        "from": {"id": 2},
        "message": {"message_id": 5, "chat": {"id": 1}},
        "data": markup["inline_keyboard"][0][0]["callback_data"],
    }});
    let message = parse_telegram_update(&press, BOT, &mut callbacks);
    assert_eq!(
        message.map(|message| (message.content, message.content_type)),
        Some(("approve".to_owned(), "callback".to_owned()))
    );
}

#[test]
fn a_reaction_without_an_update_id_gets_a_random_event_id() {
    let emoji = json!({"type": "emoji", "emoji": "a"});
    let changed = json!({"message_reaction": {
        "chat": {"id": 1}, "message_id": 5, "user": {"id": 2}, "new_reaction": [emoji],
    }});
    let counted = json!({"message_reaction_count": {
        "chat": {"id": 1}, "message_id": 5, "reactions": [{"type": emoji, "total_count": 1}],
    }});
    for (update, prefix) in [(changed, "reaction:"), (counted, "reaction-count:")] {
        let event_id = || {
            let message =
                parse_telegram_update(&update, BOT, &mut TelegramCallbackRegistry::new())?;
            let id = message.platform_message_id?;
            let event = id.strip_prefix(prefix)?.strip_suffix(":5")?;
            Uuid::parse_str(event).ok()
        };
        let first = event_id();
        assert!(first.is_some(), "{update}");
        assert_ne!(first, event_id(), "{update}");
    }
}
