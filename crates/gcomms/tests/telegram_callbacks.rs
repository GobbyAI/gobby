//! Telegram callback vectors. Expected values come from running the Python registry and
//! `telegram_callback_message` (`src/gobby/communications/telegram_callbacks.py`) on the
//! same input; a test says so where the port differs on purpose. Time is paused tokio time.

use std::time::Duration;

use gobby_comms::adapter::{InboundMessage, PlatformIdentity};
use gobby_comms::telegram_callbacks::{
    CallbackResolution, CallbackSelection, KeyboardScope, TelegramCallbackRegistry, TokenSource,
    bounded_callback_ttl, callback_generation, telegram_callback_message,
};
use serde_json::{Value, json};
use tokio::time::advance;

const CHAT: &str = "2222222";
const SCOPE: KeyboardScope<'static> = KeyboardScope {
    session_id: Some("session-1"),
    chat_id: CHAT,
    thread_id: Some("42"),
    action: None,
    project_id: None,
    generation: 0,
    source_id: None,
};

/// `token-1`, `token-2` and so on.
fn counted() -> TokenSource {
    let mut count = 0;
    Box::new(move || {
        count += 1;
        Ok(format!("token-{count}"))
    })
}

/// The given tokens in order, then `spent` for good.
fn listed(tokens: &[&str]) -> TokenSource {
    let mut tokens: Vec<String> = tokens.iter().rev().map(|&t| t.to_owned()).collect();
    Box::new(move || Ok(tokens.pop().unwrap_or_else(|| "spent".to_owned())))
}

fn registry_of(max_entries: usize, tokens: TokenSource) -> TelegramCallbackRegistry {
    TelegramCallbackRegistry::with_limits(max_entries, tokens).expect("a positive limit")
}

fn registry() -> TelegramCallbackRegistry {
    registry_of(2048, counted())
}

fn button(text: &str, value: &str) -> Value {
    json!({"text": text, "value": value})
}

fn one() -> Value {
    json!([[button("A", "v")]])
}

fn two() -> Value {
    json!([[button("A", "v"), button("B", "v")]])
}

/// Rows of identical buttons, one row per given width.
fn grid(widths: &[usize]) -> Value {
    let rows: Vec<Value> = widths
        .iter()
        .map(|&width| Value::from(vec![button("A", "v"); width]))
        .collect();
    Value::from(rows)
}

fn markup_for(tokens: &[&str]) -> Value {
    let row: Vec<Value> = tokens
        .iter()
        .map(|token| json!({"callback_data": format!("gobby:{token}")}))
        .collect();
    json!({"inline_keyboard": [row]})
}

/// Register on a fresh registry; the error as its text.
fn register(
    tokens: TokenSource,
    keyboard: &Value,
    scope: &KeyboardScope<'_>,
) -> Result<Value, String> {
    registry_of(2048, tokens)
        .register_keyboard(keyboard, &json!(30), scope)
        .map_err(|error| error.to_string())
}

/// Register with the usual scope and bind every token to message 7.
fn deliver(registry: &mut TelegramCallbackRegistry, keyboard: &Value, ttl: u64) {
    let markup = registry
        .register_keyboard(keyboard, &json!(ttl), &SCOPE)
        .expect("a valid keyboard");
    registry.bind_keyboard(&markup, "7");
}

fn press(registry: &mut TelegramCallbackRegistry, token: &str) -> CallbackResolution {
    registry.resolve(&format!("gobby:{token}"), CHAT, Some("42"), Some("7"))
}

fn selected() -> CallbackResolution {
    CallbackResolution::Selected(CallbackSelection {
        session_id: Some("session-1".to_owned()),
        value: "v".to_owned(),
        action: None,
        project_id: None,
        source_id: None,
    })
}

#[test]
fn a_keyboard_becomes_tokens_in_button_order() {
    let keyboard = json!([
        [button("Yes", "y"), button("No", "n")],
        [button("Later", "l")]
    ]);
    assert_eq!(
        register(counted(), &keyboard, &SCOPE),
        Ok(json!({"inline_keyboard": [
            [
                {"text": "Yes", "callback_data": "gobby:token-1"},
                {"text": "No", "callback_data": "gobby:token-2"},
            ],
            [{"text": "Later", "callback_data": "gobby:token-3"}],
        ]}))
    );
}

#[test]
fn a_nonzero_generation_tags_each_token() {
    for (generation, callback_data) in [
        (0, "gobby:token-1"),
        (7, "gobby:7.token-1"),
        (u64::MAX, "gobby:18446744073709551615.token-1"),
    ] {
        let scope = KeyboardScope {
            generation,
            ..SCOPE
        };
        assert_eq!(
            register(counted(), &one(), &scope),
            Ok(json!({"inline_keyboard": [[{"text": "A", "callback_data": callback_data}]]}))
        );
    }
}

#[test]
fn text_and_value_are_stripped_as_python_strips_them() {
    let mut registry = registry();
    let markup = registry
        .register_keyboard(
            &json!([[button("\u{1f} Approve\u{1c}", "\u{1d} v ")]]),
            &json!(30),
            &SCOPE,
        )
        .expect("a valid keyboard");
    assert_eq!(
        markup,
        json!({"inline_keyboard": [[{"text": "Approve", "callback_data": "gobby:token-1"}]]})
    );
    registry.bind_keyboard(&markup, "7");
    assert_eq!(press(&mut registry, "token-1"), selected());
}

#[test]
fn only_an_agent_target_keyboard_may_omit_its_session() {
    let no_session = "Telegram callback session_id must be a non-empty string";
    let agent = KeyboardScope {
        action: Some("agent_target"),
        ..SCOPE
    };
    for scope in [
        KeyboardScope {
            session_id: None,
            ..SCOPE
        },
        KeyboardScope {
            session_id: None,
            action: Some("session_action"),
            ..SCOPE
        },
        KeyboardScope {
            session_id: Some(" "),
            ..agent
        },
    ] {
        assert_eq!(
            register(counted(), &one(), &scope),
            Err(no_session.to_owned())
        );
    }
    let sessionless = KeyboardScope {
        session_id: None,
        ..agent
    };
    assert_eq!(
        register(counted(), &one(), &sessionless),
        Ok(json!({"inline_keyboard": [[{"text": "A", "callback_data": "gobby:token-1"}]]}))
    );
}

#[test]
fn malformed_keyboards_are_refused_with_pythons_messages() {
    let no_rows = "Telegram inline_keyboard must contain at least one row";
    let bad_row = "Telegram inline_keyboard rows must be non-empty lists";
    let no_text = "Telegram callback button text must be a non-empty string";
    let no_value = "Telegram callback button value must be a non-empty string";
    let accents = "\u{e9}".repeat(512);
    for (keyboard, message) in [
        (json!({}), no_rows),
        (json!([]), no_rows),
        (
            grid(&[1; 9]),
            "Telegram inline_keyboard supports at most 8 rows",
        ),
        (json!([{}]), bad_row),
        (json!([[]]), bad_row),
        (
            grid(&[9]),
            "Telegram inline_keyboard supports at most 8 buttons per row",
        ),
        (
            json!([["x"]]),
            "Telegram inline_keyboard buttons must be objects",
        ),
        (json!([[{"value": "v"}]]), no_text),
        (json!([[{"text": 1, "value": "v"}]]), no_text),
        (json!([[button("\u{1f}", "v")]]), no_text),
        (json!([[button("A", " ")]]), no_value),
        (json!([[{"text": "A"}]]), no_value),
        (
            json!([[button(&"\u{e9}".repeat(65), "v")]]),
            "Telegram button text supports at most 64 characters",
        ),
        (
            json!([[button("A", &format!("{accents}x"))]]),
            "Telegram button values support at most 1024 bytes",
        ),
        (
            grid(&[8, 8, 8, 8, 1]),
            "Telegram inline_keyboard supports at most 32 total buttons",
        ),
    ] {
        assert_eq!(
            register(counted(), &keyboard, &SCOPE),
            Err(message.to_owned()),
            "{keyboard}"
        );
    }
}

#[test]
fn keyboards_at_each_limit_are_accepted() {
    let accents = "\u{e9}".repeat(64);
    for (keyboard, rows) in [
        (json!([[button(&accents, "v")]]), 1),
        (json!([[button(&format!(" {accents} "), "v")]]), 1),
        (json!([[button("A", &"\u{e9}".repeat(512))]]), 1),
        (grid(&[8, 8, 8, 8]), 4),
        (grid(&[4; 8]), 8),
    ] {
        let markup = register(counted(), &keyboard, &SCOPE).expect("a keyboard at the limit");
        assert_eq!(
            markup["inline_keyboard"].as_array().map(Vec::len),
            Some(rows),
            "{keyboard}"
        );
    }
}

#[test]
fn the_first_fault_in_pythons_order_is_reported() {
    let blank = KeyboardScope {
        session_id: Some(" "),
        chat_id: "\u{1f}",
        ..SCOPE
    };
    let blank_chat = KeyboardScope {
        chat_id: "\u{1f}",
        ..SCOPE
    };
    let empty = json!([]);
    let mut blank_last = grid(&[8, 8, 8, 8, 1]);
    blank_last[4][0] = button("", "v");
    for (keyboard, ttl, scope, message) in [
        (
            &empty,
            0,
            &blank,
            "Telegram callback session_id must be a non-empty string",
        ),
        (
            &empty,
            0,
            &blank_chat,
            "Telegram callback chat_id must be a non-empty string",
        ),
        (
            &empty,
            0,
            &SCOPE,
            "Telegram callback_ttl_seconds must be between 1 and 3600 (got 0)",
        ),
        (
            &blank_last,
            30,
            &SCOPE,
            "Telegram callback button text must be a non-empty string",
        ),
        (
            &two(),
            30,
            &SCOPE,
            "Telegram inline_keyboard exceeds the callback registry capacity",
        ),
    ] {
        let outcome = registry_of(1, counted()).register_keyboard(keyboard, &json!(ttl), scope);
        assert_eq!(
            outcome.map_err(|error| error.to_string()),
            Err(message.to_owned())
        );
    }
}

#[test]
fn a_registry_needs_room_for_one_entry() {
    let refused = TelegramCallbackRegistry::with_limits(0, counted());
    assert_eq!(
        refused.map(|_| ()).map_err(|error| error.to_string()),
        Err("Telegram callback max_entries must be positive".to_owned())
    );
}

#[test]
fn the_lifetime_is_an_integer_from_1_to_3600() {
    let ttl = |value: Value| bounded_callback_ttl(&value).map_err(|error| error.to_string());
    assert_eq!(ttl(json!(1)), Ok(1));
    assert_eq!(ttl(json!(3600)), Ok(3600));
    for value in [json!(true), json!(null), json!("30"), json!(30.0)] {
        assert_eq!(
            ttl(value),
            Err("Telegram callback_ttl_seconds must be an integer".to_owned())
        );
    }
    for value in [json!(0), json!(-1), json!(3601), json!(u64::MAX)] {
        let message =
            format!("Telegram callback_ttl_seconds must be between 1 and 3600 (got {value})");
        assert_eq!(ttl(value), Err(message));
    }
}

#[test]
fn the_generation_is_the_number_before_the_first_dot() {
    for (callback_data, generation) in [
        ("gobby:7.tok", 7),
        ("gobby:007.t", 7),
        ("gobby:3.4.t", 3),
        ("gobby:18446744073709551615.t", u64::MAX),
        ("gobby:7", 0),
        ("gobby:.t", 0),
        ("gobby:x.t", 0),
        ("gobby:-1.t", 0),
        ("gobby:+1.t", 0),
        ("gobby: 1.t", 0),
        ("gobby:1_0.t", 0),
        ("gobby:", 0),
        ("7.tok", 0),
        // The port's own rulings: Python raises on the first, and returns 3 and 2^64.
        ("gobby:\u{b2}.t", 0),
        ("gobby:\u{663}.t", 0),
        ("gobby:18446744073709551616.t", 0),
    ] {
        assert_eq!(
            callback_generation(callback_data),
            generation,
            "{callback_data}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_token_resolves_once_and_only_from_its_own_message() {
    let mut registry = registry();
    let scope = KeyboardScope {
        action: Some("act"),
        project_id: Some("p"),
        source_id: Some("s"),
        ..SCOPE
    };
    let markup = registry
        .register_keyboard(&one(), &json!(30), &scope)
        .expect("a valid keyboard");
    assert_eq!(press(&mut registry, "token-1"), CallbackResolution::Invalid);
    registry.bind_keyboard(&markup, "7");
    for (data, chat, thread, message) in [
        ("gobby:token-1", "9", Some("42"), Some("7")),
        ("gobby:token-1", CHAT, None, Some("7")),
        ("gobby:token-1", CHAT, Some("42"), Some("8")),
        ("gobby:token-1", CHAT, Some("42"), None),
        ("token-1", CHAT, Some("42"), Some("7")),
        ("gobby:", CHAT, Some("42"), Some("7")),
    ] {
        assert_eq!(
            registry.resolve(data, chat, thread, message),
            CallbackResolution::Invalid
        );
    }
    assert_eq!(
        press(&mut registry, "token-1"),
        CallbackResolution::Selected(CallbackSelection {
            session_id: Some("session-1".to_owned()),
            value: "v".to_owned(),
            action: Some("act".to_owned()),
            project_id: Some("p".to_owned()),
            source_id: Some("s".to_owned()),
        })
    );
    assert_eq!(press(&mut registry, "token-1"), CallbackResolution::Invalid);
}

#[tokio::test(start_paused = true)]
async fn a_token_expires_at_its_deadline_whatever_chat_it_comes_from() {
    let mut registry = registry();
    deliver(&mut registry, &two(), 30);
    advance(Duration::from_secs(29)).await;
    assert_eq!(press(&mut registry, "token-1"), selected());
    advance(Duration::from_secs(1)).await;
    assert_eq!(
        registry.resolve("gobby:token-2", "9", Some("42"), Some("7")),
        CallbackResolution::Expired
    );
    assert_eq!(press(&mut registry, "token-2"), CallbackResolution::Invalid);
}

#[tokio::test(start_paused = true)]
async fn the_oldest_registration_is_evicted_even_if_bound_last() {
    let mut registry = registry_of(2, counted());
    for _ in 0..2 {
        registry
            .register_keyboard(&one(), &json!(30), &SCOPE)
            .expect("a valid keyboard");
    }
    registry.bind_keyboard(&markup_for(&["token-2"]), "7");
    registry.bind_keyboard(&markup_for(&["token-1"]), "7");
    deliver(&mut registry, &one(), 30);
    assert_eq!(press(&mut registry, "token-1"), CallbackResolution::Invalid);
    assert_eq!(press(&mut registry, "token-2"), selected());
    assert_eq!(press(&mut registry, "token-3"), selected());
}

#[tokio::test(start_paused = true)]
async fn expired_entries_make_room_before_live_ones_are_evicted() {
    let mut registry = registry_of(2, counted());
    deliver(&mut registry, &one(), 30);
    deliver(&mut registry, &one(), 5);
    advance(Duration::from_secs(5)).await;
    deliver(&mut registry, &one(), 30);
    assert_eq!(press(&mut registry, "token-2"), CallbackResolution::Invalid);
    assert_eq!(press(&mut registry, "token-1"), selected());
}

#[test]
fn an_empty_or_used_token_is_drawn_again_up_to_ten_times() {
    assert_eq!(
        register(listed(&["", "a", "a", "b"]), &two(), &SCOPE),
        Ok(json!({"inline_keyboard": [[
            {"text": "A", "callback_data": "gobby:a"},
            {"text": "B", "callback_data": "gobby:b"},
        ]]}))
    );
    let mut draws = vec![""; 9];
    draws.push("x");
    assert_eq!(
        register(listed(&draws), &one(), &SCOPE),
        Ok(json!({"inline_keyboard": [[{"text": "A", "callback_data": "gobby:x"}]]}))
    );
    draws.insert(0, "");
    assert_eq!(
        register(listed(&draws), &one(), &SCOPE),
        Err("Could not allocate a unique Telegram callback token".to_owned())
    );
}

#[test]
fn callback_data_over_64_bytes_is_refused_and_earlier_buttons_stay() {
    let long = "t".repeat(58);
    let too_long = "Telegram callback token exceeds the 64-byte platform limit";
    assert_eq!(
        register(listed(&[&long]), &one(), &SCOPE),
        Ok(json!({"inline_keyboard": [[{"text": "A", "callback_data": format!("gobby:{long}")}]]}))
    );
    let tagged = KeyboardScope {
        generation: 1,
        ..SCOPE
    };
    assert_eq!(
        register(listed(&[&long[1..]]), &one(), &tagged),
        Err(too_long.to_owned())
    );

    let mut registry = registry_of(2048, listed(&["a", &format!("{long}t")]));
    assert_eq!(
        registry
            .register_keyboard(&two(), &json!(30), &SCOPE)
            .map_err(|error| error.to_string()),
        Err(too_long.to_owned())
    );
    registry.bind_keyboard(&markup_for(&["a"]), "7");
    assert_eq!(press(&mut registry, "a"), selected());
}

#[test]
fn discarding_drops_only_the_named_tokens() {
    let mut registry = registry();
    deliver(&mut registry, &two(), 30);
    registry.discard_keyboard(&json!({"inline_keyboard": [
        "x",
        [3, {"callback_data": 5}, {"callback_data": "token-2"}, {"callback_data": "gobby:token-1"}],
    ]}));
    assert_eq!(press(&mut registry, "token-1"), CallbackResolution::Invalid);
    assert_eq!(press(&mut registry, "token-2"), selected());
}

#[test]
fn default_tokens_are_18_random_bytes_and_2048_are_kept() {
    let mut registry = TelegramCallbackRegistry::new();
    let full = grid(&[8, 8, 8, 8]);
    let mut tokens = Vec::new();
    for _ in 0..64 {
        let markup = registry
            .register_keyboard(&full, &json!(30), &SCOPE)
            .expect("a valid keyboard");
        registry.bind_keyboard(&markup, "7");
        for button in markup["inline_keyboard"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|row| row.as_array().into_iter().flatten())
        {
            let data = button["callback_data"].as_str().unwrap_or_default();
            tokens.push(data.trim_start_matches("gobby:").to_owned());
        }
    }
    assert_eq!(tokens.len(), 2048);
    assert!(tokens.iter().all(|token| {
        token.len() == 24
            && token
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
    }));
    deliver(&mut registry, &one(), 30);
    assert_eq!(
        press(&mut registry, &tokens[0]),
        CallbackResolution::Invalid
    );
    assert_eq!(press(&mut registry, &tokens[1]), selected());
}

#[test]
fn debug_output_shows_no_token_or_button_value() {
    let mut registry = registry_of(5, listed(&["secret-token"]));
    registry
        .register_keyboard(&json!([[button("A", "secret-value")]]), &json!(30), &SCOPE)
        .expect("a valid keyboard");
    assert_eq!(
        format!("{registry:?}"),
        "TelegramCallbackRegistry { entries: 1, max_entries: 5, .. }"
    );
    let selection = CallbackSelection {
        session_id: Some("session-1".to_owned()),
        value: "secret-value".to_owned(),
        action: None,
        project_id: None,
        source_id: None,
    };
    let shown = format!("{:?}", CallbackResolution::Selected(selection));
    assert!(shown.contains("session-1"), "{shown}");
    assert!(!shown.contains("secret-value"), "{shown}");
}

/// A registry holding `gobby:2.token-1`, shown on message 99 of `chat_id`.
fn pressed_registry(scope: &KeyboardScope<'_>) -> TelegramCallbackRegistry {
    let mut registry = registry();
    let scope = KeyboardScope {
        generation: 2,
        ..scope.clone()
    };
    let markup = registry
        .register_keyboard(&json!([[button("A", "approve")]]), &json!(30), &scope)
        .expect("a valid keyboard");
    registry.bind_keyboard(&markup, "99");
    registry
}

fn payload() -> Value {
    json!({
        "update_id": 10002,
        "callback_query": {
            "id": "callback-1",
            "from": {"id": 1_111_111, "username": "testuser"},
            "message": {
                "message_id": 99,
                "chat": {"id": 2_222_222, "type": "private"},
                "message_thread_id": 42,
            },
            "data": "gobby:2.token-1",
        },
    })
}

/// The usual payload with one value replaced, by JSON pointer.
fn payload_with(pointer: &str, value: Value) -> Value {
    let mut payload = payload();
    *payload.pointer_mut(pointer).expect("a payload field") = value;
    payload
}

/// What Python stores for the usual payload, before any callback outcome.
fn metadata(status: &str, generation: u64) -> Value {
    json!({
        "chat_id": CHAT,
        "platform_channel_id": CHAT,
        "conversation_type": "private",
        "mentioned": true,
        "conversation_reference": {"conversation_id": CHAT},
        "telegram_update_id": 10002,
        "telegram_callback_query_id": "callback-1",
        "callback_status": status,
        "callback_generation": generation,
        "callback_source_message_id": "99",
        "user_id": "1111111",
        "username": "testuser",
        "external_username": "testuser",
        "message_thread_id": "42",
        "is_topic_message": true,
    })
}

/// `base` with each given key set.
fn with(mut base: Value, entries: &[(&str, Value)]) -> Value {
    for (key, value) in entries {
        base[*key] = value.clone();
    }
    base
}

fn message_of(
    content: &str,
    chat: &str,
    thread: Option<&str>,
    sender: (&str, &str),
    metadata: &Value,
) -> Option<InboundMessage> {
    Some(InboundMessage {
        content: content.to_owned(),
        content_type: "callback".to_owned(),
        platform_message_id: Some("callback:callback-1".to_owned()),
        platform_thread_id: thread.map(str::to_owned),
        platform_destination: chat.to_owned(),
        sender: Some(PlatformIdentity {
            platform_user_id: sender.0.to_owned(),
            display_name: Some(sender.1.to_owned()),
        }),
        attachments: Vec::new(),
        metadata: metadata.as_object().expect("an object").clone(),
    })
}

const SENDER: (&str, &str) = ("1111111", "testuser");

#[test]
fn a_press_becomes_a_message_for_the_keyboards_session() {
    let mut registry = pressed_registry(&KeyboardScope {
        action: Some("act"),
        project_id: Some("p"),
        source_id: Some("s"),
        ..SCOPE
    });
    let expected = with(
        metadata("ok", 2),
        &[
            ("callback_session_id", json!("session-1")),
            ("callback_value", json!("approve")),
            ("callback_action", json!("act")),
            ("callback_project_id", json!("p")),
            ("callback_source_id", json!("s")),
        ],
    );
    assert_eq!(
        telegram_callback_message(&payload(), &mut registry),
        message_of("approve", CHAT, Some("42"), SENDER, &expected)
    );
    assert_eq!(
        telegram_callback_message(&payload(), &mut registry),
        message_of("", CHAT, Some("42"), SENDER, &metadata("invalid", 2))
    );
}

#[test]
fn a_sessionless_press_names_no_session() {
    let mut registry = pressed_registry(&KeyboardScope {
        session_id: None,
        action: Some("agent_target"),
        ..SCOPE
    });
    let expected = with(
        metadata("ok", 2),
        &[
            ("callback_value", json!("approve")),
            ("callback_action", json!("agent_target")),
        ],
    );
    assert_eq!(
        telegram_callback_message(&payload(), &mut registry),
        message_of("approve", CHAT, Some("42"), SENDER, &expected)
    );
}

#[tokio::test(start_paused = true)]
async fn an_expired_press_is_reported_without_its_value() {
    let mut registry = pressed_registry(&SCOPE);
    advance(Duration::from_secs(30)).await;
    assert_eq!(
        telegram_callback_message(&payload(), &mut registry),
        message_of("", CHAT, Some("42"), SENDER, &metadata("expired", 2))
    );
}

#[test]
fn unusable_callback_data_still_makes_an_invalid_message() {
    let mut registry = pressed_registry(&SCOPE);
    assert_eq!(
        telegram_callback_message(
            &payload_with("/callback_query/data", json!(5)),
            &mut registry
        ),
        message_of("", CHAT, Some("42"), SENDER, &metadata("invalid", 0))
    );
}

#[test]
fn absent_fields_are_null_or_left_out_as_python_does() {
    let sparse = json!({"callback_query": {
        "id": "callback-1",
        "from": {"id": 1_111_111},
        "message": {"chat": {"id": -100_123}, "message_thread_id": 0},
        "data": "gobby:2.token-1",
    }});
    let expected = json!({
        "chat_id": "-100123",
        "platform_channel_id": "-100123",
        "conversation_type": "unknown",
        "mentioned": true,
        "conversation_reference": {"conversation_id": "-100123"},
        "telegram_update_id": null,
        "telegram_callback_query_id": "callback-1",
        "callback_status": "invalid",
        "callback_generation": 2,
        "user_id": "1111111",
        "username": null,
        "external_username": "1111111",
    });
    assert_eq!(
        telegram_callback_message(&sparse, &mut pressed_registry(&SCOPE)),
        message_of("", "-100123", None, ("1111111", "1111111"), &expected)
    );
}

#[test]
fn string_identifiers_are_stripped_and_an_empty_username_falls_back() {
    let mut payload = payload();
    payload["callback_query"]["from"] = json!({"id": " 7 ", "username": ""});
    payload["callback_query"]["message"]["chat"] = json!({"id": " 2222222\u{1f}", "type": 3});
    payload["callback_query"]["message"]["message_id"] = json!(" 99 ");
    let expected = with(
        metadata("ok", 2),
        &[
            ("conversation_type", json!("unknown")),
            ("user_id", json!("7")),
            ("username", json!("")),
            ("external_username", json!("7")),
            ("callback_session_id", json!("session-1")),
            ("callback_value", json!("approve")),
        ],
    );
    assert_eq!(
        telegram_callback_message(&payload, &mut pressed_registry(&SCOPE)),
        message_of("approve", CHAT, Some("42"), ("7", "7"), &expected)
    );
}

#[test]
fn only_a_positive_integer_is_a_thread() {
    let mut expected = metadata("invalid", 2);
    if let Some(fields) = expected.as_object_mut() {
        fields.remove("message_thread_id");
        fields.remove("is_topic_message");
    }
    for thread in [json!("42"), json!(true), json!(-1), json!(0), json!(42.0)] {
        let payload = payload_with("/callback_query/message/message_thread_id", thread);
        assert_eq!(
            telegram_callback_message(&payload, &mut pressed_registry(&SCOPE)),
            message_of("", CHAT, None, SENDER, &expected),
            "{payload}"
        );
    }
}

#[test]
fn a_chat_id_above_i64_is_kept_exactly() {
    let chat = "18446744073709551615";
    let mut registry = pressed_registry(&KeyboardScope {
        chat_id: chat,
        ..SCOPE
    });
    let payload = payload_with("/callback_query/message/chat/id", json!(u64::MAX));
    let expected = with(
        metadata("ok", 2),
        &[
            ("chat_id", json!(chat)),
            ("platform_channel_id", json!(chat)),
            ("conversation_reference", json!({"conversation_id": chat})),
            ("callback_session_id", json!("session-1")),
            ("callback_value", json!("approve")),
        ],
    );
    assert_eq!(
        telegram_callback_message(&payload, &mut registry),
        message_of("approve", chat, Some("42"), SENDER, &expected)
    );
}

#[test]
fn a_malformed_query_is_ignored_and_consumes_nothing() {
    let mut registry = pressed_registry(&SCOPE);
    for payload in [
        json!({}),
        json!({"callback_query": []}),
        payload_with("/callback_query/id", json!("")),
        payload_with("/callback_query/id", json!(5)),
        payload_with("/callback_query/from", json!(3)),
        payload_with("/callback_query/message", json!(null)),
        payload_with("/callback_query/message/chat", json!([])),
        payload_with("/callback_query/message/chat/id", json!(true)),
        payload_with("/callback_query/message/chat/id", json!(1.0)),
        payload_with("/callback_query/message/chat/id", json!("\u{1f}")),
        payload_with("/callback_query/from/id", json!(1.5)),
        payload_with("/callback_query/from/id", json!(null)),
    ] {
        assert_eq!(
            telegram_callback_message(&payload, &mut registry),
            None,
            "{payload}"
        );
    }
    assert!(matches!(
        registry.resolve("gobby:2.token-1", CHAT, Some("42"), Some("99")),
        CallbackResolution::Selected(selection) if selection.value == "approve"
    ));
}
