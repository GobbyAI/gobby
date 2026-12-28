//! `_first_configured_chat_binding` and `_normalize_web_chat_provider`
//! (`src/gobby/servers/websocket/chat/_session_binding.py`).

use gobby_ai::llm::{ChatCandidate, chat_candidates};
use serde_json::{Value, json};

fn candidate(provider: &str, model: &str, effort: Option<&str>) -> ChatCandidate {
    ChatCandidate {
        provider: provider.into(),
        model: model.into(),
        reasoning_effort: effort.map(str::to_owned),
    }
}

#[test]
fn usable_candidates_keep_their_order() {
    let configured = json!([
        {"candidate": "codex/gpt-5.6-sol", "reasoning_effort": "xhigh"},
        "claude/opus",
        {"candidate": " Grok / m/1 ", "reasoning_effort": null},
        {"candidate": "droid/m"},
        {"candidate": "agy/m"},
    ]);
    let expected = [
        candidate("codex", "gpt-5.6-sol", Some("xhigh")),
        candidate("claude", "opus", None),
        candidate("grok", "m/1", None),
        candidate("droid", "m", None),
        candidate("agy", "m", None),
    ];
    assert_eq!(chat_candidates(&configured), expected);
}

#[test]
fn an_unusable_candidate_is_skipped() {
    let configured = json!([
        "claude",
        "/opus",
        "claude/",
        "local:x/y",
        {"candidate": "endpoint:lab/m"},
        {"candidate": "inherit/m"},
        {"candidate": 7},
        {},
        null,
        {"candidate": "claude/haiku"},
    ]);
    let expected = [candidate("claude", "haiku", None)];
    assert_eq!(chat_candidates(&configured), expected);
    for none in [
        json!([]),
        json!(["endpoint:lab/m"]),
        json!("claude/opus"),
        Value::Null,
    ] {
        assert_eq!(chat_candidates(&none), [], "{none}");
    }
}
