//! The Claude initialize exchange and retries against the shared synthetic CLI driver.
#![cfg(unix)]
// The shared support carries the directive prompt helper that only the ordinary target uses.
#![allow(dead_code)]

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
    assert_eq!(
        fixture.launches(),
        1,
        "an unmet initialize stage is not retried"
    );
}

// Python: src/gobby/llm/claude_sdk.py:162 passes max_retries=3 into retry_async
// (src/gobby/llm/claude_runtime.py:143-165); is_transient_error (:39-53) stops on permanent text.
const INITIALIZED: &str = "reply-json {\"type\":\"control_response\",\"response\":{\"subtype\":\"success\",\"request_id\":\"$request_id\",\"response\":{}}}";

#[tokio::test]
async fn claude_json_checks_streaming_text_against_the_caller_schema() {
    let reply = json!({"type": "result", "subtype": "success", "result": "{\"block\":true}"});
    let fixture = Fixture::new(
        "claude",
        &format!("launch *\n{INITIALIZED}\nstdout {reply}\nread-stdin\nexit 0\n"),
    );
    let request = TextGenerationRequest {
        provider: Some("claude".into()),
        model: Some("claude-sonnet-4-6".into()),
        prompt: PROMPT.into(),
        ..Default::default()
    };
    let object = fixture
        .service
        .generate_json_checked(request.clone(), |object| {
            object
                .get("block")
                .and_then(Value::as_bool)
                .map(|_| ())
                .ok_or_else(|| "expected boolean block field".into())
        })
        .await
        .expect("object extracted from Claude result frame");
    assert_eq!(object.get("block"), Some(&Value::Bool(true)));
    let record = fixture.record();
    assert!(
        record
            .argv
            .windows(2)
            .any(|args| args[0] == "--system-prompt"
                && args[1] == "Respond with a single valid JSON object. Do not include markdown.")
    );
    let rejected = fixture
        .service
        .generate_json_checked(request, |_| Err("fixture rejects this object".into()))
        .await;
    let gobby_ai::llm::GenerationError::Failed(message) =
        rejected.expect_err("local schema refusal")
    else {
        panic!("expected a failed generation after local schema refusal");
    };
    assert!(message.contains("fixture rejects this object"));
}

fn failing_launch(stderr: &str) -> String {
    format!("{INITIALIZED}\nstderr {stderr}\nexit 1\n")
}

impl Fixture {
    fn launches(&self) -> usize {
        (1..)
            .take_while(|&launch| Record::read(self.dir.path(), launch).is_some())
            .count()
    }

    async fn generate_claude(
        &self,
    ) -> Result<TextGenerationResult, gobby_ai::llm::GenerationError> {
        self.service
            .generate_result(TextGenerationRequest {
                provider: Some("claude".into()),
                model: Some("claude-sonnet-4-6".into()),
                prompt: PROMPT.into(),
                ..Default::default()
            })
            .await
    }
}

#[tokio::test]
async fn claude_retries_a_transient_failure_once_then_succeeds() {
    let fixture = Fixture::new(
        "claude",
        &format!(
            "launch 1\n{}launch *\n{INITIALIZED}\nstdout {{\"type\":\"result\",\"subtype\":\"success\",\"result\":\"{ANSWER}\"}}\nread-stdin\nexit 0\n",
            failing_launch("temporary provider failure"),
        ),
    );
    let result = fixture.generate_claude().await;
    assert!(
        result.is_ok_and(|result| result.text == ANSWER),
        "the second launch answers"
    );
    assert_eq!(fixture.launches(), 2);
}

#[tokio::test]
async fn claude_does_not_retry_a_permanent_failure() {
    let fixture = Fixture::new(
        "claude",
        &format!("launch *\n{}", failing_launch("HTTP 401 from provider")),
    );
    assert!(
        fixture.generate_claude().await.is_err(),
        "a permanent failure surfaces"
    );
    assert_eq!(fixture.launches(), 1);
}

#[tokio::test]
async fn claude_stops_after_three_transient_failures() {
    let fixture = Fixture::new(
        "claude",
        &format!("launch *\n{}", failing_launch("temporary provider failure")),
    );
    assert!(
        fixture.generate_claude().await.is_err(),
        "the last failure surfaces"
    );
    assert_eq!(fixture.launches(), 3);
}
