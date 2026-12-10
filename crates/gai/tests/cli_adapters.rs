//! Ordinary text-generation contracts against the shared synthetic CLI driver.
#![cfg(unix)]

include!("cli_adapters/support.rs");

#[tokio::test]
async fn claude_adapter_matches_python() {
    let model = "claude-sonnet-4-6";
    // Pinned SDK _internal/query.py:124, 231-279, 320-328: the adapter writes the initialize
    // control request first and sends the user line only after the matching reply.
    let fixture = Fixture::new(
        "claude",
        "launch *\nreply-json {\"type\":\"control_response\",\"response\":{\"subtype\":\"success\",\"request_id\":\"$request_id\",\"response\":{}}}\nstdout {\"type\":\"result\",\"subtype\":\"success\",\"result\":\"The synthetic fixture is ready.\",\"usage\":{\"input_tokens\":3,\"output_tokens\":7}}\nread-stdin\nexit 0\n",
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
        .collect();
    // The initialize request was the first line and the reply step consumed it, so the rest of
    // standard input is the user line alone.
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
async fn claude_adapter_fails_without_initialize_reply() {
    // Pinned SDK _internal/query.py:231-279: the initialize request must be answered before the
    // user line is written; a child whose output ends without the reply fails the generation.
    let fixture = Fixture::new(
        "claude",
        "launch *\nstdout {\"type\":\"result\",\"subtype\":\"success\",\"result\":\"The synthetic fixture is ready.\"}\nexit 0\n",
    );
    let result = fixture
        .service
        .generate_result(TextGenerationRequest {
            provider: Some("claude".into()),
            model: Some("claude-sonnet-4-6".into()),
            prompt: PROMPT.into(),
            ..Default::default()
        })
        .await;
    assert!(
        result.is_err(),
        "a child that never answers initialize must fail"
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
