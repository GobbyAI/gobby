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
