//! Ordinary text-generation contracts against the shared synthetic CLI driver.
#![cfg(unix)]

include!("cli_adapters/support.rs");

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
        "launch 1\nread-stdin\nwrite last-message.txt The synthetic fixture is ready.\nexit 0\nlaunch 2\nread-stdin\nwrite last-message.txt {\"block\":true}\nexit 0\n",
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

    let object = fixture
        .service
        .generate_json(TextGenerationRequest {
            provider: Some(format!("endpoint:{ENDPOINT}")),
            model: Some(MODEL.into()),
            prompt: PROMPT.into(),
            ..Default::default()
        })
        .await
        .expect("Responses-wire endpoint uses Codex for JSON");
    assert_eq!(object.get("block"), Some(&Value::Bool(true)));
    let json_call = Record::read(fixture.dir.path(), 2).expect("JSON Codex invocation");
    assert_ordinary_args(
        &json_call,
        &["exec", "--output-last-message", "last-message.txt", "-"],
    );
    let stdin =
        String::from_utf8(json_call.stdin.expect("JSON prompt over stdin")).expect("UTF-8 prompt");
    assert!(stdin.contains(JSON_INSTRUCTION) && stdin.ends_with(PROMPT));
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
async fn agy_adapter_passes_model_through() {
    let model = "gemini-3.7-flash";
    let fixture = Fixture::new(
        "agy",
        "launch *\nstdout The synthetic fixture is ready.\nexit 0\n",
    );
    fixture.generate("agy", model, None).await;
    let record = fixture.record();
    assert_ordinary_args(&record, &["--model", model, "--print", &composed_prompt()]);
    assert!(record.stdin.is_none());
}

const JSON_INSTRUCTION: &str = "Respond with a single valid JSON object. Do not include markdown.";

#[tokio::test]
async fn cli_json_uses_existing_transport_with_a_json_system_instruction() {
    let rows = [
        (
            "codex",
            "gpt-5",
            "read-stdin\nwrite last-message.txt {\"block\":true}\n",
        ),
        ("droid", "claude-sonnet-4-6", "stdout {\"block\":true}\n"),
        ("grok", "grok-4", "stdout {\"block\":true}\n"),
        ("agy", "gemini-3.7-flash", "stdout {\"block\":true}\n"),
    ];
    let system = format!("Classify the response.\n\n{JSON_INSTRUCTION}");
    for (provider, model, steps) in rows {
        let fixture = Fixture::new(provider, &format!("launch *\n{steps}exit 0\n"));
        let object = fixture
            .service
            .generate_json(TextGenerationRequest {
                provider: Some(provider.into()),
                model: Some(model.into()),
                prompt: PROMPT.into(),
                system_prompt: Some("Classify the response.".into()),
                ..Default::default()
            })
            .await
            .unwrap_or_else(|error| panic!("{provider} JSON generation: {error:?}"));
        assert_eq!(object.get("block"), Some(&Value::Bool(true)), "{provider}");
        let record = fixture.record();
        if provider == "codex" {
            let stdin = String::from_utf8(record.stdin.expect("Codex prompt over stdin"))
                .expect("UTF-8 prompt");
            assert!(stdin.contains(&system));
            assert!(stdin.ends_with(PROMPT));
        } else {
            assert!(
                record
                    .argv
                    .iter()
                    .filter_map(|arg| arg.to_str())
                    .any(|arg| arg.contains(&system) && arg.ends_with(PROMPT)),
                "{provider} prompt argument"
            );
        }
    }
}

#[tokio::test]
async fn cli_json_accepts_one_fenced_object() {
    let fixture = Fixture::new(
        "agy",
        "launch *\nstdout ```json\nstdout {\"block\":false}\nstdout ```\nexit 0\n",
    );
    let object = fixture
        .service
        .generate_json(agy_json_request())
        .await
        .expect("fenced object");
    assert_eq!(object.get("block"), Some(&Value::Bool(false)));
}

#[tokio::test]
async fn cli_json_outcome_preserves_the_first_valid_non_object() {
    use gobby_ai::llm::generation::{JsonGenerationOutcome, JsonReplyKind};

    let fixture = Fixture::new("agy", "launch *\nstdout [true]\nexit 0\n");
    let result = fixture
        .service
        .generate_json_outcome(agy_json_request())
        .await;
    assert_eq!(
        result.expect("typed non-object outcome"),
        JsonGenerationOutcome::NonObject(JsonReplyKind::Array)
    );
}

#[tokio::test]
async fn cli_json_rejects_prose_multiple_objects_and_fenced_non_objects() {
    for script in [
        "stdout private-marker {\"block\":true} trailing prose\n",
        "stdout {\"private-marker\":true} {\"block\":true}\n",
        "stdout ```json\nstdout [\"private-marker\"]\nstdout ```\n",
    ] {
        let fixture = Fixture::new("agy", &format!("launch *\n{script}exit 0\n"));
        let error = fixture
            .service
            .generate_json(agy_json_request())
            .await
            .expect_err("reply refused");
        assert!(!format!("{error:?}").contains("private-marker"));
        fixture.record();
    }
}

#[tokio::test]
async fn cli_json_checked_advances_after_a_refused_object() {
    let fixture = Fixture::new(
        "agy",
        "launch 1\nstdout {\"block\":\"wrong type\"}\nexit 0\nlaunch 2\nstdout {\"block\":true}\nexit 0\n",
    );
    let request = TextGenerationRequest {
        candidates: vec![
            json!("agy/gemini-3.7-flash"),
            json!("agy/gemini-3.7-flash-low"),
        ],
        provider: None,
        model: None,
        ..agy_json_request()
    };
    let object = fixture
        .service
        .generate_json_checked(request, |object| {
            object
                .get("block")
                .and_then(Value::as_bool)
                .map(|_| ())
                .ok_or_else(|| "block must be a boolean".to_owned())
        })
        .await
        .expect("second candidate passes the check");
    assert_eq!(object.get("block"), Some(&Value::Bool(true)));
}

#[tokio::test]
async fn cli_json_deadline_skips_do_not_open_the_provider_breaker() {
    let fixture = Fixture::new("agy", "launch *\nstdout {\"block\":true}\nexit 0\n");
    let now = tokio::time::Instant::now();
    for _ in 0..12 {
        let error = fixture
            .service
            .generate_json_before(
                agy_json_request(),
                now + Duration::from_secs(2),
                Duration::from_secs(8),
            )
            .await
            .expect_err("the hard deadline cannot accommodate CLI cleanup");
        assert!(
            matches!(error, gobby_ai::llm::GenerationError::Failed(message) if message.contains("timed out"))
        );
    }
    assert!(
        Record::read(fixture.dir.path(), 1).is_none(),
        "short calls did not launch"
    );
    let object = fixture
        .service
        .generate_json(agy_json_request())
        .await
        .expect("the breaker is still closed");
    assert_eq!(object.get("block"), Some(&Value::Bool(true)));
    fixture.record();
}

fn agy_json_request() -> TextGenerationRequest {
    TextGenerationRequest {
        provider: Some("agy".into()),
        model: Some("gemini-3.7-flash".into()),
        prompt: PROMPT.into(),
        ..Default::default()
    }
}
