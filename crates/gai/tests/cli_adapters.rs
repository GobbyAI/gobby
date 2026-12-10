//! Ordinary text-generation contracts against the shared synthetic CLI driver.
#![cfg(unix)]

include!("cli_adapters/support.rs");

#[tokio::test]
async fn claude_adapter_matches_python() {
    let model = "claude-sonnet-4-6";
    let fixture = Fixture::new(
        "claude",
        "launch *\nstdout {\"type\":\"result\",\"subtype\":\"success\",\"result\":\"The synthetic fixture is ready.\",\"usage\":{\"input_tokens\":3,\"output_tokens\":7}}\nexit 0\n",
    );
    let result = fixture.generate("claude", model).await;
    let usage = result.usage.expect("synthetic usage");
    assert_eq!(usage.get("input_tokens"), Some(&json!(3)));
    assert_eq!(usage.get("output_tokens"), Some(&json!(7)));
    let record = fixture.record();
    assert!(has_option(&record, "--model", model));
    assert!(has_option(&record, "--output-format", "stream-json"));
}

#[tokio::test]
async fn codex_adapter_matches_python() {
    let model = "gpt-5";
    let fixture = Fixture::new(
        "codex",
        "launch *\nread-stdin\nstdout Synthetic console progress.\nwrite last-message.txt The synthetic fixture is ready.\nexit 0\n",
    );
    fixture.generate("codex", model).await;
    let record = fixture.record();
    assert!(has_option(&record, "--model", model));
    let stdin = record.stdin.expect("synthetic prompt via stdin");
    assert!(
        std::str::from_utf8(&stdin)
            .expect("UTF-8 prompt")
            .contains(PROMPT)
    );
}

#[tokio::test]
async fn droid_adapter_matches_python() {
    let model = "claude-sonnet-4-6";
    let fixture = Fixture::new(
        "droid",
        "launch *\nstdout The synthetic fixture is ready.\nexit 0\n",
    );
    fixture.generate("droid", model).await;
    let record = fixture.record();
    assert!(has_option(&record, "--model", model));
    assert!(has_option(&record, "--output-format", "text"));
    assert!(has_prompt(&record));
}

#[tokio::test]
async fn grok_adapter_matches_python() {
    let model = "grok-4";
    let fixture = Fixture::new(
        "grok",
        "launch *\nstdout The synthetic fixture is ready.\nexit 0\n",
    );
    fixture.generate("grok", model).await;
    let record = fixture.record();
    assert!(has_option(&record, "--model", model));
    assert!(has_prompt(&record));
}

#[tokio::test]
async fn agy_adapter_matches_python() {
    let model = "gemini-3.7-flash";
    let fixture = Fixture::new(
        "agy",
        "launch *\nstdout The synthetic fixture is ready.\nexit 0\n",
    );
    fixture.generate("agy", model).await;
    assert!(has_prompt(&fixture.record()));
}
