use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use gobby_test_support::full_daemon::{FullDaemon, SeedContext, required_test_hub_url};
use gobby_test_support::http_sender::agent;
use gobby_workflows::normalize::normalize_mcp_fields;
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
        "caller-shell_stdin_arguments",
        "caller-case_arm_tokens",
        "caller-case_pattern_process_bodies",
        "caller-process_substitution_bodies",
        "contrast-_normalization_tools.normalize_tool_fields",
        "negative-test_refused_outline_opens_only_requested_read[0]",
        "negative-test_refused_outline_opens_only_requested_read[1]",
        "hand-_normalization_notifications.normalize_notification_input",
        "hand-_normalization_tools.normalize_tool_display_fields",
        "required-gobby.hooks.tool_outcomes.classify_raw_tool_result",
        "hand-tool_outcomes.classify_raw_tool_result",
        "required-gobby.hooks.tool_outcomes.hook_event_tool_outcome",
        "hand-tool_outcomes.hook_event_tool_outcome",
        "contrast-tool_outcomes.tool_outcome_from_data",
        "required-gobby.hooks.code_navigation_recovery.annotate_navigation_outcome",
        "required-gobby.hooks.code_navigation_recovery.annotate_navigation_outcome-verified",
        "contrast-code_navigation_recovery.annotate_navigation_outcome",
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

#[test]
fn composed_tool_fields_use_d18_cwd_scope_verdict() {
    assert_composed_d18_scope_verdicts(&["known-bad-vector-b36c9397a142"], false);
}

#[test]
fn composed_tool_fields_prove_uv_lock_scope_for_standalone_project() {
    assert_composed_d18_scope_verdicts(&[UV_LOCK_VECTOR], true);
}

#[test]
fn composed_tool_fields_use_d18_uv_scope_on_recorded_checkouts() {
    assert_composed_d18_scope_verdicts(&[UV_LOCK_VECTOR, "known-bad-vector-857c833813e4"], false);
}

#[test]
fn composed_uv_redirects_keep_mutation_scope_unknown() {
    let run = require_tool_handler("tool_fields_and_outcomes");
    let oracle = crate::normalization_oracle();
    let mut vector = oracle["vectors"]
        .as_array()
        .expect("normalizer vectors")
        .iter()
        .find(|row| row["id"] == UV_LOCK_VECTOR)
        .expect("lock fixture")
        .clone();
    let project = "[project]\nname = 'fixture'\nversion = '0.1.0'\n";
    vector["setup"]["files"]["pyproject.toml"] = json!(project);
    vector["setup"]["files"]["sub/pyproject.toml"] = json!(project);
    vector["setup"]["files"]["sub/script.py"] = json!("# /// script\n# dependencies = []\n# ///\n");
    for command in [
        "uv lock --script sub/script.py",
        "uv sync --directory sub",
        "UV_PROJECT_ENVIRONMENT=../other uv sync",
    ] {
        vector["input"]["args"][0]["tool_input"]["command"] = json!(command);
        let result = run(&vector);
        assert_eq!(
            result["value"]["canonical_repo_mutation"], true,
            "{command}"
        );
        assert_eq!(
            result["value"]["canonical_repo_mutation_scope_unknown"], true,
            "{command}"
        );
    }
}

const UV_LOCK_VECTOR: &str = "known-bad-vector-4ceb0723b8f9";

fn assert_composed_d18_scope_verdicts(ids: &[&str], standalone_project: bool) {
    const ENTRY: &str = "gobby.hooks.normalization.normalize_tool_fields";
    let run = require_tool_handler("tool_fields_and_outcomes");
    let oracle = crate::normalization_oracle();
    let registry: Value = serde_json::from_str(include_str!(
        "../../../../tests/contracts/rules_known_bad.json"
    ))
    .expect("D18 registry");
    let registry_rows = registry["rows"].as_array().expect("registry rows");
    let vectors: Vec<_> = oracle["vectors"]
        .as_array()
        .expect("normalizer vectors")
        .iter()
        .filter(|row| row["entry"] == ENTRY && row.get("known_bad").is_some())
        .collect();
    assert_eq!(vectors.len(), 3, "D18 rows for the composed facade");

    let mut mismatches = Vec::new();
    for id in ids.iter().copied() {
        let vector = vectors
            .iter()
            .copied()
            .find(|vector| vector["id"] == id)
            .expect("D18 vector ID");

        let tags = vector["known_bad"].as_array().expect("D18 tags");
        assert_eq!(tags.len(), 1, "{id}");
        let row = registry_rows
            .iter()
            .find(|row| row["id"] == tags[0])
            .expect("linked registry row");
        let field = row["field"].as_str().expect("normalized scope field");
        assert_eq!(row["entry"], ENTRY, "{id}");
        assert_eq!(
            vector["input"]["args"][0]["tool_input"]["command"], row["input"],
            "{id}"
        );
        assert_eq!(vector["expect"][field], row["python_observed"], "{id}");
        let registered = row["correct"].as_bool().expect("registered scope verdict");
        assert_eq!(vector["known_bad_expect"][0]["correct"], registered, "{id}");
        let (label, result) = if standalone_project {
            // Supplemental case. The recorded Python and native fixture remains unchanged.
            let mut proven = vector.clone();
            proven["setup"]["files"]["pyproject.toml"] = json!(
                r#"[project]
name = "test-project"
version = "0.1.0"
"#
            );
            let result = run(&proven);
            assert_eq!(
                result["value"]["canonical_write_file_paths"],
                json!(["{repo}/uv.lock"]),
                "{id}: proven lock destination"
            );
            ("standalone project control", result)
        } else {
            ("recorded checkout", run(vector))
        };

        let mut control = vector.clone();
        control["input"]["args"][0]["tool_input"]["command"] = row["control"]["input"].clone();
        let checked_control = run(&control);
        for (label, data, expected) in [
            (label, &result["value"], registered),
            (
                "control",
                &checked_control["value"],
                row["control"]["python_observed"] == true,
            ),
        ] {
            assert_eq!(
                data["tool_name"], "Bash",
                "{id} {label}: expected a normalized Bash event"
            );

            let scope = &data[field];
            let scope_matches = scope == expected || (!expected && scope.is_null());
            if !scope_matches {
                mismatches.push(format!(
                    "{id} {label}: expected unknown={expected}, got {scope}"
                ));
            }
        }
        if result["value"]["canonical_repo_mutation"] != true {
            mismatches.push(format!("{id}: expected a repository mutation"));
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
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
    required_test_hub_url();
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

    // Use a registered worker-owned tool to exercise the Python wrapper even
    // when the daemon routes external calls natively.
    let response = post(
        Some(session),
        json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {
                "name": "call_tool", "arguments": {"arguments": {
                    "server_name": "gobby-workflows", "tool_name": "get_pipeline",
                    "arguments": {"name": "rust-dormancy-fixture-absent"},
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
            "pid": worker, "server_name": "gobby-workflows", "tool_name": "get_pipeline",
            "arguments": {"name": "rust-dormancy-fixture-absent"},
        })
    );
    assert!(
        !daemon
            .teardown()
            .expect("tear down the isolated daemon")
            .processes_alive_at_drop
    );
}

const PATH_DEPTH_WAIVER: &str = "normalize.structured-mutation-path-depth";
const UNWRAP_DEPTH_WAIVER: &str = "normalize.mcp-unwrap-depth";

/// A row where the native answer departs from CPython 3.14.3's (pinned from a read-only
/// probe) cites its lane waiver; a row where they agree is a control.
fn check_departure(id: &str, python: &Value, native: &Value, waiver: &str) {
    if python != native {
        assert!(
            crate::matching::waiver_ids()
                .iter()
                .any(|known| known == waiver),
            "{id}: missing lane waiver {waiver}"
        );
    }
}

/// `leaf` wrapped so that the payload walk reaches it at `depth`, the top-level field value
/// being depth 0. Each array item, `changes` item and nested payload field adds one level;
/// a `content` array adds one and its items one more.
fn nest(route: &str, depth: usize, leaf: Value) -> Value {
    let (wraps, odd_array) = match route {
        "content" => (depth / 2, depth % 2 == 1),
        "array" | "changes" | "nested" => (depth, false),
        other => panic!("unknown nesting route {other}"),
    };
    let mut value = if odd_array { json!([leaf]) } else { leaf };
    for _ in 0..wraps {
        value = match route {
            "array" => json!([value]),
            "changes" => json!({"changes": [value]}),
            "nested" => json!({"input": value}),
            _ => json!({"content": [value]}),
        };
    }
    value
}

fn mutation_paths(data: Value) -> Value {
    require_tool_handler("routed_normalization_rows")(&json!({
        "entry": "gobby.hooks._normalization_paths.extract_structured_mutation_paths",
        "input": {"args": [data], "kwargs": {}},
        "construct": null,
        "setup": null,
    }))
}

/// Structured-mutation path extraction has no depth cap: a path nested past Python's depth 6
/// is reported on every nesting route, at the first depth Python dropped and far below it.
/// Depth counts walk levels. An array or nested step adds one JSON level, so depth 126
/// sits under the hook ingress's 128-level parse bound on those routes. A changes step adds
/// two JSON levels, and content-126 passes 128 once the event wraps it, so those deep rows
/// exist only on a Value built directly, as every row here is. The depth 1,000 row pins
/// that 1,000 levels work and nothing panics.
#[test]
fn structured_mutation_paths_have_no_depth_cap() {
    let cases = ["array", "changes", "content", "nested"]
        .into_iter()
        .flat_map(|route| [6, 7, 40, 126].map(|depth| (route, depth)))
        .chain([("nested", 1000)]);
    let mut mismatches = Vec::new();
    for (route, depth) in cases {
        let id = format!("{route}-{depth}");
        let path = format!("{id}.txt");
        let python = if depth <= 6 { json!([path]) } else { json!([]) };
        let native = json!([path]);
        check_departure(&id, &python, &native, PATH_DEPTH_WAIVER);
        let data = json!({"tool_input": nest(route, depth, json!({"file_path": path}))});
        if mutation_paths(data) != native {
            mismatches.push(id);
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

/// Shallow and deep paths come out in Python's recursive pre-order: an object's own path
/// fields, then its changes, its content and its nested payload fields, field by field.
#[test]
fn structured_mutation_paths_keep_pre_order_past_the_old_cap() {
    let data = json!({
        "tool_input": {
            "file_path": "shallow-1.txt",
            "changes": [{
                "file_path": "mid-1.txt",
                "changes": [nest("changes", 7, json!({"file_path": "deep-changes.txt"}))],
            }],
            "content": [{"file_path": "shallow-2.txt"}],
            "input": nest("nested", 8, json!({"file_path": "deep-input.txt"})),
        },
        "tool_response": nest("array", 7, json!({"file_path": "deep-response.txt"})),
    });
    let python = json!(["shallow-1.txt", "mid-1.txt", "shallow-2.txt"]);
    let native = json!([
        "shallow-1.txt",
        "mid-1.txt",
        "deep-changes.txt",
        "shallow-2.txt",
        "deep-input.txt",
        "deep-response.txt",
    ]);
    check_departure("mixed", &python, &native, PATH_DEPTH_WAIVER);
    assert_eq!(mutation_paths(data), native);
}

/// A structured-mutation event carries a path nested past the old cap in
/// canonical_file_paths. CPython 3.14.3 gives `[]` and no canonical_file_path for the deep
/// event, and the shallow control's path for the shallow one.
#[test]
fn structured_mutation_event_carries_a_deep_path() {
    let run = require_tool_handler("tool_fields_and_outcomes");
    let shallow = normalize(
        run,
        json!({
            "tool_name": "write_file",
            "tool_input": {"input": nest("nested", 5, json!({"file_path": "shallow-event.txt"}))},
        }),
    );
    assert_eq!(shallow["canonical_structured_mutation"], true);
    assert_eq!(
        shallow["canonical_file_paths"],
        json!(["shallow-event.txt"])
    );
    assert_eq!(shallow["canonical_file_path"], "shallow-event.txt");
    let event = normalize(
        run,
        json!({
            "tool_name": "write_file",
            "tool_input": {"input": nest("nested", 9, json!({"file_path": "deep-event.txt"}))},
        }),
    );
    check_departure(
        "event",
        &json!([]),
        &json!(["deep-event.txt"]),
        PATH_DEPTH_WAIVER,
    );
    assert_eq!(event["canonical_structured_mutation"], true);
    assert_eq!(event["canonical_file_paths"], json!(["deep-event.txt"]));
    assert_eq!(event["canonical_file_path"], "deep-event.txt");
}

/// `steps` output-string wrappers around a semantic payload.
fn output_chain(steps: usize) -> Value {
    let mut value = json!({"ok": true});
    for _ in 0..steps {
        value = json!({"output": value.to_string()});
    }
    value
}

/// MCP output unwrapping repeats until no step applies, past Python's 8 steps, on the
/// output-string route and the bare content-block route. Each step parses a JSON object
/// held in a string inside the current value, so a deep chain ends on its payload.
#[test]
fn mcp_output_unwraps_until_no_step_applies() {
    let block = |steps: usize| json!([{"type": "text", "text": output_chain(steps).to_string()}]);
    // (id, tool_output, CPython 3.14.3's result as remaining output wrappers)
    let rows = [
        ("output-1", output_chain(1), 0),
        ("output-7", output_chain(7), 0),
        ("output-8", output_chain(8), 0),
        ("output-9", output_chain(9), 1),
        ("output-20", output_chain(20), 12),
        ("blocks-6", block(6), 0),
        ("blocks-7", block(7), 0),
        ("blocks-8", block(8), 1),
        ("blocks-20", block(20), 13),
    ];
    let native = output_chain(0);
    let mut mismatches = Vec::new();
    for (id, tool_output, python_steps) in rows {
        check_departure(
            id,
            &output_chain(python_steps),
            &native,
            UNWRAP_DEPTH_WAIVER,
        );
        let mut data = json!({"tool_output": tool_output});
        normalize_mcp_fields(data.as_object_mut().expect("event object"));
        if data["tool_output"] != native {
            mismatches.push(id);
        }
    }
    // Controls, as CPython 3.14.3 reads them: an output string that holds no JSON object is
    // no unwrap step, and the content, structuredContent and result routes return their
    // payload without unwrapping it again.
    let wrapped = output_chain(1);
    for tool_output in [
        json!({"output": "[\"x\"]"}),
        json!({"content": [{"type": "text", "text": wrapped.to_string()}]}),
        json!({"structuredContent": wrapped}),
        json!({"result": {"structuredContent": wrapped}}),
    ] {
        let mut data = json!({"tool_output": tool_output});
        normalize_mcp_fields(data.as_object_mut().expect("event object"));
        let expected = if tool_output["output"].is_string() {
            tool_output.clone()
        } else {
            wrapped.clone()
        };
        assert_eq!(data["tool_output"], expected, "{tool_output}");
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}
