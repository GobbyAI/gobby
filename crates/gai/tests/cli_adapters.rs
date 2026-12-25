//! Ordinary text-generation contracts against the shared synthetic CLI driver.
#![cfg(unix)]

include!("cli_adapters/support.rs");

fn assert_prompt_not_in_environment(record: &Record) {
    assert!(record.env.iter().all(|(key, value)| {
        !key.to_string_lossy().contains(PROMPT) && !value.to_string_lossy().contains(PROMPT)
    }));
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
async fn codex_responses_endpoint_matches_python() {
    const ENDPOINT: &str = "synthetic-endpoint";
    const MODEL: &str = "synthetic-endpoint-model";
    const KEY: &str = "synthetic-endpoint-credential";
    const KEY_VARIABLE: &str = "GOBBY_CODEX_ENDPOINT_API_KEY";
    let prefix = format!("ai.generation.endpoints.{ENDPOINT}");
    let fixture = Fixture::with_values(
        "codex",
        "launch *\nread-stdin\nwrite last-message.txt The synthetic fixture is ready.\nexit 0\n",
        json!({
            (format!("{prefix}.api_base")): "https://synthetic-endpoint.example.test/v1",
            (format!("{prefix}.wire_api")): "responses",
            (format!("{prefix}.model")): MODEL,
            (format!("{prefix}.api_key")): KEY,
        }),
    );
    let result = fixture
        .service
        .generate_result(TextGenerationRequest {
            provider: Some(format!("endpoint:{ENDPOINT}")),
            model: Some(MODEL.into()),
            prompt: PROMPT.into(),
            ..Default::default()
        })
        .await;
    assert!(
        result.is_ok_and(|result| result.text == ANSWER),
        "a Responses-wire endpoint generates through the Codex CLI"
    );
    let record = fixture.record();
    // Python: src/gobby/ai/_text_generation_builder.py:126-139 and
    // src/gobby/ai/codex_endpoint.py:68-95, 120-127; a request model drops `model=` from the endpoint overrides and appends its own last
    // (_text_generation_adapters.py:458-466).
    let provider_id = format!("gobby_endpoint_{ENDPOINT}");
    let expected = [
        format!("model_provider=\"{provider_id}\""),
        format!("model_providers.{provider_id}.name=\"Synthetic Endpoint\""),
        format!(
            "model_providers.{provider_id}.base_url=\"https://synthetic-endpoint.example.test/v1\""
        ),
        format!("model_providers.{provider_id}.env_key=\"{KEY_VARIABLE}\""),
        format!("model_providers.{provider_id}.wire_api=\"responses\""),
        format!("shell_environment_policy.exclude=[\"{KEY_VARIABLE}\"]"),
        "features.shell_snapshot=false".to_owned(),
        format!("model=\"{MODEL}\""),
    ];
    let mut overrides = Vec::new();
    let mut args = record.argv.iter().skip(1);
    while let Some(arg) = args.next() {
        if arg == "-c" {
            overrides.push(
                args.next()
                    .and_then(|value| value.to_str())
                    .unwrap_or_default(),
            );
        }
    }
    assert!(overrides == expected, "Codex endpoint config overrides");
    assert_ordinary_args(
        &record,
        &["exec", "--output-last-message", "last-message.txt", "-"],
    );
    assert!(
        record
            .env
            .iter()
            .any(|(name, value)| name == KEY_VARIABLE && value == KEY),
        "the endpoint credential reaches the child only through its environment"
    );
    assert!(
        !record
            .argv
            .iter()
            .any(|arg| arg.to_str().is_some_and(|arg| arg.contains(KEY))),
        "the endpoint credential never appears in argv"
    );
}

#[tokio::test]
async fn droid_adapter_passes_prompt_through_stdin() {
    let model = "claude-sonnet-4-6";
    let fixture = Fixture::new(
        "droid",
        "launch *\nread-stdin\nstdout The synthetic fixture is ready.\nexit 0\n",
    );
    fixture.generate("droid", model, None).await;
    let record = fixture.record();
    assert_ordinary_args(
        &record,
        &["exec", "--output-format", "text", "--model", model],
    );
    assert!(record.stdin.as_deref() == Some(PROMPT.as_bytes()));
    assert_prompt_not_in_environment(&record);
}

#[tokio::test]
async fn grok_adapter_passes_prompt_file_path() {
    let model = "grok-4";
    let fixture = Fixture::new(
        "grok",
        "launch *\nstdout The synthetic fixture is ready.\nexit 0\n",
    );
    fixture.generate("grok", model, None).await;
    let record = fixture.record();
    assert_ordinary_args(
        &record,
        &[
            "--output-format",
            "plain",
            "--model",
            model,
            "--prompt-file",
            "prompt.txt",
        ],
    );
    assert!(record.stdin.is_none());
    assert_prompt_not_in_environment(&record);
    let path = record.argv.last().expect("prompt file argument");
    assert!(!std::path::Path::new(path).exists());
}

#[tokio::test]
async fn agy_adapter_passes_prompt_through_ndjson_stdin() {
    let model = "gemini-3.7-flash";
    let fixture = Fixture::new(
        "agy",
        concat!(
            "launch *\nread-stdin\n",
            "stdout {\"event\":\"result\",\"result\":{\"status\":\"SUCCESS\",\"response\":\"The synthetic fixture is ready.\"}}\n",
            "exit 0\n",
        ),
    );
    fixture.generate("agy", model, None).await;
    let record = fixture.record();
    assert_ordinary_args(
        &record,
        &[
            "--model",
            model,
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
        ],
    );
    let stdin = record.stdin.as_deref().expect("piped NDJSON prompt");
    assert!(stdin.ends_with(b"\n"));
    let message: serde_json::Value = serde_json::from_slice(stdin).expect("one JSON message");
    assert!(
        message == serde_json::json!({"event": "user", "message": {"content": composed_prompt()}})
    );
    assert_prompt_not_in_environment(&record);
}
