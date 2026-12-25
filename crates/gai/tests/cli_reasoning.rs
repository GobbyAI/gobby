//! Ordinary CLI reasoning arguments against the shared synthetic driver.
#![cfg(unix)]

use std::ffi::OsString;

include!("cli_adapters/support.rs");

const AGY_SUCCESS_SCRIPT: &str = include_str!("cli_adapters/agy_success.txt");

fn assert_agy_args(record: &Record, args: &[&str]) {
    let tail: Vec<OsString> = args
        .iter()
        .copied()
        .chain([
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
        ])
        .map(OsString::from)
        .collect();
    assert!(record.argv.ends_with(&tail));
    let message: Value = serde_json::from_slice(record.stdin.as_deref().expect("AGY stdin"))
        .expect("AGY prompt message");
    assert!(message["message"]["content"].as_str() == Some(composed_prompt().as_str()));
}

async fn generate_effort(
    fixture: &Fixture,
    provider: &str,
    model: &str,
    effort: &str,
) -> TextGenerationResult {
    fixture
        .service
        .generate_result(TextGenerationRequest {
            provider: Some(provider.into()),
            model: Some(model.into()),
            prompt: PROMPT.into(),
            reasoning_effort: Some(effort.into()),
            ..Default::default()
        })
        .await
        .expect("ordinary generation succeeds")
}

#[tokio::test]
async fn codex_reasoning_effort_normalizes_and_precedes_stdin() {
    let model = "gpt-5";
    let fixture = Fixture::new(
        "codex",
        "launch *\nread-stdin\nwrite last-message.txt The synthetic fixture is ready.\nexit 0\n",
    );
    let result = generate_effort(&fixture, "codex", model, "  HIGH ").await;
    assert_eq!(result.applied_reasoning_effort.as_deref(), Some("high"));
    assert!(fixture.record().argv.ends_with(&[
        "--model".into(),
        model.into(),
        "-c".into(),
        "model_reasoning_effort=\"high\"".into(),
        "-".into(),
    ]));
}

#[tokio::test]
async fn codex_auto_effort_adds_no_argument() {
    let model = "gpt-5";
    let fixture = Fixture::new(
        "codex",
        "launch *\nread-stdin\nwrite last-message.txt The synthetic fixture is ready.\nexit 0\n",
    );
    let result = generate_effort(&fixture, "codex", model, "auto").await;
    assert_eq!(result.applied_reasoning_effort, None);
    let record = fixture.record();
    assert!(
        record
            .argv
            .ends_with(&["--model".into(), model.into(), "-".into()])
    );
    assert!(
        !record
            .argv
            .iter()
            .any(|arg| arg.to_string_lossy().starts_with("model_reasoning_effort="))
    );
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
}

#[tokio::test]
async fn codex_effort_quote_is_serialized_as_string_data() {
    let model = "gpt-5";
    let fixture = Fixture::new(
        "codex",
        "launch *\nread-stdin\nwrite last-message.txt The synthetic fixture is ready.\nexit 0\n",
    );
    let result = generate_effort(&fixture, "codex", model, "hi\"gh").await;
    assert_eq!(result.applied_reasoning_effort.as_deref(), Some("hi\"gh"));
    assert!(fixture.record().argv.ends_with(&[
        "--model".into(),
        model.into(),
        "-c".into(),
        r#"model_reasoning_effort="hi\"gh""#.into(),
        "-".into(),
    ]));
}

#[tokio::test]
async fn agy_effort_passes_through_without_model_check() {
    let fixture = Fixture::new("agy", AGY_SUCCESS_SCRIPT);
    let result = fixture
        .service
        .generate_result(TextGenerationRequest {
            provider: Some("agy".into()),
            model: Some("gemini-3.1-pro".into()),
            prompt: PROMPT.into(),
            reasoning_effort: Some("medium".into()),
            ..Default::default()
        })
        .await;
    assert!(result.is_ok());
    assert_agy_args(
        &fixture.record(),
        &["--model", "gemini-3.1-pro", "--effort", "medium"],
    );
}

#[tokio::test]
async fn codex_absent_effort_adds_no_argument() {
    let model = "gpt-5";
    let fixture = Fixture::new(
        "codex",
        "launch *\nread-stdin\nwrite last-message.txt The synthetic fixture is ready.\nexit 0\n",
    );
    fixture.generate("codex", model, None).await;
    let record = fixture.record();
    assert!(
        record
            .argv
            .ends_with(&["--model".into(), model.into(), "-".into()])
    );
    assert!(
        !record
            .argv
            .iter()
            .any(|arg| arg.to_string_lossy().starts_with("model_reasoning_effort="))
    );
}

#[tokio::test]
async fn droid_reasoning_effort_stays_in_argv() {
    let model = "claude-sonnet-4-6";
    let fixture = Fixture::new(
        "droid",
        "launch *\nread-stdin\nstdout The synthetic fixture is ready.\nexit 0\n",
    );
    let result = generate_effort(&fixture, "droid", model, "high").await;
    assert_eq!(result.applied_reasoning_effort.as_deref(), Some("high"));
    assert!(fixture.record().argv.ends_with(&[
        "--model".into(),
        model.into(),
        "--reasoning-effort".into(),
        "high".into(),
    ]));
}

#[tokio::test]
async fn grok_reasoning_effort_precedes_prompt_file() {
    let model = "grok-4";
    let fixture = Fixture::new(
        "grok",
        "launch *\nstdout The synthetic fixture is ready.\nexit 0\n",
    );
    let result = generate_effort(&fixture, "grok", model, "high").await;
    assert_eq!(result.applied_reasoning_effort.as_deref(), Some("high"));
    let record = fixture.record();
    let prompt_file = record.argv.last().expect("prompt file path");
    assert_eq!(
        Path::new(prompt_file).file_name(),
        Some(std::ffi::OsStr::new("prompt.txt"))
    );
    assert!(record.argv.ends_with(&[
        "--model".into(),
        model.into(),
        "--reasoning-effort".into(),
        "high".into(),
        "--prompt-file".into(),
        prompt_file.clone(),
    ]));
}

#[tokio::test]
async fn agy_reasoning_effort_passes_through() {
    let model = "gemini-3.7-flash";
    let fixture = Fixture::new("agy", AGY_SUCCESS_SCRIPT);
    let result = generate_effort(&fixture, "agy", model, "high").await;
    assert_eq!(result.applied_reasoning_effort.as_deref(), Some("high"));
    assert_agy_args(&fixture.record(), &["--model", model, "--effort", "high"]);
}

#[tokio::test]
async fn agy_alias_shaped_model_passes_through() {
    let model = "gemini-3.7-flash-low";
    let fixture = Fixture::new("agy", AGY_SUCCESS_SCRIPT);
    let result = fixture
        .service
        .generate_result(TextGenerationRequest {
            provider: Some("agy".into()),
            model: Some(model.into()),
            prompt: PROMPT.into(),
            ..Default::default()
        })
        .await;
    assert!(result.is_ok());
    let result = result.expect("ordinary generation succeeds");
    assert_eq!(result.model.as_deref(), Some(model));
    assert_agy_args(&fixture.record(), &["--model", model]);
}

#[tokio::test]
async fn agy_absent_and_auto_effort_add_no_flag() {
    let model = "gemini-3.7-flash";
    for effort in [None, Some("auto")] {
        let fixture = Fixture::new("agy", AGY_SUCCESS_SCRIPT);
        let result = fixture
            .service
            .generate_result(TextGenerationRequest {
                provider: Some("agy".into()),
                model: Some(model.into()),
                prompt: PROMPT.into(),
                reasoning_effort: effort.map(str::to_owned),
                ..Default::default()
            })
            .await;
        assert!(result.is_ok());
        let record = fixture.record();
        assert_agy_args(&record, &["--model", model]);
        assert!(!record.argv.iter().any(|arg| arg == "--effort"));
    }
}

#[tokio::test]
async fn agy_without_model_adds_no_model_flag() {
    let fixture = Fixture::new("agy", AGY_SUCCESS_SCRIPT);
    let result = fixture
        .service
        .generate_result(TextGenerationRequest {
            prompt: PROMPT.into(),
            ..Default::default()
        })
        .await;
    assert!(result.is_ok());
    let record = fixture.record();
    assert_eq!(
        record.argv.first(),
        Some(&fixture.dir.path().join("agy").into_os_string())
    );
    assert!(!record.argv.iter().any(|arg| arg == "--model"));
}

/// A non-zero exit is a failure naming the CLI and its exit code. Python appends the CLI's own
/// stripped stderr, else stdout (_text_generation_adapters.py:221-226 and, for Droid,
/// :696-701); the port keeps that output internal, since a child can print any credential it
/// holds (docs/port/record.md, debt:AI-1B). The failure text is never printed here.
async fn exit_message(fixture: &Fixture, provider: &str, model: &str) -> String {
    let result = fixture
        .service
        .generate_result(TextGenerationRequest {
            provider: Some(provider.into()),
            model: Some(model.into()),
            prompt: PROMPT.into(),
            ..Default::default()
        })
        .await;
    let Err(gobby_ai::llm::GenerationError::Failed(message)) = result else {
        panic!("{provider}: expected a generation failure");
    };
    message
}

#[tokio::test]
async fn agy_cli_refusal_surfaces_as_generation_error() {
    let fixture = Fixture::new("agy", "launch *\nstderr Synthetic model refused.\nexit 2\n");
    assert!(
        exit_message(&fixture, "agy", "gemini-3.7-flash").await
            == "Antigravity CLI failed with exit code 2"
    );
}

#[tokio::test]
async fn grok_exit_message_omits_stderr_and_stdout() {
    let fixture = Fixture::new(
        "grok",
        "launch *\nstdout Synthetic progress.\nstderr Synthetic grok refusal.\nexit 3\n",
    );
    assert!(exit_message(&fixture, "grok", "grok-4").await == "Grok CLI failed with exit code 3");
}

#[tokio::test]
async fn grok_exit_without_output_names_the_cli_and_exit_code() {
    let fixture = Fixture::new("grok", "launch *\nexit 3\n");
    assert!(exit_message(&fixture, "grok", "grok-4").await == "Grok CLI failed with exit code 3");
}

#[tokio::test]
async fn codex_exit_message_omits_stdout() {
    let fixture = Fixture::new(
        "codex",
        "launch *\nread-stdin\nstdout Synthetic codex refusal.\nexit 4\n",
    );
    assert!(exit_message(&fixture, "codex", "gpt-5").await == "Codex CLI failed with exit code 4");
}

#[tokio::test]
async fn droid_exit_message_uses_droid_exec_form() {
    let fixture = Fixture::new(
        "droid",
        "launch *\nstderr Synthetic droid refusal.\nexit 5\n",
    );
    assert!(
        exit_message(&fixture, "droid", "claude-sonnet-4-6").await
            == "Droid exec failed with exit code 5"
    );
}

#[tokio::test]
async fn droid_auth_exit_message_follows_factory_key_environment() {
    // The service reads the test process's FACTORY_API_KEY, so the expected text follows it:
    // Python appends the hint to an auth-looking exit exactly when the key is absent or empty
    // (:699-700).
    const HINT: &str = "Droid ran in an isolated temporary home; set FACTORY_API_KEY for headless \
                        auth without reusing your real Droid session state.";
    let hint_due = std::env::var_os("FACTORY_API_KEY").is_none_or(|key| key.is_empty());
    let expected = if hint_due {
        format!("Droid exec failed with exit code 1. {HINT}")
    } else {
        "Droid exec failed with exit code 1".to_owned()
    };
    let fixture = Fixture::new(
        "droid",
        "launch *\nstderr Error: 401 Unauthorized\nexit 1\n",
    );
    assert!(exit_message(&fixture, "droid", "claude-sonnet-4-6").await == expected);
}

/// Not in Python: the endpoint key is the one credential Gobby places in a child's environment,
/// and the child's output, which here carries it, never reaches the exit message
/// (docs/port/record.md, debt:AI-1B). The CLI writes the generated key twice on `stream`, then
/// exits 1.
async fn endpoint_exit_message(stream: &str) -> String {
    const ENDPOINT: &str = "synthetic-endpoint";
    let key = format!("synthetic-endpoint-credential-{}", std::process::id());
    let prefix = format!("ai.generation.endpoints.{ENDPOINT}");
    let fixture = Fixture::with_values(
        "codex",
        &format!("launch *\nread-stdin\n{stream} rejected {key}, then {key} again\nexit 1\n"),
        json!({
            (format!("{prefix}.api_base")): "https://synthetic-endpoint.example.test/v1",
            (format!("{prefix}.wire_api")): "responses",
            (format!("{prefix}.model")): "synthetic-endpoint-model",
            (format!("{prefix}.api_key")): key,
        }),
    );
    exit_message(
        &fixture,
        &format!("endpoint:{ENDPOINT}"),
        "synthetic-endpoint-model",
    )
    .await
}

#[tokio::test]
async fn codex_responses_endpoint_exit_message_omits_endpoint_key_on_stderr() {
    assert!(endpoint_exit_message("stderr").await == "Codex CLI failed with exit code 1");
}

#[tokio::test]
async fn codex_responses_endpoint_exit_message_omits_endpoint_key_on_stdout() {
    assert!(endpoint_exit_message("stdout").await == "Codex CLI failed with exit code 1");
}

fn droid_effort_request(effort: &str) -> TextGenerationRequest {
    TextGenerationRequest {
        provider: Some("droid".into()),
        model: Some("claude-sonnet-4-6".into()),
        prompt: PROMPT.into(),
        reasoning_effort: Some(effort.into()),
        ..Default::default()
    }
}

#[tokio::test]
async fn leading_dash_effort_is_refused_before_launch() {
    let fixture = Fixture::new(
        "droid",
        "launch *\nstdout The synthetic fixture is ready.\nexit 0\n",
    );
    let result = fixture
        .service
        .generate_result(droid_effort_request("-high"))
        .await;
    assert!(matches!(
        result,
        Err(gobby_ai::llm::GenerationError::ReasoningRejected(message))
            if message == "Invalid reasoning_effort for provider 'droid'"
    ));
    assert!(Record::read(fixture.dir.path(), 1).is_none());
}

#[tokio::test]
async fn nul_effort_is_refused_before_launch() {
    let fixture = Fixture::new(
        "droid",
        "launch *\nstdout The synthetic fixture is ready.\nexit 0\n",
    );
    let result = fixture
        .service
        .generate_result(droid_effort_request("hi\0gh"))
        .await;
    assert!(matches!(
        result,
        Err(gobby_ai::llm::GenerationError::ReasoningRejected(message))
            if message == "Invalid reasoning_effort for provider 'droid'"
    ));
    assert!(Record::read(fixture.dir.path(), 1).is_none());
}

// Not in Python, which hands the caller's model to the CLI unchecked: a model that could read
// as a CLI option, or that no argv can carry, is refused before launch (docs/port/record.md,
// debt:AI-1B).
async fn launch_record_for_refused_model(provider: &'static str, model: &str) -> Option<Record> {
    let fixture = Fixture::new(
        provider,
        "launch *\nstdout The synthetic fixture is ready.\nexit 0\n",
    );
    let result = fixture
        .service
        .generate_result(TextGenerationRequest {
            provider: Some(provider.into()),
            model: Some(model.into()),
            prompt: PROMPT.into(),
            ..Default::default()
        })
        .await;
    let expected = format!("Invalid model for provider '{provider}'");
    assert!(
        matches!(&result, Err(gobby_ai::llm::GenerationError::Rejected(message)) if *message == expected),
        "{provider}: {result:?}"
    );
    Record::read(fixture.dir.path(), 1)
}

#[tokio::test]
async fn claude_leading_dash_model_is_refused_before_launch() {
    assert!(
        launch_record_for_refused_model("claude", "-sonnet")
            .await
            .is_none()
    );
}

#[tokio::test]
async fn claude_nul_model_is_refused_before_launch() {
    assert!(
        launch_record_for_refused_model("claude", "son\0net")
            .await
            .is_none()
    );
}

#[tokio::test]
async fn codex_leading_dash_model_is_refused_before_launch() {
    assert!(
        launch_record_for_refused_model("codex", "-gpt-5")
            .await
            .is_none()
    );
}

#[tokio::test]
async fn codex_nul_model_is_refused_before_launch() {
    assert!(
        launch_record_for_refused_model("codex", "gpt\0-5")
            .await
            .is_none()
    );
}

#[tokio::test]
async fn droid_leading_dash_model_is_refused_before_launch() {
    assert!(
        launch_record_for_refused_model("droid", "-claude-sonnet-4-6")
            .await
            .is_none()
    );
}

#[tokio::test]
async fn droid_nul_model_is_refused_before_launch() {
    assert!(
        launch_record_for_refused_model("droid", "claude\0-sonnet-4-6")
            .await
            .is_none()
    );
}

#[tokio::test]
async fn grok_leading_dash_model_is_refused_before_launch() {
    assert!(
        launch_record_for_refused_model("grok", "-grok-4")
            .await
            .is_none()
    );
}

#[tokio::test]
async fn grok_nul_model_is_refused_before_launch() {
    assert!(
        launch_record_for_refused_model("grok", "grok\0-4")
            .await
            .is_none()
    );
}

#[tokio::test]
async fn agy_leading_dash_model_is_refused_before_launch() {
    assert!(
        launch_record_for_refused_model("agy", "-gemini-3.7-flash")
            .await
            .is_none()
    );
}

#[tokio::test]
async fn agy_nul_model_is_refused_before_launch() {
    assert!(
        launch_record_for_refused_model("agy", "gemini\0-3.7-flash")
            .await
            .is_none()
    );
}

#[tokio::test]
async fn codex_responses_endpoint_leading_dash_model_launches_inside_config_value() {
    // Python: the endpoint path carries its configured model JSON-encoded inside a `-c` value
    // (src/gobby/ai/_text_generation_adapters.py:458-466), where a leading dash reads as no
    // option, so the model guard on the `--model` element does not reach it.
    const ENDPOINT: &str = "synthetic-endpoint";
    const MODEL: &str = "-synthetic-endpoint-model";
    let prefix = format!("ai.generation.endpoints.{ENDPOINT}");
    let fixture = Fixture::with_values(
        "codex",
        "launch *\nread-stdin\nwrite last-message.txt The synthetic fixture is ready.\nexit 0\n",
        json!({
            (format!("{prefix}.api_base")): "https://synthetic-endpoint.example.test/v1",
            (format!("{prefix}.wire_api")): "responses",
            (format!("{prefix}.model")): MODEL,
            (format!("{prefix}.api_key")): "synthetic-endpoint-credential",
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
    assert!(result.is_ok(), "{result:?}");
    let record = fixture.record();
    assert!(
        record
            .argv
            .iter()
            .any(|arg| arg.to_str() == Some(format!("model=\"{MODEL}\"").as_str()))
    );
    assert!(!record.argv.iter().any(|arg| arg == MODEL));
}
