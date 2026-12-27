//! Ordinary text-generation contracts against the shared synthetic CLI driver.
#![cfg(unix)]

use gobby_ai::llm::GenerationError;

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
    let fixture = Fixture::new("agy", include_str!("cli_adapters/agy_success.txt"));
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

fn grok_file_fixture(script: &str) -> Fixture {
    let fixture = Fixture::new("grok", script);
    let launcher = fixture.dir.path().join("grok");
    fs::rename(&launcher, fixture.dir.path().join("recorder")).expect("move fake CLI");
    fs::write(
        &launcher,
        r#"#!/bin/sh
fixture_dir=${0%/*}
printf '%s\n' "$$" > "$fixture_dir/child.pid" || exit 92
previous=
for argument do
    if [ "$previous" = --prompt-file ]; then
        /bin/cat "$argument" > "$fixture_dir/received" || exit 90
        /bin/ls -ld "$argument" "${argument%/*}" > "$fixture_dir/modes" || exit 91
        break
    fi
    previous=$argument
done
exec "$fixture_dir/recorder" "$@"
"#,
    )
    .expect("write synthetic prompt recorder");
    fs::set_permissions(launcher, Permissions::from_mode(0o700)).expect("make fake CLI executable");
    fixture
}

fn assert_grok_file_receipt(fixture: &Fixture, expected: &str) {
    let record = fixture.record();
    let path = record
        .argv
        .windows(2)
        .find_map(|args| (args[0] == "--prompt-file").then(|| Path::new(&args[1])))
        .expect("Grok received a file path");
    let without_private = |path: &Path| {
        path.strip_prefix("/private")
            .or_else(|_| path.strip_prefix("/"))
            .unwrap_or(path)
            .to_path_buf()
    };
    assert_eq!(
        path.parent().map(without_private),
        Some(without_private(&record.cwd))
    );
    assert!(!path.exists(), "the prompt file was removed");
    assert_prompt_not_in_environment(&record);
    assert!(
        record
            .argv
            .iter()
            .all(|arg| !arg.to_string_lossy().contains(PROMPT))
    );
    let received = fs::read(fixture.dir.path().join("received")).expect("recorded file bytes");
    assert!(
        received == expected.as_bytes(),
        "the CLI read the whole composed prompt"
    );
    let modes = fs::read_to_string(fixture.dir.path().join("modes")).expect("recorded modes");
    assert!(
        modes.lines().any(|line| line.starts_with("-rw-------")),
        "file mode 0600"
    );
    assert!(
        modes.lines().any(|line| line.starts_with("drwx------")),
        "directory mode 0700"
    );
}

fn adapter_request(provider: &str, model: &str) -> TextGenerationRequest {
    TextGenerationRequest {
        provider: Some(provider.into()),
        model: Some(model.into()),
        prompt: PROMPT.into(),
        ..Default::default()
    }
}

fn assert_private_failure(result: Result<TextGenerationResult, GenerationError>) {
    let Err(GenerationError::Failed(message)) = result else {
        panic!("expected a generation failure");
    };
    assert!(!message.contains(PROMPT), "the failure omitted the prompt");
}

#[tokio::test]
async fn grok_private_prompt_file_is_removed_on_success() {
    let fixture = grok_file_fixture("launch *\nstdout The synthetic fixture is ready.\nexit 0\n");
    fixture.generate("grok", "grok-4", None).await;
    assert_grok_file_receipt(&fixture, &composed_prompt());
    assert!(!fixture.record().cwd.exists(), "private directory removed");
}

#[tokio::test]
async fn grok_private_prompt_file_is_removed_on_nonzero_exit() {
    let fixture = grok_file_fixture(concat!(
        "launch *\nstderr unknown argument --prompt-file: Describe the synthetic fixture.\n",
        "exit 3\n",
    ));
    let result = fixture
        .service
        .generate_result(adapter_request("grok", "grok-4"))
        .await;
    assert_private_failure(result);
    assert_grok_file_receipt(&fixture, &composed_prompt());
    assert!(
        Record::read(fixture.dir.path(), 2).is_none(),
        "no argv fallback"
    );
}

#[tokio::test]
async fn grok_private_prompt_file_is_removed_on_timeout() {
    let fixture = grok_file_fixture("launch *\nhang\n");
    let mut request = adapter_request("grok", "grok-4");
    request.cli_candidate_timeout_seconds = Some(2.0);
    let result = fixture.service.generate_result(request).await;
    assert_private_failure(result);
    assert_grok_file_receipt(&fixture, &composed_prompt());
    assert!(!fixture.record().cwd.exists(), "private directory removed");
}

#[tokio::test]
async fn grok_private_prompt_file_is_removed_on_total_timeout() {
    let fixture = grok_file_fixture("launch *\nhang\n");
    let mut request = adapter_request("grok", "grok-4");
    request.total_timeout_seconds = Some(2.0);
    let result = fixture.service.generate_result(request).await;
    assert_private_failure(result);
    assert_grok_file_receipt(&fixture, &composed_prompt());
    assert!(!fixture.record().cwd.exists(), "private directory removed");
}

#[tokio::test]
async fn dropping_grok_generation_removes_the_prompt_and_stops_the_child() {
    let fixture = grok_file_fixture("launch *\nhang\n");
    let record = {
        let generate = fixture
            .service
            .generate_result(adapter_request("grok", "grok-4"));
        tokio::pin!(generate);
        let launched = async {
            let mut poll = tokio::time::interval(Duration::from_millis(10));
            loop {
                poll.tick().await;
                if let Some(record) = Record::read(fixture.dir.path(), 1) {
                    break record;
                }
            }
        };
        tokio::select! {
            record = tokio::time::timeout(Duration::from_secs(5), launched) => record.expect("child launched"),
            _ = &mut generate => panic!("Grok exited before the caller dropped the future"),
        }
    };
    let pid =
        fs::read_to_string(fixture.dir.path().join("child.pid")).expect("fake CLI process id");
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut poll = tokio::time::interval(Duration::from_millis(10));
        loop {
            poll.tick().await;
            let output = std::process::Command::new("/bin/ps")
                .args(["-o", "stat=", "-p", pid.trim()])
                .output()
                .expect("check the fake CLI process");
            let stopped = !output.status.success()
                || String::from_utf8_lossy(&output.stdout)
                    .trim_start()
                    .starts_with('Z');
            if stopped && !record.cwd.exists() {
                break;
            }
        }
    })
    .await
    .expect("dropped generation stopped its child");
    assert_grok_file_receipt(&fixture, &composed_prompt());
    assert!(!record.cwd.exists(), "the private directory was removed");
}

#[tokio::test]
async fn agy_invalid_result_stream_fails_without_echoing_prompt() {
    for output in [
        format!(r#"{{"event":"error","error":"{PROMPT}"}}"#),
        format!(r#"{{"event":"result","result":{{"status":"SUCCESS","error":"{PROMPT}"}}}}"#),
        format!(r#"{{"event":"result","result":{{"status":"ERROR","response":"{PROMPT}"}}}}"#),
        format!(r#"{{"event":"step_update","step_update":{{"text_delta":"{PROMPT}"}}}}"#),
        format!(r#"{{"event":"result","broken":"{PROMPT}""#),
    ] {
        let script = format!("launch *\nread-stdin\nstdout {output}\nexit 0\n");
        let fixture = Fixture::new("agy", &script);
        let result = fixture
            .service
            .generate_result(adapter_request("agy", "gemini-3.7-flash"))
            .await;
        let Err(GenerationError::Failed(message)) = result else {
            panic!("invalid NDJSON must return a generation failure");
        };
        assert!(!message.contains(PROMPT), "the failure omitted the prompt");
    }
}

const AGY_SUCCESS: &str = "stdout {\"event\":\"result\",\"result\":{\"status\":\"SUCCESS\",\"response\":\"The synthetic fixture is ready.\"}}";

#[tokio::test]
async fn stdin_adapters_pass_prompts_larger_than_the_argument_limit() {
    let large_prompt = format!("{PROMPT}\n{}", "…\n".repeat(2 * 1024 * 1024));
    for (provider, model, output) in [
        (
            "droid",
            "claude-sonnet-4-6",
            "stdout The synthetic fixture is ready.",
        ),
        ("agy", "gemini-3.7-flash", AGY_SUCCESS),
    ] {
        let fixture = Fixture::new(
            provider,
            &format!("launch *\nread-stdin\n{output}\nexit 0\n"),
        );
        let mut request = adapter_request(provider, model);
        request.system_prompt = Some("Synthetic system text".into());
        request.prompt = large_prompt.clone();
        let result = fixture.service.generate_result(request).await;
        assert!(
            result.is_ok_and(|reply| reply.text == ANSWER),
            "{provider} generated from stdin"
        );
        let record = fixture.record();
        assert!(
            record
                .argv
                .iter()
                .all(|arg| !arg.to_string_lossy().contains(PROMPT))
        );
        assert_prompt_not_in_environment(&record);
        let stdin = record.stdin.as_deref().expect("fake CLI read stdin to EOF");
        if provider == "agy" {
            let body: Value = serde_json::from_slice(stdin).expect("one AGY user message");
            let composed = composed_prompt().replace(PROMPT, &large_prompt);
            assert!(
                body["message"]["content"].as_str()
                    == Some(format!("Synthetic system text\n\n{composed}").as_str())
            );
        } else {
            assert!(stdin == format!("Synthetic system text\n\n{large_prompt}").as_bytes());
        }
    }
}

#[tokio::test]
async fn stdin_adapters_fail_when_the_cli_exits_without_reading() {
    for (provider, model, output) in [
        (
            "droid",
            "claude-sonnet-4-6",
            "stdout The synthetic fixture is ready.",
        ),
        ("agy", "gemini-3.7-flash", AGY_SUCCESS),
    ] {
        let fixture = Fixture::new(provider, &format!("launch *\n{output}\nexit 0\n"));
        let mut request = adapter_request(provider, model);
        request.prompt = format!("{PROMPT}\n{}", "input".repeat(20_000));
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            fixture.service.generate_result(request),
        )
        .await
        .expect("exiting CLI settles promptly");
        assert_private_failure(result);
        let record = fixture.record();
        assert!(
            record
                .argv
                .iter()
                .all(|arg| !arg.to_string_lossy().contains(PROMPT))
        );
    }
}

const JSON_INSTRUCTION: &str = "Respond with a single valid JSON object. Do not include markdown.";

fn agy_json_reply(text: &str) -> String {
    let event = json!({"event":"result", "result":{"status":"SUCCESS", "response":text}});
    format!("read-stdin\nstdout {event}\nexit 0\n")
}

#[tokio::test]
async fn cli_json_uses_existing_transport_with_a_json_system_instruction() {
    let agy_reply = agy_json_reply(r#"{"block":true}"#);
    let rows = [
        (
            "codex",
            "gpt-5",
            "read-stdin\nwrite last-message.txt {\"block\":true}\nexit 0\n",
        ),
        (
            "droid",
            "claude-sonnet-4-6",
            "read-stdin\nstdout {\"block\":true}\nexit 0\n",
        ),
        ("grok", "grok-4", "stdout {\"block\":true}\nexit 0\n"),
        ("agy", "gemini-3.7-flash", agy_reply.as_str()),
    ];
    let system = format!("Classify the response.\n\n{JSON_INSTRUCTION}");
    for (provider, model, steps) in rows {
        let script = format!("launch *\n{steps}");
        let fixture = if provider == "grok" {
            grok_file_fixture(&script)
        } else {
            Fixture::new(provider, &script)
        };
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
        match provider {
            "grok" => {
                assert_grok_file_receipt(&fixture, &format!("{system}\n\n{}", composed_prompt()));
            }
            "agy" => {
                let stdin = record.stdin.expect("AGY prompt over stdin");
                let input: Value = serde_json::from_slice(&stdin).expect("AGY user message");
                let content = input["message"]["content"].as_str().expect("AGY prompt");
                assert!(content.contains(&system) && content.ends_with(PROMPT));
            }
            _ => {
                let stdin = String::from_utf8(record.stdin.expect("JSON prompt over stdin"))
                    .expect("UTF-8 prompt");
                assert!(stdin.contains(&system) && stdin.ends_with(PROMPT));
                assert_prompt_not_in_environment(&fixture.record());
            }
        }
    }
}

#[tokio::test]
async fn cli_json_accepts_one_fenced_object() {
    let fixture = Fixture::new(
        "agy",
        &format!(
            "launch *\n{}",
            agy_json_reply("```json\n{\"block\":false}\n```")
        ),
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

    let fixture = Fixture::new("agy", &format!("launch *\n{}", agy_json_reply("[true]")));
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
    for reply in [
        "private-marker {\"block\":true} trailing prose",
        "{\"private-marker\":true} {\"block\":true}",
        "```json\n[\"private-marker\"]\n```",
    ] {
        let fixture = Fixture::new("agy", &format!("launch *\n{}", agy_json_reply(reply)));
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
        &format!(
            "launch 1\n{}launch 2\n{}",
            agy_json_reply(r#"{"block":"wrong type"}"#),
            agy_json_reply(r#"{"block":true}"#),
        ),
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
    let fixture = Fixture::new(
        "agy",
        &format!("launch *\n{}", agy_json_reply(r#"{"block":true}"#)),
    );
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
