//! The config schema, config values and machine ID tools, answered beside Python's own: one full
//! daemon runs the three in Python, the other runs them Native, and every case must answer the
//! same status and the same JSON on each.

use super::*;

const CONFIG: &str = "gobby-config";
const HUB: &str = "gobby-hub";
const TOOLS: [(&str, &str); 3] = [
    (CONFIG, "get_config_schema"),
    (CONFIG, "get_config_values"),
    (HUB, "get_machine_id"),
];
const PLAINTEXT: &str = "fixture-read-tool-config-secret";
/// The settings of the native contract that Python's registry does not have.
const NATIVE_SETTINGS: [&str; 6] = [
    "gobby-daemon.node_release_manifest_max_bytes",
    "mcp_discovery.failure_suggestion_timeout_ms",
    "mcp_discovery.vector_page_size",
    "node.enrollment_max_response_bytes",
    "node.service_command_timeout_seconds",
    "python_worker.place_wait_ms",
];

/// A daemon with the three tools Native, or all left to Python.
fn harness(native: bool) -> GatewayHarness {
    let keys = TOOLS.map(|(server, tool)| format!("{server}:{tool}"));
    let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
    GatewayHarness::start_with_native_tools(
        HarnessOptions {
            native_mount: native,
            ..config_options(if native { "native" } else { "proxy" })
        },
        if native { &keys } else { &[] },
    )
}

/// How often Python's own registry ran one of the three.
fn python_reads(daemon: &GatewayHarness) -> usize {
    daemon
        .backend_log()
        .iter()
        .filter(|record| {
            record["event"] == "internal_call"
                && TOOLS.iter().any(|(server, tool)| {
                    record["server_name"] == *server && record["tool_name"] == *tool
                })
        })
        .count()
}

/// `answer` with an offloaded result replaced by the complete stored one, whose row id differs
/// between the daemons, and the project it is stored under. An answer that names no row stays as
/// it is, so the comparison shows it.
fn complete(daemon: &GatewayHarness, mut answer: Value) -> Value {
    let id = answer["result"]["result_id"].as_str().map(str::to_owned);
    if let Some(id) = id {
        let rows = daemon.query(
            "SELECT content, project_id::text FROM tool_results WHERE id::text = $1",
            &[&id],
        );
        assert_eq!(rows.len(), 1);
        answer["result"] = serde_json::from_str(&rows[0].get::<_, String>(0))
            .expect("the stored result is complete JSON");
        answer["stored_under"] = json!(rows[0].get::<_, String>(1));
    }
    answer
}

/// Every case's name, status and body: both listings, the three schemas, and each tool as an
/// operator, an agent and a caller without a credential, before and after a secret is set.
fn answers(daemon: &GatewayHarness) -> Vec<(String, u16, Value)> {
    let operator = json!({"authorization": format!("Bearer {}", daemon.operator_key())});
    let agent = agent_headers(&daemon.agent_session(SEED_PROJECT_ID));
    let callers = [
        ("operator", &operator),
        ("agent", &agent),
        ("nobody", &json!({})),
    ];
    let mut answers = Vec::new();
    let mut ask = |case: String, method: &str, path: &str, headers: &Value, body: Value| {
        let (status, answer) = daemon.request(method, path, headers.clone(), body);
        answers.push((case, status, complete(daemon, answer)));
    };
    for server in [CONFIG, HUB] {
        let path = format!("/api/mcp/{server}/tools");
        ask(
            format!("list {server}"),
            "GET",
            &path,
            &operator,
            Value::Null,
        );
    }
    for (server, tool) in TOOLS {
        ask(
            format!("schema of {tool}"),
            "POST",
            "/api/mcp/tools/schema",
            &agent,
            json!({"server_name": server, "tool_name": tool}),
        );
        ask(
            format!("{tool} with an unknown argument"),
            "POST",
            "/api/mcp/tools/call",
            &agent,
            json!({"server_name": server, "tool_name": tool, "arguments": {"unknown": true}}),
        );
    }
    for secret in ["unset", "set"] {
        if secret == "set" {
            let (status, body) = daemon.request(
                "PATCH",
                PATH,
                operator.clone(),
                json!({
                    "expected_revision": stored_config(daemon).0,
                    "values": {SECRET_KEY: PLAINTEXT, PUBLIC_KEY: 2345},
                }),
            );
            assert_eq!(status, 200, "{body}");
        }
        for (caller, headers) in callers {
            for (server, tool) in TOOLS {
                ask(
                    format!("{tool} by {caller}, secret {secret}"),
                    "POST",
                    "/api/mcp/tools/call",
                    headers,
                    json!({"server_name": server, "tool_name": tool, "arguments": {}}),
                );
                ask(
                    format!("{tool} by {caller} on its own path, secret {secret}"),
                    "POST",
                    &format!("/api/mcp/{server}/tools/{tool}"),
                    headers,
                    json!({}),
                );
            }
        }
    }
    answers
}

/// `answers` without the two differences that are meant: the settings only Rust has, which the
/// Native schema must list, and each daemon's own socket directory.
fn comparable(mut answers: Vec<(String, u16, Value)>, native: bool) -> Vec<(String, u16, Value)> {
    for (case, _, answer) in &mut answers {
        if native
            && case.starts_with("get_config_schema by ")
            && let Some(Value::Object(settings)) = answer.pointer_mut("/result/properties")
        {
            for key in NATIVE_SETTINGS {
                assert!(settings.remove(key).is_some(), "{case} lacks {key}");
            }
        }
        for side in ["desired", "active"] {
            let path = format!("/result/{side}/terminal_host/socket_dir");
            if let Some(directory) = answer.pointer_mut(&path) {
                assert!(directory.as_str().is_some_and(|path| !path.is_empty()));
                *directory = json!("the daemon's own");
            }
        }
    }
    answers
}

#[test]
fn the_native_config_and_machine_reads_answer_every_case_as_python_does() {
    let proxy = harness(false);
    let python = comparable(answers(&proxy), false);
    assert!(
        python_reads(&proxy) >= TOOLS.len(),
        "Python ran the reads it is the oracle for"
    );
    proxy.teardown();

    let daemon = harness(true);
    let native = answers(&daemon);
    // On the complete answers, before anything is taken out of them.
    for (case, _, answer) in &native {
        assert!(
            !answer.to_string().contains(PLAINTEXT),
            "{case} shows the secret"
        );
    }
    let native = comparable(native, true);
    assert_eq!(python_reads(&daemon), 0, "Python ran a Native read");
    assert_eq!(native.len(), python.len());
    let differing: Vec<String> = native
        .iter()
        .zip(&python)
        .filter(|(native, python)| native != python)
        .map(|(native, python)| format!("native {native:?}\npython {python:?}"))
        .collect();
    assert!(differing.is_empty(), "{}", differing.join("\n\n"));

    // Equal refusals also compare equal, so the agent's plain reads are first successes.
    let result = |case: &str| {
        let (_, status, answer) = native
            .iter()
            .find(|(asked, _, _)| asked == case)
            .expect("a compared case");
        assert_eq!((*status, &answer["success"]), (200, &json!(true)), "{case}");
        &answer["result"]
    };
    assert!(result("get_config_schema by agent, secret set")["properties"].is_object());
    assert_eq!(
        result("get_machine_id by agent, secret set")["machine_id"],
        SEED_MACHINE_ID
    );
    for (case, set) in [("unset", false), ("set", true)] {
        let values = result(&format!("get_config_values by agent, secret {case}"));
        let shown = values["secret_set"][SECRET_KEY]["desired"] == true;
        assert_eq!(shown, set, "{case}");
    }
    daemon.teardown();
}
