use std::path::Path;

use gobby_ai::llm::tools::ToolRuntime;
use gobby_core::ai::generation::{ToolCall, ToolExecutor, ToolLoopLimits, ToolPolicy};
use gobby_core::child::ProviderEnvironment;
use serde_json::{Value, json};

fn policy(cli: &str, tools: &[&str], allow_mutation: bool) -> ToolPolicy {
    ToolPolicy {
        cli: cli.into(),
        tools: tools.iter().map(|name| (*name).into()).collect(),
        allow_mutation,
    }
}

fn runtime(
    policy: ToolPolicy,
    project: &Path,
    limits: ToolLoopLimits,
    environment: ProviderEnvironment,
) -> Result<ToolRuntime, gobby_core::ai::generation::ToolError> {
    ToolRuntime::new(policy, project.to_owned(), limits, environment)
}

fn call(name: &str, arguments: Value) -> ToolCall {
    ToolCall {
        id: "call-1".into(),
        name: name.into(),
        arguments,
    }
}

#[test]
fn policy_matches_python() {
    let project = tempfile::tempdir().unwrap();
    let construct = |policy| {
        runtime(
            policy,
            project.path(),
            ToolLoopLimits::default(),
            Default::default(),
        )
    };
    let allowed = construct(policy("gcode", &["search-symbol", "graph"], false)).unwrap();
    let schemas = allowed.schemas();
    assert_eq!(
        schemas.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
        ["gcode_search_symbol", "gcode_graph"]
    );
    assert_eq!(
        schemas[0].parameters["properties"]["args"]["items"]["type"],
        "string"
    );
    for denied in [
        policy("other", &["search"], false),
        policy("gcode", &[], false),
        policy("gcode", &["search"], true),
        policy("gcode", &["index"], false),
        policy("gcode", &["unknown"], false),
        policy("gcode", &["search;"], false),
    ] {
        assert!(construct(denied).is_err());
    }
    for metacharacter in [';', '&', '|', '`', '$', '<', '>', '\n', '\r', '\0'] {
        assert!(
            allowed
                .execute(&call(
                    "gcode_search_symbol",
                    json!({"args": [format!("query{metacharacter}")]})
                ))
                .is_err()
        );
    }
    assert!(
        allowed
            .execute(&call("gcode_graph", json!({"args": ["index"]})))
            .is_err()
    );
    assert!(
        allowed
            .execute(&call("gcode_search", json!({"args": ["symbol"]})))
            .is_err()
    );
    assert!(
        allowed
            .execute(&call("gcode_search_symbol", json!({"args": "symbol"})))
            .is_err()
    );
}

#[cfg(unix)]
fn fake_runtime(project: &Path, script: &str, limits: ToolLoopLimits) -> ToolRuntime {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    let bin = project.join("test-bin");
    fs::create_dir(&bin).unwrap();
    let executable = bin.join("gcode");
    fs::write(&executable, format!("#!/bin/sh\n{script}")).unwrap();
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();

    let environment = ProviderEnvironment::from([
        ("PATH".into(), bin.into_os_string()),
        ("TOOL_TEST_ENV".into(), "preserved".into()),
        ("DATABASE_URL".into(), "fixture-only".into()),
        ("GCODE_DATABASE_URL".into(), "fixture-only".into()),
        ("GOBBY_POSTGRES_DSN".into(), "fixture-only".into()),
        ("GOBBY_DATABASE_URL".into(), "fixture-only".into()),
    ]);
    runtime(
        policy("gcode", &["search", "graph"], false),
        project,
        limits,
        environment,
    )
    .unwrap()
}

#[cfg(unix)]
#[test]
fn gcode_execution_matches_python() {
    let project = tempfile::tempdir().unwrap();
    std::fs::write(project.path().join("cwd-marker"), "authorized cwd\n").unwrap();
    let script = r#"
IFS= read -r marker < cwd-marker || exit 91
printf '%s\n' "$marker" "$TOOL_TEST_ENV"
printf 'database env:%s%s%s%s\n' "${DATABASE_URL+x}" "${GCODE_DATABASE_URL+x}" "${GOBBY_POSTGRES_DSN+x}" "${GOBBY_DATABASE_URL+x}"
printf '<%s>\n' "$@"
"#;
    let runtime = fake_runtime(project.path(), script, ToolLoopLimits::default());
    let result = runtime.execute(&call(
        "gcode_search",
        json!({"args": ["two words", "*.rs"]}),
    ));
    assert_eq!(
        result.as_deref().ok(),
        Some("authorized cwd\npreserved\ndatabase env:\n<search>\n<two words>\n<*.rs>\n")
    );

    let graph = runtime.execute(&call("gcode_graph", json!({"args": ["view"]})));
    assert!(graph.is_ok_and(|output| output.ends_with("<graph>\n<view>\n")));
    let foreign = tempfile::tempdir().unwrap();
    for args in [
        json!(["--project", foreign.path(), "query"]),
        json!([format!("--project={}", foreign.path().display()), "query"]),
    ] {
        assert!(
            runtime
                .execute(&call("gcode_search", json!({"args": args})))
                .is_err()
        );
    }
}

#[cfg(unix)]
#[test]
fn gcode_output_caps_match_python() {
    let project = tempfile::tempdir().unwrap();
    let script = r#"
case "$2" in
  stdout) printf '%4095s\303\251Z' ' ' ;;
  stderr) printf 'omitted%2044sTAIL' ' ' >&2; exit 7 ;;
esac
"#;
    let limits = ToolLoopLimits {
        max_bytes_per_tool_result: 4096,
        ..ToolLoopLimits::default()
    };
    let runtime = fake_runtime(project.path(), script, limits);
    let stdout = runtime.execute(&call("gcode_search", json!({"args": ["stdout"]})));
    assert_eq!(
        stdout.as_deref().ok(),
        Some(format!("{}\n", " ".repeat(4095)).as_str())
    );

    let stderr = runtime.execute(&call("gcode_search", json!({"args": ["stderr"]})));
    let expected = format!(
        "[exit 7: {}TAIL\n[stderr: last 2048 of 2055 bytes (cap 2048)]]",
        " ".repeat(2044)
    );
    assert_eq!(stderr.as_deref().ok(), Some(expected.as_str()));
}

#[cfg(unix)]
#[test]
fn gcode_timeout_matches_python() {
    let project = tempfile::tempdir().unwrap();
    let script = "printf '%s\\n' \"$$\" > child-pid\nexec /bin/sleep 5\n";
    let limits = ToolLoopLimits {
        tool_timeout_seconds: 1,
        ..ToolLoopLimits::default()
    };
    let runtime = fake_runtime(project.path(), script, limits);
    let output = runtime.execute(&call("gcode_search", json!({"args": ["query"]})));
    assert_eq!(
        output.as_deref().ok(),
        Some("[error: tool timed out after 1s]")
    );

    let pid = std::fs::read_to_string(project.path().join("child-pid")).unwrap();
    let probe = std::process::Command::new("/bin/kill")
        .args(["-0", pid.trim()])
        .output()
        .unwrap();
    assert!(
        !probe.status.success(),
        "tool process {pid} survived timeout"
    );
}

mod endpoint {
    use std::collections::VecDeque;
    use std::future;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use gobby_ai::llm::endpoint_chat::run_endpoint_tool_loop;
    use gobby_core::ai::generation::{
        ChatMessage, StopReason, ToolCall, ToolError, ToolExecutor, ToolLoopLimits, ToolSchema,
    };
    use gobby_core::ai_types::AiError;
    use serde_json::{Value, json};

    struct Lookup;

    impl ToolExecutor for Lookup {
        fn schemas(&self) -> Vec<ToolSchema> {
            vec![ToolSchema {
                name: "lookup".into(),
                description: "Search the synthetic catalog".into(),
                parameters: json!({"type": "object"}),
            }]
        }

        fn execute(&self, call: &ToolCall) -> Result<String, ToolError> {
            let term = call.arguments["term"]
                .as_str()
                .ok_or_else(|| ToolError::new("missing lookup term"))?;
            Ok(format!("catalog result for {term}"))
        }
    }

    fn tool_call(id: &str) -> Value {
        json!({
            "id": id,
            "type": "function",
            "function": {"name": "lookup", "arguments": r#"{"term":"fixture"}"#}
        })
    }

    fn completion(message: Value, finish_reason: &str) -> Value {
        json!({
            "model": "fixture-model",
            "choices": [{"message": message, "finish_reason": finish_reason}],
            "usage": {"prompt_tokens": 4, "completion_tokens": 2, "total_tokens": 6}
        })
    }

    #[tokio::test]
    async fn endpoint_tool_loop_matches_python() {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&requests);
        let responses = Mutex::new(VecDeque::from([
            completion(
                json!({"role": "assistant", "content": null, "tool_calls": [tool_call("lookup-1")]}),
                "tool_calls",
            ),
            completion(
                json!({"role": "assistant", "content": "Fixture answer"}),
                "stop",
            ),
        ]));
        let send = move |body: Value| {
            captured.lock().unwrap().push(body);
            future::ready(Ok(responses.lock().unwrap().pop_front().unwrap()))
        };

        let outcome = run_endpoint_tool_loop(
            send,
            "requested-model".into(),
            Arc::new(Lookup),
            vec![
                ChatMessage::system("Use the catalog."),
                ChatMessage::user("Find the fixture."),
            ],
            ToolLoopLimits::default(),
            Some(42),
        )
        .await;
        assert_eq!(
            outcome.as_ref().map(|result| result.stop_reason),
            Ok(StopReason::Completed)
        );
        let outcome = outcome.unwrap();
        assert_eq!(outcome.content.as_deref(), Some("Fixture answer"));
        assert_eq!(outcome.observability.turns, 2);
        assert_eq!(outcome.observability.tool_call_count, 1);
        assert_eq!(outcome.observability.tool_names, ["lookup"]);
        assert_eq!(outcome.total_usage.unwrap().total_tokens, Some(12));

        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0]["model"], "requested-model");
        assert_eq!(requests[0]["max_tokens"], 42);
        assert_eq!(requests[0]["tool_choice"], "auto");
        assert_eq!(requests[0]["tools"][0]["function"]["name"], "lookup");
        assert_eq!(
            requests[0]["messages"][1],
            json!({"role": "user", "content": "Find the fixture."})
        );
        assert_eq!(requests[1]["tool_choice"], "auto");
        assert_eq!(
            requests[1]["messages"][2]["tool_calls"],
            json!([tool_call("lookup-1")])
        );
        assert_eq!(
            requests[1]["messages"][3],
            json!({"role": "tool", "tool_call_id": "lookup-1", "content": "catalog result for fixture"})
        );
    }

    #[tokio::test]
    async fn endpoint_tool_loop_accepts_a_direct_answer_with_tools() {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&requests);
        let send = move |body: Value| {
            captured.lock().unwrap().push(body);
            future::ready(Ok(completion(
                json!({"role": "assistant", "content": "Direct answer"}),
                "stop",
            )))
        };
        let outcome = run_endpoint_tool_loop(
            send,
            "fixture-model".into(),
            Arc::new(Lookup),
            vec![ChatMessage::user("A question that needs no lookup.")],
            ToolLoopLimits::default(),
            None,
        )
        .await
        .unwrap();

        assert_eq!(outcome.stop_reason, StopReason::Completed);
        assert_eq!(outcome.content.as_deref(), Some("Direct answer"));
        assert_eq!(outcome.observability.tool_call_count, 0);
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0]["tool_choice"], "auto");
        assert_eq!(requests[0]["tools"][0]["function"]["name"], "lookup");
    }

    #[tokio::test]
    async fn endpoint_tool_loop_honors_limits() {
        let defaults = ToolLoopLimits::default();
        for (limits, reason, calls) in [
            (
                ToolLoopLimits {
                    max_turns: Some(1),
                    ..defaults
                },
                StopReason::MaxTurns,
                0,
            ),
            (
                ToolLoopLimits {
                    max_tool_calls: 1,
                    ..defaults
                },
                StopReason::MaxToolCalls,
                1,
            ),
        ] {
            let response = completion(
                json!({"role": "assistant", "tool_calls": [tool_call("lookup-1"), tool_call("lookup-2")]}),
                "tool_calls",
            );
            let outcome = run_endpoint_tool_loop(
                move |_| future::ready(Ok(response.clone())),
                "fixture-model".into(),
                Arc::new(Lookup),
                vec![ChatMessage::user("Find the fixture.")],
                limits,
                None,
            )
            .await;
            assert_eq!(
                outcome.as_ref().map(|result| result.stop_reason),
                Ok(reason)
            );
            let outcome = outcome.unwrap();
            assert_eq!(outcome.observability.turns, 1);
            assert_eq!(outcome.observability.tool_call_count, calls);
            assert_eq!(outcome.content, None);
        }
    }

    #[tokio::test]
    async fn endpoint_tool_loop_times_out() {
        let (release, pending) = tokio::sync::oneshot::channel::<Value>();
        let pending = Mutex::new(Some(pending));
        let send = move |_| {
            let reply = pending.lock().unwrap().take().unwrap();
            async move {
                reply.await.map_err(|_| AiError::ParseFailure {
                    source: "fixture closed".into(),
                })
            }
        };
        let run = run_endpoint_tool_loop(
            send,
            "fixture-model".into(),
            Arc::new(Lookup),
            vec![ChatMessage::user("Find the fixture.")],
            ToolLoopLimits {
                loop_timeout_seconds: 1,
                ..ToolLoopLimits::default()
            },
            None,
        );
        let outcome = tokio::time::timeout(Duration::from_secs(5), run)
            .await
            .unwrap();
        assert_eq!(
            outcome.as_ref().map(|result| result.stop_reason),
            Ok(StopReason::Timeout)
        );
        let outcome = outcome.unwrap();
        assert_eq!(outcome.observability.turns, 1);
        assert_eq!(outcome.observability.tool_call_count, 0);
        assert_eq!(outcome.content, None);
        assert!(release.is_closed());
    }
}
