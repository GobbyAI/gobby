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
printf 'database env:%s%s%s\n' "${DATABASE_URL+x}" "${GCODE_DATABASE_URL+x}" "${GOBBY_POSTGRES_DSN+x}"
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
