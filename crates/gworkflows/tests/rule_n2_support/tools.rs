use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use gobby_test_support::full_daemon::{FullDaemon, SeedContext, test_hub_url_or_skip};
use gobby_test_support::http_sender::agent;
use serde_json::{Value, json};

use crate::rule_n2_support::Handler;
use crate::scope::replay;

const HANDLERS: &[(&str, Handler)] = &[
    (
        "routed_normalization_rows",
        gobby_workflows::normalize::tool_probes::routed_normalization_rows,
    ),
    (
        "tool_fields_and_outcomes",
        crate::tool_handlers::tool_fields_and_outcomes,
    ),
    (
        "call_tool_arguments",
        gobby_workflows::normalize::tool_probes::call_tool_arguments,
    ),
    (
        "verified_apply",
        gobby_workflows::normalize::tool_probes::verified_apply,
    ),
];

fn require_tool_handler(entry: &str) -> Handler {
    HANDLERS
        .iter()
        .find_map(|(name, handler)| (*name == entry).then_some(*handler))
        .unwrap_or_else(|| panic!("missing RULE-N2 tool handler: {entry}"))
}

// Exact oracle exceptions ruled in b4227f37. Keep the recorded Python answers
// intact and compare the real adapter's result to its separately pinned answer.
const ROUTED_DIFFERENCES: [(&str, &str, &str); 2] = [
    (
        "required-gobby.hooks._normalization_metadata._build_canonical_tool_metadata",
        r#"{"canonical_tool_kind":null,"canonical_tool_confidence":"high"}"#,
        r#"{"unrepresentable":"canonical_tool_kind"}"#,
    ),
    (
        "required-gobby.hooks._normalization_segments._pipeline_filter_output_line_bound",
        r#"{"raised":"IndexError"}"#,
        "null",
    ),
];

#[test]
fn routed_normalization_rows_replay_equal() {
    const ENTRIES: [&str; 6] = [
        "gobby.hooks._normalization_metadata._merge_shell_segment_metadata",
        "gobby.hooks._normalization_metadata._build_canonical_tool_metadata",
        "gobby.hooks._normalization_metadata._gate_rewritable_scripts",
        "gobby.hooks._normalization_metadata._without_code_index_navigation",
        "gobby.hooks._normalization_segments._bound_pipeline_reads",
        "gobby.hooks._normalization_segments._pipeline_filter_output_line_bound",
    ];
    const PATH_PREFIX: &str = "gobby.hooks._normalization_paths.";
    const RULE_N1_ENTRIES: [&str; 2] = [
        "gobby.hooks._normalization_paths._append_unique_path",
        "gobby.hooks._normalization_paths._parse_apply_patch_paths",
    ];
    const IDS: [&str; 33] = [
        "contrast-_normalization_metadata._build_canonical_tool_metadata",
        "contrast-_normalization_metadata._without_code_index_navigation",
        "contrast-_normalization_paths._compact_tool_name",
        "contrast-_normalization_paths._extract_apply_patch_text",
        "contrast-_normalization_paths._extract_tool_input_paths",
        "contrast-_normalization_paths._is_structured_file_mutation",
        "contrast-_normalization_paths._normalize_apply_patch_input",
        "contrast-_normalization_paths._setdefault_tool_input_paths",
        "contrast-_normalization_paths.extract_structured_mutation_paths",
        "contrast-_normalization_segments._pipeline_filter_output_line_bound",
        "hand-_normalization_metadata._gate_rewritable_scripts",
        "hand-_normalization_metadata._merge_shell_segment_metadata",
        "hand-_normalization_paths._extract_change_path",
        "hand-_normalization_paths._normalize_file_change_input",
        "hand-_normalization_paths._structured_write_paths",
        "realistic-hooks._normalization_segments._pipeline_filter_output_line_bound",
        "required-gobby.hooks._normalization_metadata._build_canonical_tool_metadata",
        "required-gobby.hooks._normalization_metadata._gate_rewritable_scripts",
        "required-gobby.hooks._normalization_metadata._merge_shell_segment_metadata",
        "required-gobby.hooks._normalization_metadata._without_code_index_navigation",
        "required-gobby.hooks._normalization_paths._compact_tool_name",
        "required-gobby.hooks._normalization_paths._extract_apply_patch_text",
        "required-gobby.hooks._normalization_paths._extract_change_path",
        "required-gobby.hooks._normalization_paths._extract_tool_input_paths",
        "required-gobby.hooks._normalization_paths._is_structured_file_mutation",
        "required-gobby.hooks._normalization_paths._normalize_apply_patch_input",
        "required-gobby.hooks._normalization_paths._normalize_file_change_input",
        "required-gobby.hooks._normalization_paths._setdefault_tool_input_paths",
        "required-gobby.hooks._normalization_paths._structured_write_paths",
        "required-gobby.hooks._normalization_paths.extract_structured_mutation_paths",
        "required-gobby.hooks._normalization_segments._bound_pipeline_reads",
        "required-gobby.hooks._normalization_segments._bound_pipeline_reads-unbounded",
        "required-gobby.hooks._normalization_segments._pipeline_filter_output_line_bound",
    ];

    let run = require_tool_handler("routed_normalization_rows");
    let oracle = crate::normalization_oracle();
    let rows = oracle["vectors"].as_array().expect("normalization vectors");
    let mut selected = Vec::new();
    let mut excluded = std::collections::BTreeSet::new();
    for row in rows {
        let entry = row["entry"].as_str().expect("oracle entry");
        if RULE_N1_ENTRIES.contains(&entry) {
            excluded.insert(entry);
        } else if entry.starts_with(PATH_PREFIX) || ENTRIES.contains(&entry) {
            let id = row["id"].as_str().expect("oracle row ID");
            selected.push((id, row));
        }
    }
    assert_eq!(excluded, RULE_N1_ENTRIES.into_iter().collect());
    selected.sort_unstable_by_key(|&(id, _)| id);
    let actual_ids: Vec<_> = selected.iter().map(|&(id, _)| id).collect();
    assert_eq!(actual_ids, IDS, "RULE-N2 routed normalization row IDs");

    let mut witnessed = std::collections::BTreeSet::new();
    for (id, row) in selected {
        let actual = run(&json!({
            "entry": row["entry"],
            "input": row["input"],
            "construct": row["construct"],
            "setup": row["setup"],
        }));
        let recorded = row.get("expect").expect("recorded return value");
        if let Some((_, python, native)) = ROUTED_DIFFERENCES.iter().find(|(key, _, _)| *key == id)
        {
            let python: Value = serde_json::from_str(python).expect("pinned Python outcome");
            let native: Value = serde_json::from_str(native).expect("pinned native outcome");
            assert_eq!(recorded, &python, "{id}: recorded oracle changed");
            assert_ne!(native, python, "{id}: remove obsolete exception");
            assert_eq!(actual, native, "{id}: native outcome");
            assert!(witnessed.insert(id), "{id}: duplicate exception row");
        } else {
            assert_eq!(&actual, recorded, "{id}");
        }
    }
    assert_eq!(witnessed.len(), ROUTED_DIFFERENCES.len());
}

#[test]
fn tool_fields_and_outcomes_replay_equal() {
    let run = require_tool_handler("tool_fields_and_outcomes");
    let oracle = crate::normalization_oracle();
    let rows = oracle["vectors"].as_array().expect("vector array");
    for id in [
        "entry-normalize_tool_fields",
        "entry-normalize_tool_fields-read",
        "entry-normalize_tool_fields-alias",
        "entry-normalize_tool_fields-mcp",
        "entry-normalize_tool_fields-mcp-context",
        "negative-test_refused_outline_opens_only_requested_read[0]",
        "negative-test_refused_outline_opens_only_requested_read[1]",
        "hand-_normalization_notifications.normalize_notification_input",
        "hand-_normalization_tools.normalize_tool_display_fields",
        "required-gobby.hooks.tool_outcomes.classify_raw_tool_result",
        "hand-tool_outcomes.classify_raw_tool_result",
        "required-gobby.hooks.tool_outcomes.hook_event_tool_outcome",
        "hand-tool_outcomes.hook_event_tool_outcome",
        "contrast-tool_outcomes.tool_outcome_from_data",
        "required-gobby.hooks.code_navigation_recovery.annotate_navigation_outcome-verified",
    ] {
        let row = rows.iter().find(|row| row["id"] == id).expect(id);
        let observed = run(&json!({
            "entry": row["entry"], "input": row["input"], "setup": row["setup"],
        }));
        assert_eq!(observed["value"], row["expect"], "{id}");
        if id == "hand-_normalization_tools.normalize_tool_display_fields" {
            assert_eq!(observed["requests"], json!([]), "display must never probe");
        }
    }

    let first = normalize(
        run,
        json!({"toolName": "Read", "toolArgs": {"path": "first.txt"}}),
    );
    assert_eq!(first["_raw_tool_input"], json!({"path": "first.txt"}));
    let mut updated = first;
    updated["tool_input"] = json!({"path": "second.txt"});
    let second = normalize(run, updated);
    assert_eq!(second["_raw_tool_input"], json!({"path": "first.txt"}));
    assert_eq!(
        second["tool_input"],
        json!({"path": "second.txt", "file_path": "second.txt"})
    );
    assert_eq!(
        normalize(run, json!({"type": "turn_end", "exit_code": 7})),
        json!({
            "type": "turn_end", "exit_code": 7, "canonical_code_navigation_segments": [],
        })
    );
}

fn normalize(run: Handler, data: Value) -> Value {
    run(&json!({
        "entry": "gobby.hooks._normalization_tools.normalize_tool_fields",
        "input": {"args": [data], "kwargs": {}},
    }))["value"]["result"]
        .clone()
}

#[test]
fn malformed_wrapper_retains_input_and_reports_refusal() {
    let run = require_tool_handler("call_tool_arguments");
    let target = json!({"server_name": "fixture-server", "tool_name": "fixture_tool"});
    for (fields, field, code) in [
        (
            json!({"arguments": {}, "args": {"attempt": true}}),
            "arguments,args",
            "ambiguous_alias",
        ),
        (json!({"arguments": "{"}), "arguments", "invalid_json"),
        (json!({"arguments": "[1]"}), "arguments", "non_object_json"),
        (json!({"args": [1]}), "args", "non_object"),
    ] {
        let mut input = target.clone();
        input
            .as_object_mut()
            .expect("route object")
            .extend(fields.as_object().expect("argument fields").clone());
        assert_eq!(
            run(&input),
            json!({
                "canonical_input": input,
                "refusal": {"field": field, "code": code},
            }),
            "{field}: {code}"
        );
    }

    let valid = json!({"args": {
        "server_name": "fixture-server", "tool_name": "fixture_tool",
        "arguments": "{\"sample\":1}", "intent": "wrapper intent",
    }, "extra": "retained"});
    assert_eq!(
        run(&valid),
        json!({
            "canonical_input": {
                "server_name": "fixture-server", "tool_name": "fixture_tool",
                "arguments": {"sample": 1}, "intent": "wrapper intent", "extra": "retained",
            },
            "refusal": null,
        })
    );
}

const ROOT: &str = "/tool-fixture/repo";
const PATCH_PATH: &str = "/tool-fixture/repo/change.patch";
const PATCH: &str = "diff --git a/note.txt b/note.txt\n--- a/note.txt\n+++ b/note.txt\n@@ -1 +1 @@\n-old\n+sample café value  \n";
const HUB: &str = "23000000-0000-4000-8000-000000000001";
const NODE: &str = "23000000-0000-4000-8000-000000000002";

// The green adapter passes these independent bindings through EpochScope::admit.
// The N1 feature that exposes that type is absent from this red crate's build.
fn apply_query(bound_machine: &str, source: &str, data: Value) -> Value {
    json!({
        "admission": {"envelope_machine": bound_machine, "verified_machine": bound_machine, "hub_machine": HUB},
        "source": source,
        "data": data,
    })
}

#[test]
fn verified_apply_requires_capability_and_bytes() {
    let run = require_tool_handler("verified_apply");
    let data = json!({
        "tool_name": "Bash", "tool_input": {"command": "git apply change.patch"},
        "project_path": ROOT, "cwd": ROOT, "machine_id": NODE,
        "_validated_apply_command": "forged marker",
    });
    let mut remote_data = data.clone();
    remote_data["machine_id"] = json!(HUB);
    let mut compound = data.clone();
    compound["tool_input"]["command"] = json!("git apply change.patch; true");
    let mut check_only = data.clone();
    check_only["tool_input"]["command"] = json!("git apply --check change.patch");
    for (bound_machine, source, input) in [
        (NODE, "claude", remote_data),
        (HUB, "codex", data.clone()),
        (HUB, "claude", compound),
        (HUB, "claude", check_only),
    ] {
        let original = input["tool_input"].clone();
        let result = replay(run, apply_query(bound_machine, source, input), &[]);
        assert!(result["rewrite"].is_null(), "{bound_machine} {source}");
        assert_eq!(result["data"]["tool_input"], original);
        assert!(result["data"].get("_validated_apply_command").is_none());
        assert!(result["data"].get("_validated_apply_text").is_none());
        assert!(result["data"].get("canonical_read_file_paths").is_none());
    }

    let root_proof = (json!({"op": "checkout_root", "cwd": ROOT}), json!(ROOT));
    let request = json!({
        "op": "validated_patch_bytes", "root": ROOT, "path": PATCH_PATH,
        "limit": 1_048_577, "require_single_link": true,
    });
    let query = apply_query(HUB, "claude", data);
    let unchecked = replay(
        run,
        query.clone(),
        &[
            root_proof.clone(),
            (request.clone(), json!({"refused": true})),
        ],
    );
    assert!(unchecked["rewrite"].is_null());
    assert!(unchecked["data"].get("_validated_apply_command").is_none());
    assert!(unchecked["data"].get("canonical_read_file_paths").is_none());

    let checked = replay(
        run,
        query,
        &[root_proof, (request, json!({"checked_text": PATCH}))],
    );
    assert_eq!(
        checked["data"]["canonical_read_file_paths"],
        json!([PATCH_PATH])
    );
    assert!(checked["data"].get("_validated_apply_text").is_none());
    assert_eq!(
        checked["data"]["tool_input"]["command"],
        "git apply change.patch"
    );
    let rewrite = checked["rewrite"].as_str().expect("a proved rewrite");
    let (head, body) = rewrite.split_once('\n').expect("heredoc");
    let delimiter = head
        .strip_prefix("git apply - <<'")
        .and_then(|line| line.strip_suffix('\''))
        .filter(|delimiter| !delimiter.is_empty())
        .expect("quoted heredoc for stdin");
    assert_eq!(body, format!("{PATCH}{delimiter}\n"));
    assert_eq!(checked["data"]["_validated_apply_command"], rewrite);

    let repeat = replay(run, apply_query(HUB, "codex", checked["data"].clone()), &[]);
    assert!(repeat["rewrite"].is_null());
    assert!(repeat["data"].get("_validated_apply_command").is_none());
    assert!(repeat["data"].get("_validated_apply_text").is_none());
}

const BACKEND: &str = "crates/gworkflows/tests/fixtures/rule_n2/wrapper_backend.py";
const MCP_VERSION: &str = "2025-06-18";

fn seed_wrapper_daemon(context: &SeedContext<'_>) -> Result<String, String> {
    let output = Command::new(context.python)
        .arg(context.repo_root.join(BACKEND))
        .arg("seed")
        .arg(context.home)
        .arg(context.project_dir)
        .arg(context.terminal_host_dir)
        .current_dir(context.repo_root)
        .env_clear()
        .env("DATABASE_URL", context.database_url)
        .env("GOBBY_TEST_PROTECT", "1")
        .env("GOBBY_HOME", context.home)
        .env("HOME", context.home)
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("PYTHONPATH", context.repo_root.join("src"))
        .output()
        .map_err(|error| format!("start wrapper seed: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "wrapper seed exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let value: Value = serde_json::from_str(stdout.lines().last().unwrap_or_default())
        .map_err(|error| format!("decode wrapper seed result: {error}"))?;
    value["operator_key"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| "wrapper seed returned no operator key".to_owned())
}

fn wait_for_wrapper_admission(front: &str, auth: &str) {
    let client = agent();
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let open = client
            .get(&format!("{front}/api/health"))
            .set("Authorization", auth)
            .call()
            .ok()
            .and_then(|response| response.into_json::<Value>().ok())
            .is_some_and(|health| health["gdaemon"]["admission"]["state"] == "open");
        if open {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "default daemon admission stayed closed"
        );
        // The readiness endpoint can answer before the front door opens admission.
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn wrapper_stays_proxied_until_verified_caller_lands() {
    let Some(_url) = test_hub_url_or_skip(&|key| std::env::var(key).ok()) else {
        return;
    };
    let executable = std::env::current_exe().expect("test binary path");
    let binary = executable
        .parent()
        .and_then(Path::parent)
        .expect("Cargo target profile directory")
        .join(format!("gdaemon{}", std::env::consts::EXE_SUFFIX));
    let daemon = FullDaemon::builder(
        &binary,
        Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../..")),
    )
    .backend_script(BACKEND)
    .seed(seed_wrapper_daemon)
    .start()
    .expect("start isolated default daemon with the prebuilt sibling gdaemon");
    let front = daemon.front_door();
    let auth = format!("Bearer {}", daemon.operator_key());
    wait_for_wrapper_admission(&front, &auth);
    let client = agent();
    let mcp = format!("{front}/mcp");
    let post = |session: Option<&str>, payload: Value| {
        let mut request = client
            .post(&mcp)
            .set("Authorization", &auth)
            .set("Accept", "application/json, text/event-stream")
            .set("Content-Type", "application/json")
            .set("MCP-Protocol-Version", MCP_VERSION);
        if let Some(session) = session {
            request = request.set("Mcp-Session-Id", session);
        }
        request
            .send_string(&payload.to_string())
            .expect("MCP POST through the front door")
    };
    let initialized = post(
        None,
        json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {
                "protocolVersion": MCP_VERSION, "capabilities": {},
                "clientInfo": {"name": "wrapper-dormancy-fixture", "version": "1"},
            },
        }),
    );
    assert_eq!(initialized.status(), 200);
    let session = initialized
        .header("Mcp-Session-Id")
        .expect("MCP session ID");
    assert_eq!(
        post(
            Some(session),
            json!({
                "jsonrpc": "2.0", "method": "notifications/initialized",
            })
        )
        .status(),
        202
    );

    let response = post(
        Some(session),
        json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {
                "name": "call_tool", "arguments": {"arguments": {
                    "server_name": "rust-dormancy-fixture", "tool_name": "sample",
                    "arguments": {"probe": "through-front-door"},
                }},
            },
        }),
    );
    let status = response.status();
    assert_eq!(status, 200);
    let body = response.into_string().expect("read the MCP response");
    let messages: Vec<&str> = body
        .lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .collect();
    let reply: Value = if messages.is_empty() {
        serde_json::from_str(&body).expect("JSON-RPC reply")
    } else {
        messages
            .into_iter()
            .filter_map(|data| serde_json::from_str::<Value>(data.trim()).ok())
            .find(|event| event["id"] == 2)
            .expect("JSON-RPC reply to the wrapper call")
    };
    assert_eq!(reply["id"], 2);
    assert_eq!(reply["result"]["isError"], true, "{reply}");

    let receipt = std::fs::read(daemon.home().join("home").join("wrapper-receipt.json"))
        .unwrap_or_else(|error| {
            panic!(
                "Python wrapper received the call: {error}; HTTP {status}; JSON-RPC error {}; reply {reply}",
                reply["error"]
            )
        });
    let worker = daemon.worker_pid().expect("the Python worker is running");
    assert_eq!(
        serde_json::from_slice::<Value>(&receipt).expect("Python receipt"),
        json!({
            "pid": worker, "server_name": "rust-dormancy-fixture", "tool_name": "sample",
            "arguments": {"probe": "through-front-door"},
        })
    );
    assert!(
        !daemon
            .teardown()
            .expect("tear down the isolated daemon")
            .processes_alive_at_drop
    );
}
