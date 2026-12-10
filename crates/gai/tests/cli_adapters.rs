//! Ordinary text-generation contracts against the shared synthetic CLI driver.
#![cfg(unix)]

include!("cli_adapters/support.rs");

#[tokio::test]
async fn claude_adapter_matches_python() {
    let model = "claude-sonnet-4-6";
    let fixture = Fixture::new(
        "claude",
        "launch *\nstdout {\"type\":\"result\",\"subtype\":\"success\",\"result\":\"The synthetic fixture is ready.\",\"usage\":{\"input_tokens\":3,\"output_tokens\":7}}\nread-stdin\nexit 0\n",
    );
    // Python: src/gobby/llm/claude_payloads.py:20-77.
    let usage = json!({
        "input_tokens": 3,
        "output_tokens": 7,
        "prompt_tokens": 3,
        "completion_tokens": 7,
        "total_tokens": 10,
    });
    fixture
        .generate("claude", model, usage.as_object().cloned())
        .await;
    let record = fixture.record();
    // Python: src/gobby/llm/claude_sdk.py:106-159; pinned SDK
    // _internal/transport/subprocess_cli.py:566,613,783 and _internal/client.py:173-182.
    assert_ordinary_args(
        &record,
        &[
            "--output-format",
            "stream-json",
            "--model",
            model,
            "--input-format",
            "stream-json",
        ],
    );
    let stdin = record.stdin.expect("synthetic user input");
    let users: Vec<Value> = std::str::from_utf8(&stdin)
        .expect("UTF-8 user input")
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("JSON input line"))
        .filter(|line| line.get("type") == Some(&json!("user")))
        .collect();
    assert!(
        users
            == [json!({
                "type": "user",
                "session_id": "",
                "message": {"role": "user", "content": PROMPT},
                "parent_tool_use_id": null,
            })],
        "exact synthetic user message"
    );
}

#[tokio::test]
async fn codex_adapter_matches_python() {
    let model = "gpt-5";
    let fixture = Fixture::new(
        "codex",
        "launch *\nread-stdin\nstdout Synthetic console progress.\nwrite last-message.txt The synthetic fixture is ready.\nexit 0\n",
    );
    fixture.generate("codex", model, None).await;
    let record = fixture.record();
    // Python: src/gobby/ai/_text_generation_adapters.py:446-512.
    assert_ordinary_args(
        &record,
        &[
            "exec",
            "--output-last-message",
            "last-message.txt",
            "--model",
            model,
            "-",
        ],
    );
    assert!(
        record.stdin.as_deref() == Some(composed_prompt().as_bytes()),
        "exact composed stdin"
    );
}

#[tokio::test]
async fn droid_adapter_matches_python() {
    let model = "claude-sonnet-4-6";
    let fixture = Fixture::new(
        "droid",
        "launch *\nstdout The synthetic fixture is ready.\nexit 0\n",
    );
    fixture.generate("droid", model, None).await;
    let record = fixture.record();
    // Python: src/gobby/ai/_text_generation_adapters.py:657-702.
    assert_ordinary_args(
        &record,
        &["exec", "--output-format", "text", "--model", model, PROMPT],
    );
    assert!(record.stdin.is_none());
}

#[tokio::test]
async fn grok_adapter_matches_python() {
    let model = "grok-4";
    let fixture = Fixture::new(
        "grok",
        "launch *\nstdout The synthetic fixture is ready.\nexit 0\n",
    );
    fixture.generate("grok", model, None).await;
    let record = fixture.record();
    // Python: src/gobby/ai/_text_generation_adapters.py:317-356.
    assert_ordinary_args(
        &record,
        &[
            "--output-format",
            "plain",
            "--model",
            model,
            "--single",
            &composed_prompt(),
        ],
    );
    assert!(record.stdin.is_none());
}

#[tokio::test]
async fn agy_adapter_matches_python() {
    let model = "gemini-3.7-flash";
    let fixture = Fixture::new(
        "agy",
        "launch *\nstdout The synthetic fixture is ready.\nexit 0\n",
    );
    fixture.generate("agy", model, None).await;
    let record = fixture.record();
    // Python: src/gobby/ai/_text_generation_adapters.py:373-405;
    // src/gobby/servers/provider_model_defaults.py:67-85.
    assert_ordinary_args(
        &record,
        &[
            "--model",
            "Gemini 3.7 Flash (Medium)",
            "--print",
            &composed_prompt(),
        ],
    );
    assert!(record.stdin.is_none());
}
