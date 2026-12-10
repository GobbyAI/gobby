//! Ordinary CLI reasoning arguments against the shared synthetic driver.
#![cfg(unix)]

include!("cli_adapters/support.rs");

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
async fn agy_unsupported_effort_is_refused_before_launch() {
    let fixture = Fixture::new(
        "agy",
        "launch *\nstdout The synthetic fixture is ready.\nexit 0\n",
    );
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
    assert!(
        matches!(result, Err(gobby_ai::llm::GenerationError::ReasoningRejected(message)) if message == "Unsupported Antigravity reasoning_effort 'medium' for model 'gemini-3.1-pro'; accepted: high, low")
    );
    assert!(Record::read(fixture.dir.path(), 1).is_none());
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
async fn droid_reasoning_effort_precedes_prompt() {
    let model = "claude-sonnet-4-6";
    let fixture = Fixture::new(
        "droid",
        "launch *\nstdout The synthetic fixture is ready.\nexit 0\n",
    );
    let result = generate_effort(&fixture, "droid", model, "high").await;
    assert_eq!(result.applied_reasoning_effort.as_deref(), Some("high"));
    assert!(fixture.record().argv.ends_with(&[
        "--model".into(),
        model.into(),
        "--reasoning-effort".into(),
        "high".into(),
        PROMPT.into(),
    ]));
}

#[tokio::test]
async fn grok_reasoning_effort_precedes_single_prompt() {
    let model = "grok-4";
    let fixture = Fixture::new(
        "grok",
        "launch *\nstdout The synthetic fixture is ready.\nexit 0\n",
    );
    let result = generate_effort(&fixture, "grok", model, "high").await;
    assert_eq!(result.applied_reasoning_effort.as_deref(), Some("high"));
    assert!(fixture.record().argv.ends_with(&[
        "--model".into(),
        model.into(),
        "--reasoning-effort".into(),
        "high".into(),
        "--single".into(),
        composed_prompt().into(),
    ]));
}

#[tokio::test]
async fn agy_reasoning_effort_selects_display_model() {
    let model = "gemini-3.7-flash";
    let fixture = Fixture::new(
        "agy",
        "launch *\nstdout The synthetic fixture is ready.\nexit 0\n",
    );
    let result = generate_effort(&fixture, "agy", model, "high").await;
    assert_eq!(result.applied_reasoning_effort.as_deref(), Some("high"));
    assert!(fixture.record().argv.ends_with(&[
        "--model".into(),
        "Gemini 3.7 Flash (High)".into(),
        "--print".into(),
        composed_prompt().into(),
    ]));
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
