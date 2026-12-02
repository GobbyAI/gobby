//! The pilot case format on the Rust side: credential shapes, the target key, seed kinds, the
//! `as_recorded` order, the rank and alias normalizers, and the changed-only form of a denied
//! column. The normalizer vectors are the shared file both engines replay.

use std::path::PathBuf;

use serde_json::{Map, Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use super::corpus::parse_case;
use super::corpus_pilot::multipart_body;
use super::corpus_pilot::{
    BARE_CREDENTIALS, CREDENTIAL_KINDS, INVALID_FORMS, check_pilot_keys, is_known_credential,
};
use super::db_delta::{Row, table_delta};
use super::differential::parse_response_for_case;
use super::normalize::{Window, parse_pattern, run_vector};

/// A minimal valid HTTP case; `extra` keys go right after `credential`.
pub(super) fn case(name: &str, credential: &str, extra: &[(&str, Value)]) -> Value {
    let mut object = Map::new();
    object.insert("schema_version".into(), json!(3));
    object.insert("name".into(), json!(name));
    object.insert("kind".into(), json!("http"));
    object.insert("family".into(), json!("pilot_probe"));
    object.insert("backend".into(), json!("up"));
    object.insert("credential".into(), json!(credential));
    for (key, value) in extra {
        object.insert((*key).into(), value.clone());
    }
    object.insert("ledger_key".into(), json!("HTTP GET /api/auth/status"));
    object.insert(
        "request".into(),
        json!({"method": "GET", "path": "/api/auth/status", "query": {}, "headers": {}, "body": null}),
    );
    object.insert(
        "response".into(),
        json!({"status": 200, "headers": {"content-type": "application/json"}, "body": {}}),
    );
    object.insert("mask".into(), json!([]));
    Value::Object(object)
}

fn row(value: Value) -> Row {
    value.as_object().expect("row object").clone()
}

fn vector_file() -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/contracts/pilot_normalizer_vectors.json");
    serde_json::from_slice(&std::fs::read(&path).expect("read vectors")).expect("json")
}

fn window_of(file: &Value) -> Window {
    let at = |key: &str| {
        OffsetDateTime::parse(file["window"][key].as_str().expect("bound"), &Rfc3339)
            .expect("window bound is RFC 3339")
    };
    Window {
        start: at("start"),
        end: at("end"),
    }
}

/// Replay every vector whose normalizers name `name` (all vectors for an empty name).
fn replay_vectors(name: &str) -> usize {
    let file = vector_file();
    let window = window_of(&file);
    let mut count = 0;
    for vector in file["vectors"].as_array().expect("vectors") {
        if !vector["normalizers"].to_string().contains(name) {
            continue;
        }
        count += 1;
        let id = vector["id"].as_str().unwrap_or("vector");
        let result = run_vector(vector, &window);
        match vector["expect"].as_str() {
            Some("pass") => match result {
                Ok(normalized) => assert_eq!(normalized, vector["normalized"], "{id}"),
                Err(error) => panic!("{id}: {error}"),
            },
            Some("fail") => {
                let expected = vector["error"]
                    .as_str()
                    .expect("fail vectors name an error");
                match result {
                    Ok(value) => panic!("{id} must fail, got {value}"),
                    Err(error) => {
                        let text = error.to_string();
                        assert!(text.contains(expected), "{id}: {text:?} lacks {expected:?}");
                    }
                }
            }
            other => panic!("{id}: unknown expect {other:?}"),
        }
    }
    count
}

#[test]
fn r1_credential_shapes() {
    for kind in CREDENTIAL_KINDS {
        let name = format!("{kind}:holder");
        assert!(
            is_known_credential(&name),
            "{name} is not a known credential"
        );
    }
    for form in INVALID_FORMS {
        let name = format!("invalid:{form}");
        assert!(
            is_known_credential(&name),
            "{name} is not a known credential"
        );
    }
    for bare in BARE_CREDENTIALS {
        assert!(
            is_known_credential(bare),
            "{bare} is not a known credential"
        );
    }
    for bad in [
        "wizard:holder",
        "session:Holder",
        "session:",
        "invalid:unknown_form",
    ] {
        assert!(!is_known_credential(bad), "{bad} is accepted");
    }
    let parsed = parse_case(&case("pilot_probe_session", "session:holder", &[]));
    assert!(
        parsed.is_ok(),
        "a session credential is refused: {parsed:?}"
    );
    let refused = parse_case(&case("pilot_probe_bad", "wizard:holder", &[]));
    assert!(refused.is_err(), "an unknown credential kind is accepted");
}

/// The expired-run recipe's credential, which names a seeded live run, is a known kind.
#[test]
fn the_expired_run_credential_is_a_known_kind() {
    let name = "agent_run_expired:seat";
    assert!(
        is_known_credential(name),
        "{name} is not a known credential"
    );
    let parsed = parse_case(&case("pilot_probe_expired_run", name, &[]));
    assert!(
        parsed.is_ok(),
        "a case declaring {name} is refused: {parsed:?}"
    );
}

/// The invalid runtime-grant forms, in the order the recipe lists them.
const GRANT_FORMS: [&str; 8] = [
    "grant_tampered",
    "grant_wrong_deployment",
    "grant_wrong_schema",
    "grant_wrong_api_contract",
    "grant_stale_epoch",
    "grant_expired",
    "grant_revoked",
    "grant_wrong_capability",
];

/// Each invalid grant form is a known form, a case declaring it loads, and the form list ends
/// with them in the recipe's order.
#[test]
fn the_invalid_grant_forms_are_known_forms_in_order() {
    for form in GRANT_FORMS {
        let name = format!("invalid:{form}");
        assert!(
            is_known_credential(&name),
            "{name} is not a known credential"
        );
        let parsed = parse_case(&case("pilot_probe_grant_form", &name, &[]));
        assert!(
            parsed.is_ok(),
            "a case declaring {name} is refused: {parsed:?}"
        );
    }
    assert!(
        INVALID_FORMS.ends_with(&GRANT_FORMS),
        "the invalid forms do not end with the grant forms in order: {INVALID_FORMS:?}"
    );
}

#[test]
fn r2_target_key() {
    let backend = case(
        "pilot_probe_backend_status",
        "operator",
        &[("target", json!("backend"))],
    );
    let parsed = parse_case(&backend);
    assert!(parsed.is_ok(), "a backend target is refused: {parsed:?}");
    let sideways = case(
        "pilot_probe_x",
        "operator",
        &[("target", json!("sideways"))],
    );
    assert!(parse_case(&sideways).is_err(), "a bad target is accepted");
    assert!(
        check_pilot_keys(&sideways).is_err(),
        "the pilot check accepts a bad target"
    );
}

#[test]
fn r3_seed_kinds() {
    let seeds = json!([
        {"project": {"policy": {}}},
        {"principal": {"label": "caller", "kind": "session", "status": "active", "agent": "agent"}},
        {"git": "linear", "worktrees": [], "dirty": {}},
        {"team": {}}
    ]);
    let seeded = case("pilot_probe_seeded", "operator", &[]);
    let mut object = seeded.as_object().expect("case").clone();
    object.insert("seed".into(), seeds);
    let reordered = reorder_seed(object);
    let parsed = parse_case(&reordered);
    assert!(parsed.is_ok(), "a pilot seed kind is refused: {parsed:?}");
    let mut unknown = reordered.as_object().expect("case").clone();
    unknown.insert("seed".into(), json!([{"wizard": {}}]));
    assert!(
        parse_case(&Value::Object(unknown)).is_err(),
        "an unknown seed kind is accepted"
    );
}

#[test]
fn files_seed_step_is_a_seed_kind() {
    let seeds = json!([
        {"project": {}},
        {"files": {"root": "checkout", "entries": [{"path": "a.txt", "text": "a\n"}]}}
    ]);
    let seeded = case("pilot_probe_files_seeded", "operator", &[]);
    let mut object = seeded.as_object().expect("case").clone();
    object.insert("seed".into(), seeds);
    let parsed = parse_case(&reorder_seed(object));
    assert!(parsed.is_ok(), "a files seed step is refused: {parsed:?}");
}

/// A case seeded by one `http` step.
fn http_seeded(step: Value) -> Value {
    let seeded = case("pilot_probe_http_seeded", "operator", &[]);
    let mut object = seeded.as_object().expect("case").clone();
    object.insert("seed".into(), json!([{"http": step}]));
    reorder_seed(object)
}

#[test]
fn an_http_seed_step_may_expect_a_tool_failure_on_the_rest_tool_route() {
    let expecting = json!({
        "method": "POST",
        "path": "/api/mcp/synthetic-fixture/tools/fail_first",
        "credential": "none",
        "body": {"key": "synthetic-key"},
        "expect": "tool_failure"
    });
    let parsed = parse_case(&http_seeded(expecting.clone()));
    assert!(
        parsed.is_ok(),
        "a seed step that expects a tool failure is refused: {parsed:?}"
    );
    let mut other = expecting.clone();
    other["expect"] = json!("tool_success");
    let refused = parse_case(&http_seeded(other));
    assert!(
        refused
            .as_ref()
            .is_err_and(|error| error.to_string().contains("expect")),
        "a seed step's expect value other than tool_failure is not refused: {refused:?}"
    );
    let mut off_route = expecting;
    off_route["path"] = json!("/api/comms/send");
    let refused = parse_case(&http_seeded(off_route));
    assert!(
        refused
            .as_ref()
            .is_err_and(|error| error.to_string().contains("expect")),
        "an expected tool failure off the REST tool route is not refused: {refused:?}"
    );
}

/// A case keyed `key` whose request sends `method` to `/probe/stream`.
fn keyed(method: &str, key: &str) -> Value {
    let mut object = case("pilot_probe_any", "operator", &[])
        .as_object()
        .expect("case object")
        .clone();
    object.insert("ledger_key".into(), json!(key));
    object.insert(
        "request".into(),
        json!({"method": method, "path": "/probe/stream", "query": {}, "headers": {}, "body": null}),
    );
    Value::Object(object)
}

#[test]
fn an_any_method_ledger_key_admits_every_request_method() {
    let refused: Vec<String> = ["GET", "POST", "DELETE"]
        .into_iter()
        .filter_map(|method| {
            parse_case(&keyed(method, "HTTP * /probe/stream"))
                .err()
                .map(|error| format!("{method}: {error}"))
        })
        .collect();
    assert!(
        refused.is_empty(),
        "an any-method key refused a request method: {refused:?}"
    );
    let exact = parse_case(&keyed("GET", "HTTP POST /probe/stream"));
    assert!(
        exact
            .as_ref()
            .is_err_and(|error| error.to_string().contains("method")),
        "a POST key admitted a GET: {exact:?}"
    );
    for key in ["HTTP ** /probe/stream", "HTTP G* /probe/stream"] {
        assert!(
            parse_case(&keyed("GET", key)).is_err(),
            "the method key {key:?} was admitted"
        );
    }
}

#[test]
fn a_seed_step_captures_a_header_into_a_placeholder() {
    let step = |capture: Value| {
        json!({
            "method": "POST",
            "path": "/probe/stream",
            "credential": "none",
            "body": {"open": true},
            "capture_header": capture
        })
    };
    let malformed = [
        ("not_a_mapping", json!(["Probe-Session"])),
        ("empty", json!({})),
        ("bare_value", json!({"Probe-Session": "probe_session"})),
        ("upper_placeholder", json!({"Probe-Session": "@Probe@"})),
        ("non_string", json!({"Probe-Session": 7})),
        (
            "shared_placeholder",
            json!({"Probe-Session": "@probe@", "Probe-Other": "@probe@"}),
        ),
    ];
    let admitted: Vec<&str> = malformed
        .iter()
        .filter(|(_, capture)| parse_case(&http_seeded(step(capture.clone()))).is_ok())
        .map(|(label, _)| *label)
        .collect();
    assert!(
        admitted.is_empty(),
        "the loader admitted these capture_header shapes: {admitted:?}"
    );
    let good = parse_case(&http_seeded(step(
        json!({"Probe-Session": "@probe_session@"}),
    )));
    assert!(
        good.is_ok(),
        "the loader refused a capture_header: {good:?}"
    );
}

fn pattern_vector_file() -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/contracts/pattern_normalizer_vectors.json");
    serde_json::from_slice(&std::fs::read(&path).expect("read vectors")).expect("json")
}

#[test]
fn pattern_normalizer_vectors_replay() {
    let file = pattern_vector_file();
    assert_eq!(
        file["window"],
        vector_file()["window"],
        "the two vector files differ in window"
    );
    let window = window_of(&file);
    let mut problems = Vec::new();
    for vector in file["vectors"].as_array().expect("vectors") {
        let id = vector["id"].as_str().unwrap_or("vector");
        match (vector["expect"].as_str(), run_vector(vector, &window)) {
            (Some("pass"), Ok(normalized)) if normalized == vector["normalized"] => {}
            (Some("fail"), Err(error))
                if error
                    .to_string()
                    .contains(vector["error"].as_str().unwrap_or("\u{0}")) => {}
            (_, result) => problems.push(format!("{id}: {result:?}")),
        }
    }
    assert!(
        problems.is_empty(),
        "pattern vectors do not hold: {problems:?}"
    );
}

#[test]
fn the_loader_takes_a_pattern_normalizer() {
    let with = |spec: Value| {
        let mut object = case("pilot_probe_pattern", "operator", &[])
            .as_object()
            .expect("case object")
            .clone();
        let mask = object.remove("mask").expect("mask");
        object.insert("normalizers".into(), json!({"/response/body/text": spec}));
        object.insert("mask".into(), mask);
        Value::Object(object)
    };
    let uuid = "[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}";
    let sample = "00000000-0000-4000-8000-000000000001";
    let parsed = parse_case(&with(
        json!({"name": "pattern", "pattern": uuid, "sample": sample}),
    ));
    assert!(
        parsed.is_ok(),
        "the loader refused a pattern normalizer: {parsed:?}"
    );
    let malformed = [
        ("no_pattern", json!({"name": "pattern"})),
        ("bare_name", json!("pattern")),
        (
            "extra_key",
            json!({"name": "pattern", "pattern": uuid, "after": "x"}),
        ),
        (
            "does_not_compile",
            json!({"name": "pattern", "pattern": "[0-9"}),
        ),
        ("matches_empty", json!({"name": "pattern", "pattern": "a*"})),
    ];
    let admitted: Vec<&str> = malformed
        .iter()
        .filter(|(_, spec)| parse_case(&with(spec.clone())).is_ok())
        .map(|(label, _)| *label)
        .collect();
    assert!(
        admitted.is_empty(),
        "the loader admitted these pattern normalizer shapes: {admitted:?}"
    );
}

/// Why one declaration of the shared rules list does not hold, given the refusal it met.
fn pattern_rule_problem(rule: &Value, refusal: Option<String>) -> Option<String> {
    let id = rule["id"].as_str().unwrap_or("rule");
    match (rule["expect"].as_str(), refusal) {
        (Some("pass"), None) => None,
        (Some("fail"), Some(text)) if text.contains(rule["error"].as_str().unwrap_or("\u{0}")) => {
            None
        }
        (_, Some(text)) => Some(format!("{id}: refused with {text}")),
        (_, None) => Some(format!("{id}: admitted")),
    }
}

#[test]
fn a_pattern_rule_needs_its_sample_and_refuses_a_zero_width_match() {
    let file = pattern_vector_file();
    let problems: Vec<String> = file["rules"]
        .as_array()
        .expect("rules")
        .iter()
        .filter_map(|rule| {
            let refusal = match parse_pattern(&rule["spec"]) {
                Some(Ok(_)) => None,
                Some(Err(error)) => Some(error.to_string()),
                None => Some("not a pattern declaration".to_owned()),
            };
            pattern_rule_problem(rule, refusal)
        })
        .collect();
    assert!(
        problems.is_empty(),
        "these pattern declarations do not hold: {problems:?}"
    );
}

#[test]
fn the_loader_checks_a_pattern_sample_and_refuses_a_zero_width_match() {
    let with = |spec: &Value| {
        let mut object = case("pilot_probe_rule", "operator", &[])
            .as_object()
            .expect("case object")
            .clone();
        let mask = object.remove("mask").expect("mask");
        object.insert("normalizers".into(), json!({"/response/body/text": spec}));
        object.insert("mask".into(), mask);
        Value::Object(object)
    };
    let file = pattern_vector_file();
    let problems: Vec<String> = file["rules"]
        .as_array()
        .expect("rules")
        .iter()
        .filter_map(|rule| {
            let refusal = parse_case(&with(&rule["spec"]))
                .err()
                .map(|error| error.to_string());
            pattern_rule_problem(rule, refusal)
        })
        .collect();
    assert!(
        problems.is_empty(),
        "the loader does not hold these pattern declarations: {problems:?}"
    );
}

/// A synthetic case of the placement row's kind carrying `spec` where the row places it.
pub(super) fn placed_case(row: &Value, spec: &Value) -> Value {
    let kind = row["kind"].as_str().expect("kind");
    let pointer = row["pointer"].as_str().expect("pointer");
    let (ledger_key, call_key, call, response) = match kind {
        "http" => (
            "HTTP GET /api/auth/status",
            "request",
            json!({"method": "GET", "path": "/api/auth/status", "query": {}, "headers": {}, "body": null}),
            json!({"status": 200, "headers": {}, "body": {}}),
        ),
        "mcp" => (
            "MCP HTTP gobby:list_tasks",
            "invocation",
            json!({"transport": "http", "server": "gobby", "tool": "list_tasks", "arguments": {}}),
            json!({"jsonrpc": "2.0", "id": 2, "result": {}}),
        ),
        "ws" => (
            "WS message ping",
            "invocation",
            json!({"frames": ["{\"type\": \"ping\"}"]}),
            json!(["{\"type\": \"pong\"}"]),
        ),
        _ => (
            "CLI gobby status",
            "invocation",
            json!({"argv": ["status"], "stdin": null}),
            json!({"exit": 0, "stdout": "", "stderr": ""}),
        ),
    };
    let id = row["id"].as_str().expect("id").to_lowercase();
    let mut object = Map::new();
    object.insert("schema_version".into(), json!(3));
    object.insert("name".into(), json!(format!("pilot_probe_place_{id}")));
    object.insert("kind".into(), json!(kind));
    object.insert("family".into(), json!("pilot_probe"));
    object.insert("backend".into(), json!("up"));
    object.insert("credential".into(), json!("operator"));
    object.insert("ledger_key".into(), json!(ledger_key));
    object.insert(call_key.into(), call);
    object.insert("response".into(), response);
    match row["at"].as_str() {
        Some("db_delta") => object.insert(
            "db_delta".into(),
            json!([{
                "table": "probe_rows",
                "key": ["id"],
                "columns": ["id", pointer],
                "normalizers": {pointer: spec},
                "order": "set"
            }]),
        ),
        Some("side_effect") => object.insert(
            "side_effects".into(),
            json!([{
                "channel": "pg_notify",
                "match": {"channels": ["probe_events"]},
                "normalizers": {pointer: spec}
            }]),
        ),
        _ => object.insert("normalizers".into(), json!({pointer: spec})),
    };
    object.insert("mask".into(), json!([]));
    Value::Object(object)
}

#[test]
fn the_loader_places_a_pattern_rule_only_on_an_http_or_mcp_response() {
    let file = pattern_vector_file();
    let rules = file["rules"].as_array().expect("rules");
    let spec_of = |id: &Value| {
        rules
            .iter()
            .find(|rule| &rule["id"] == id)
            .map(|rule| rule["spec"].clone())
            .expect("a placement names a declared rule")
    };
    let problems: Vec<String> = file["placements"]
        .as_array()
        .expect("placements")
        .iter()
        .filter_map(|row| {
            let refusal = parse_case(&placed_case(row, &spec_of(&row["rule"])))
                .err()
                .map(|error| error.to_string());
            pattern_rule_problem(row, refusal)
        })
        .collect();
    assert!(
        problems.is_empty(),
        "the loader does not hold these pattern placements: {problems:?}"
    );
}

#[test]
fn a_case_level_pattern_rule_points_under_the_response() {
    let file = pattern_vector_file();
    let rules = file["rules"].as_array().expect("rules");
    let outside: Vec<&Value> = file["placements"]
        .as_array()
        .expect("placements")
        .iter()
        .filter(|row| {
            row["at"] == "response"
                && matches!(row["kind"].as_str(), Some("http" | "mcp"))
                && !row["pointer"]
                    .as_str()
                    .is_some_and(|pointer| pointer.starts_with("/response"))
        })
        .collect();
    let kinds: std::collections::BTreeSet<&str> = outside
        .iter()
        .filter_map(|row| row["kind"].as_str())
        .collect();
    assert_eq!(
        kinds,
        ["http", "mcp"].into_iter().collect(),
        "the placements list needs an http and an mcp row outside /response"
    );
    let problems: Vec<String> = outside
        .iter()
        .filter_map(|row| {
            let spec = rules
                .iter()
                .find(|rule| rule["id"] == row["rule"])
                .map(|rule| rule["spec"].clone())
                .expect("a placement names a declared rule");
            let refusal = parse_case(&placed_case(row, &spec))
                .err()
                .map(|error| error.to_string());
            pattern_rule_problem(row, refusal)
        })
        .collect();
    assert!(
        problems.is_empty(),
        "a pattern rule outside /response is not refused: {problems:?}"
    );
}

/// `/responsefoo` and `/responses` are not under `/response`, so a pattern rule there is refused.
#[test]
fn a_pointer_that_only_shares_the_response_text_prefix_is_refused() {
    let file = pattern_vector_file();
    let rules = file["rules"].as_array().expect("rules");
    let lookalikes: Vec<&Value> = file["placements"]
        .as_array()
        .expect("placements")
        .iter()
        .filter(|row| {
            row["at"] == "response"
                && matches!(row["kind"].as_str(), Some("http" | "mcp"))
                && row["pointer"].as_str().is_some_and(|pointer| {
                    pointer.starts_with("/response")
                        && pointer != "/response"
                        && !pointer.starts_with("/response/")
                })
        })
        .collect();
    let kinds: std::collections::BTreeSet<&str> = lookalikes
        .iter()
        .filter_map(|row| row["kind"].as_str())
        .collect();
    assert_eq!(
        kinds,
        ["http", "mcp"].into_iter().collect(),
        "the placements list needs an http and an mcp row that only shares the /response prefix"
    );
    let problems: Vec<String> = lookalikes
        .iter()
        .filter_map(|row| {
            let spec = rules
                .iter()
                .find(|rule| rule["id"] == row["rule"])
                .map(|rule| rule["spec"].clone())
                .expect("a placement names a declared rule");
            let refusal = parse_case(&placed_case(row, &spec))
                .err()
                .map(|error| error.to_string());
            pattern_rule_problem(row, refusal)
        })
        .collect();
    assert!(
        problems.is_empty(),
        "a pointer sharing only the /response prefix is admitted: {problems:?}"
    );
}

#[test]
fn a_later_seed_step_cannot_capture_into_a_bound_placeholder() {
    let step = |header: &str, placeholder: &str| {
        json!({"http": {
            "method": "POST",
            "path": "/probe/stream",
            "credential": "none",
            "body": {"open": true},
            "capture_header": {header: placeholder}
        }})
    };
    let seeded = |first: &str, second: &str| {
        let mut object = case("pilot_probe_two_steps", "operator", &[])
            .as_object()
            .expect("case object")
            .clone();
        object.insert(
            "seed".into(),
            json!([step("Probe-Session", first), step("Probe-Other", second)]),
        );
        reorder_seed(object)
    };
    let distinct = parse_case(&seeded("@probe_first@", "@probe_second@"));
    assert!(
        distinct.is_ok(),
        "the loader refused two distinct captures: {distinct:?}"
    );
    let rebound = parse_case(&seeded("@probe_first@", "@probe_first@"));
    assert!(
        rebound
            .as_ref()
            .is_err_and(|error| error.to_string().contains("capture_header")),
        "the loader admitted a placeholder that an earlier seed step bound: {rebound:?}"
    );
}

/// Put `seed` after `request`, where the key order holds it.
pub(super) fn reorder_seed(object: Map<String, Value>) -> Value {
    let mut ordered = Map::new();
    for (key, value) in &object {
        if key == "seed" {
            continue;
        }
        ordered.insert(key.clone(), value.clone());
        if key == "request" {
            ordered.insert("seed".into(), object["seed"].clone());
        }
    }
    Value::Object(ordered)
}

#[test]
fn r4_as_recorded_order() {
    let window = window_of(&vector_file());
    let entry = json!({"table": "tasks", "key": ["id"], "order": "as_recorded", "normalizers": {}});
    let after = [
        row(json!({"id": "b", "title": "second"})),
        row(json!({"id": "a", "title": "first"})),
    ];
    let delta = table_delta(&[], &after, &entry, &window).expect("delta");
    let ids: Vec<&str> = delta["added"]
        .as_array()
        .expect("added")
        .iter()
        .filter_map(|image| image["id"].as_str())
        .collect();
    assert_eq!(
        ids,
        ["b", "a"],
        "added rows are sorted by key under as_recorded"
    );
}

#[test]
fn r5_ts_rank_vectors() {
    assert_eq!(
        replay_vectors("ts_rank"),
        3,
        "the ts_rank vectors are not all present"
    );
}

#[test]
fn r6_seq_rank_vectors() {
    assert_eq!(
        replay_vectors("seq_rank"),
        3,
        "the seq_rank vectors are not all present"
    );
}

#[test]
fn r7_alias_vectors() {
    assert_eq!(
        replay_vectors("alias"),
        3,
        "the alias vectors are not all present"
    );
}

#[test]
fn r7_seconds_text_vectors() {
    assert_eq!(
        replay_vectors("seconds_text"),
        3,
        "the seconds_text vectors are not all present"
    );
}

#[test]
fn r8_changed_only_form() {
    let window = window_of(&vector_file());
    let entry = json!({"table": "config_store", "key": ["key"], "order": "set", "normalizers": {}});
    let before = [row(json!({"key": "a.b", "value": "\"one\""}))];
    let after = [row(json!({"key": "a.b", "value": "\"two\""}))];
    let delta = table_delta(&before, &after, &entry, &window).expect("delta");
    assert_eq!(
        delta["changed"],
        json!([{"key": {"key": "a.b"}, "column": "value", "change": "changed"}]),
        "a denied column's change shows its values"
    );
    let added = table_delta(&[], &after, &entry, &window).expect("delta");
    assert_eq!(
        added["added"],
        json!([{"key": "a.b", "value": "@denied@"}]),
        "a denied column shows its value in an added image"
    );
}

#[test]
fn r9_pilot_vector_file_replays() {
    assert_eq!(
        replay_vectors(""),
        12,
        "the pilot vector file has 12 vectors"
    );
}

/// A CORS preflight answer with allowlisted, access-control-* and other headers.
const CORS_ANSWER: &[u8] = b"HTTP/1.1 200 OK\r\ncontent-type: text/plain; charset=utf-8\r\nAccess-Control-Max-Age: 600\r\naccess-control-allow-origin: http://localhost:5173\r\nAccess-Control-Allow-Methods: GET, OPTIONS\r\naccess-control-allow-credentials: true\r\nset-cookie: synthetic=1; Path=/\r\nvary: Origin\r\ncontent-length: 2\r\n\r\nOK";

#[test]
fn an_opted_in_case_keeps_its_access_control_headers_in_name_order() {
    // Golden (Python http_corpus.normalize_response with cors_headers): the allowlisted headers
    // first, then each access-control-* header by name; set-cookie and vary are absent.
    let (status, headers, body) =
        parse_response_for_case(CORS_ANSWER, true).expect("the response parses");
    assert_eq!(status, 200);
    let names: Vec<&str> = headers.keys().map(String::as_str).collect();
    assert_eq!(
        names,
        [
            "content-type",
            "access-control-allow-credentials",
            "access-control-allow-methods",
            "access-control-allow-origin",
            "access-control-max-age",
        ],
        "an opted-in case does not keep exactly its allowlisted and access-control-* headers"
    );
    assert_eq!(
        headers["access-control-allow-origin"],
        json!("http://localhost:5173")
    );
    assert_eq!(body, json!("OK"));
}

#[test]
fn the_loader_accepts_a_case_that_opts_in_to_cors_headers() {
    let mut object = case("pilot_probe_cors", "none", &[])
        .as_object()
        .expect("case object")
        .clone();
    let mask = object.remove("mask").expect("mask");
    object.insert("cors_headers".into(), json!(true));
    object.insert("mask".into(), mask);
    let opted_in = Value::Object(object);
    let parsed = parse_case(&opted_in);
    assert!(
        parsed.is_ok(),
        "the loader refuses the cors_headers key: {parsed:?}"
    );
    let checked = check_pilot_keys(&opted_in);
    assert!(
        checked.is_ok(),
        "the pilot check refuses the cors_headers key: {checked:?}"
    );
}

#[test]
fn the_loader_refuses_a_cors_headers_value_other_than_true() {
    for value in [json!(false), json!("true"), json!(1), Value::Null] {
        let mut object = case("pilot_probe_cors", "none", &[])
            .as_object()
            .expect("case object")
            .clone();
        let mask = object.remove("mask").expect("mask");
        object.insert("cors_headers".into(), value.clone());
        object.insert("mask".into(), mask);
        let parsed = parse_case(&Value::Object(object));
        assert!(
            parsed.is_err(),
            "the loader accepts cors_headers {value}: {parsed:?}"
        );
    }
}

#[test]
fn a_case_without_the_key_keeps_only_its_allowlisted_headers() {
    let (_, headers, _) = parse_response_for_case(CORS_ANSWER, false).expect("the response parses");
    let names: Vec<&str> = headers.keys().map(String::as_str).collect();
    assert_eq!(names, ["content-type"]);
}

/// `case` with `side_effects` placed between `response` and `mask`, as the key order requires.
fn case_with_side_effects(name: &str, side_effects: Value) -> Value {
    let mut object = case(name, "none", &[])
        .as_object()
        .expect("case object")
        .clone();
    let mask = object.remove("mask").expect("mask");
    object.insert("side_effects".into(), side_effects);
    object.insert("mask".into(), mask);
    Value::Object(object)
}

#[test]
fn a_catalog_case_validates_qdrant_state_captures() {
    let valid_wait = json!({"collection": "tools@retired", "deadline_seconds": 0.5});
    for matched in [
        json!({}),
        json!({"wait_for_absent": valid_wait}),
        json!({"wait_for_absent": valid_wait, "switch_graph": "promoted"}),
    ] {
        let value = case_with_side_effects(
            "catalog_probe_qdrant_state",
            json!([{"channel": "qdrant_state", "match": matched}]),
        );
        parse_case(&value).expect("the loader accepts a valid Qdrant capture");
    }
    for (matched, detail) in [
        (json!({"extra": true}), "has unknown match keys"),
        (
            json!({"switch_graph": "promoted"}),
            "switch_graph requires wait_for_absent",
        ),
        (
            json!({"switch_graph": "retired", "wait_for_absent": valid_wait}),
            "switch_graph must be staged or promoted",
        ),
        (
            json!({"wait_for_absent": {"collection": "tools"}}),
            "needs exactly collection and deadline_seconds",
        ),
        (
            json!({"wait_for_absent": {"collection": "tools@", "deadline_seconds": 1}}),
            "needs a valid collection name",
        ),
        (
            json!({"wait_for_absent": {"collection": "tools", "deadline_seconds": true}}),
            "must be a finite positive number",
        ),
    ] {
        let value = case_with_side_effects(
            "catalog_probe_qdrant_state",
            json!([{"channel": "qdrant_state", "match": matched}]),
        );
        let error = parse_case(&value).expect_err("the loader refuses an invalid Qdrant capture");
        assert!(error.to_string().contains(detail), "{error}");
    }
}

#[test]
fn a_catalog_case_may_name_the_provider_loopback_channel() {
    // A loopback provider fake's request log is a case side effect (Python `corpus_v3.CHANNELS`).
    let listed = case_with_side_effects(
        "catalog_probe_loopback",
        json!([{"channel": "provider_loopback", "match": {"fakes": ["synthetic_llm"]}}]),
    );
    let refusal = parse_case(&listed).err().map(|error| error.to_string());
    assert!(
        refusal.is_none(),
        "the loader refused a provider_loopback side effect: {refusal:?}"
    );
    for (what, matched) in [
        ("no fakes", json!({})),
        ("an empty list", json!({"fakes": []})),
        ("a blank name", json!({"fakes": [""]})),
        ("a non-list", json!({"fakes": "synthetic_llm"})),
    ] {
        let unnamed = case_with_side_effects(
            "catalog_probe_loopback",
            json!([{"channel": "provider_loopback", "match": matched}]),
        );
        let refusal = parse_case(&unnamed).err().map(|error| error.to_string());
        assert!(
            refusal
                .as_deref()
                .is_some_and(|text| text.contains("fakes")),
            "{what} loads: {refusal:?}"
        );
    }
}

#[test]
fn a_catalog_case_validates_stub_calls_captures() {
    // A run-local stub's call log is a case side effect (Python `corpus_v3.CHANNELS` and
    // `stubs.stub_calls_problem`).
    for matched in [
        json!({"stubs": ["synthstub"]}),
        json!({"stubs": ["synthstub", "otherstub"], "order": "argv"}),
    ] {
        let listed = case_with_side_effects(
            "catalog_probe_stub_calls",
            json!([{"channel": "stub_calls", "match": matched}]),
        );
        let refusal = parse_case(&listed).err().map(|error| error.to_string());
        assert!(
            refusal.is_none(),
            "the loader refused the stub_calls capture {matched}: {refusal:?}"
        );
    }
    for (matched, detail) in [
        (json!({}), "stubs list"),
        (json!({"stubs": []}), "stubs list"),
        (json!({"stubs": "synthstub"}), "stubs list"),
        (json!({"stubs": [""]}), "bare executable name"),
        (json!({"stubs": ["sub/synthstub"]}), "bare executable name"),
        (json!({"stubs": [".."]}), "bare executable name"),
        (json!({"stubs": ["synthstub", "synthstub"]}), "twice"),
        (json!({"stubs": ["synthstub"], "order": "arrival"}), "order"),
        (
            json!({"stubs": ["synthstub"], "extra": true}),
            "unknown match keys",
        ),
    ] {
        let value = case_with_side_effects(
            "catalog_probe_stub_calls",
            json!([{"channel": "stub_calls", "match": matched}]),
        );
        let refusal = parse_case(&value).err().map(|error| error.to_string());
        assert!(
            refusal
                .as_deref()
                .is_some_and(|text| text.contains("stub_calls") && text.contains(detail)),
            "{matched} loads or names another refusal: {refusal:?}"
        );
    }
}

#[test]
fn a_catalog_case_validates_provider_loopback_order() {
    for (order, accepted) in [
        (json!("request"), true),
        (json!("arrival"), false),
        (Value::Null, false),
    ] {
        let candidate = case_with_side_effects(
            "catalog_probe_loopback_order",
            json!([{"channel": "provider_loopback", "match": {"fakes": ["synthetic_llm"], "order": order}}]),
        );
        let refusal = parse_case(&candidate).err().map(|error| error.to_string());
        if accepted {
            assert!(refusal.is_none(), "request order was refused: {refusal:?}");
        } else {
            assert!(
                refusal.as_deref().is_some_and(|text| text
                    .contains("a provider_loopback side effect's order is absent or \"request\"")),
                "invalid order {order} must be refused: {refusal:?}"
            );
        }
    }
}

/// `case` whose request is a multipart POST built from `request` fields over a null body.
fn multipart_case(request: Value) -> Value {
    let mut object = case("catalog_probe_multipart", "none", &[])
        .as_object()
        .expect("case object")
        .clone();
    let mut sent = json!({"method": "POST", "path": "/api/auth/status", "query": {}, "headers": {}, "body": null});
    for (key, value) in request.as_object().expect("request fields") {
        sent[key] = value.clone();
    }
    object.insert("request".into(), sent);
    object.insert("ledger_key".into(), json!("HTTP POST /api/auth/status"));
    Value::Object(object)
}

fn synthetic_parts() -> Value {
    json!([
        {"name": "scope", "value": "project"},
        {"name": "file", "filename": "synthetic.zip", "content_type": "application/zip",
         "content_base64": "UEsDBHN5bnRoZXRpYw=="}
    ])
}

#[test]
fn the_loader_refuses_a_multipart_request_with_a_body_or_a_malformed_part() {
    let listed = multipart_case(json!({"multipart": synthetic_parts()}));
    let refusal = parse_case(&listed).err().map(|error| error.to_string());
    assert!(
        refusal.is_none(),
        "the loader refused a multipart request: {refusal:?}"
    );
    let file_part = synthetic_parts()[1].clone();
    let mut without_bytes = file_part.clone();
    without_bytes
        .as_object_mut()
        .expect("file part")
        .remove("content_base64");
    let mut not_base64 = file_part.clone();
    not_base64["content_base64"] = json!("not base64!");
    let mut extra = synthetic_parts()[0].clone();
    extra["extra"] = json!("x");
    for (what, request) in [
        (
            "a body beside the parts",
            json!({"body": {"name": "x"}, "multipart": synthetic_parts()}),
        ),
        ("no parts", json!({"multipart": []})),
        (
            "a part without a name",
            json!({"multipart": [{"value": "project"}]}),
        ),
        (
            "a file part without bytes",
            json!({"multipart": [without_bytes]}),
        ),
        (
            "bytes that are not base64",
            json!({"multipart": [not_base64]}),
        ),
        ("a part with an unknown key", json!({"multipart": [extra]})),
    ] {
        let refusal = parse_case(&multipart_case(request))
            .err()
            .map(|error| error.to_string());
        assert!(
            refusal
                .as_deref()
                .is_some_and(|text| text.contains("multipart")),
            "{what} loads: {refusal:?}"
        );
    }
}

#[test]
fn a_multipart_body_encodes_its_parts_in_order_under_one_boundary() {
    let parts = synthetic_parts();
    let (content_type, body) = multipart_body(parts.as_array().expect("parts"));
    assert_eq!(
        content_type,
        "multipart/form-data; boundary=gobby-corpus-multipart"
    );
    let expected = [
        &b"--gobby-corpus-multipart\r\nContent-Disposition: form-data; name=\"scope\"\r\n\r\nproject\r\n"[..],
        b"--gobby-corpus-multipart\r\nContent-Disposition: form-data; name=\"file\"; filename=\"synthetic.zip\"\r\nContent-Type: application/zip\r\n\r\nPK\x03\x04synthetic\r\n",
        b"--gobby-corpus-multipart--\r\n",
    ]
    .concat();
    assert_eq!(
        String::from_utf8_lossy(&body),
        String::from_utf8_lossy(&expected),
        "the multipart body differs"
    );
    let holding = json!([{"name": "note", "value": "--gobby-corpus-multipart"}]);
    let (content_type, _) = multipart_body(holding.as_array().expect("parts"));
    assert_eq!(
        content_type, "multipart/form-data; boundary=gobby-corpus-multipart-",
        "the boundary was not lengthened past a part that holds it"
    );
}

/// `case` with `seed` in its key-order place after `request`.
fn seeded_case(name: &str, seeds: Value) -> Value {
    let mut object = case(name, "operator", &[])
        .as_object()
        .expect("case object")
        .clone();
    object.insert("seed".into(), seeds);
    reorder_seed(object)
}

#[test]
fn a_catalog_case_validates_qdrant_holds() {
    let hold =
        |args: Value| seeded_case("catalog_probe_qdrant_hold", json!([{"hold_qdrant": args}]));
    let valid = json!({"method": "DELETE", "path_prefix": "/collections/tools", "nth": 1});
    parse_case(&hold(valid)).expect("the loader accepts a valid Qdrant hold");
    for (args, detail) in [
        (json!([]), "must be an object"),
        (
            json!({"method": "GET"}),
            "needs exactly method, path_prefix and nth",
        ),
        (
            json!({"method": "get", "path_prefix": "/collections", "nth": 1}),
            "supported uppercase HTTP method",
        ),
        (
            json!({"method": "GET", "path_prefix": "collections", "nth": 1}),
            "path_prefix must start with '/'",
        ),
        (
            json!({"method": "GET", "path_prefix": "/collections", "nth": 1.5}),
            "nth must be a positive integer",
        ),
    ] {
        let error = parse_case(&hold(args)).expect_err("the loader refuses an invalid Qdrant hold");
        assert!(error.to_string().contains(detail), "{error}");
    }
}

#[test]
fn a_catalog_case_validates_daemon_restarts() {
    let restart =
        |args: Value| seeded_case("catalog_probe_restart", json!([{"restart_daemon": args}]));
    let own_restart = |args: Value| {
        let mut case = restart(args);
        let object = case.as_object_mut().expect("case object");
        object.insert("daemon".into(), json!("own"));
        Value::Object(
            super::corpus_pilot::V3_KEY_ORDER
                .into_iter()
                .filter_map(|key| object.remove(key).map(|value| (key.to_owned(), value)))
                .collect(),
        )
    };
    let qdrant = json!({"qdrant": true, "timeout_seconds": 30});
    parse_case(&own_restart(qdrant.clone())).expect("the loader accepts restarting a Qdrant case");
    let fake = json!({"fake": "synthetic-llm", "count": 2, "timeout_seconds": 0.5});
    parse_case(&own_restart(fake)).expect("the loader accepts restarting a loopback case");

    let error = parse_case(&restart(qdrant)).expect_err("a restart requires an owned daemon");
    assert!(
        error
            .to_string()
            .contains("restart_daemon requires \"daemon\": \"own\""),
        "{error}"
    );
    for (args, detail) in [
        (
            json!({"qdrant": true}),
            "needs fake, count and timeout_seconds, or qdrant and timeout_seconds",
        ),
        (
            json!({"qdrant": true, "timeout_seconds": 31}),
            "timeout_seconds must be greater than 0 and at most 30",
        ),
        (
            json!({"qdrant": false, "timeout_seconds": 30}),
            "qdrant must be true",
        ),
        (
            json!({"fake": "", "count": 1, "timeout_seconds": 30}),
            "fake must be a nonempty name",
        ),
        (
            json!({"fake": "synthetic-llm", "count": true, "timeout_seconds": 30}),
            "count must be a positive integer",
        ),
    ] {
        let error =
            parse_case(&own_restart(args)).expect_err("the loader refuses an invalid restart");
        assert!(error.to_string().contains(detail), "{error}");
    }
}

#[test]
fn a_catalog_case_may_seed_files_and_symlinks_with_mtimes() {
    // File and symlink seeds write into the case checkout (Python `recorder_v3_seeds.SEED_KINDS`).
    let seeds = json!([
        {"project": {}},
        {"file": {"path": "plans/real.md", "text": "synthetic\n", "mtime": "2026-01-02T03:04:05+00:00"}},
        {"symlink": {"path": "plans/link.md", "target": "real.md", "mtime": "2026-01-02T03:04:05+00:00"}}
    ]);
    let refusal = parse_case(&seeded_case("catalog_probe_files", seeds))
        .err()
        .map(|error| error.to_string());
    assert!(
        refusal.is_none(),
        "the loader refused file and symlink seeds: {refusal:?}"
    );
}

#[test]
fn a_catalog_case_may_wait_for_held_seed_requests() {
    let seeds = json!([
        {"wait_held": {"fake": "synthetic-model", "count": 2, "timeout_seconds": 5}}
    ]);
    let refusal = parse_case(&seeded_case("catalog_probe_wait_held", seeds))
        .err()
        .map(|error| error.to_string());
    assert!(
        refusal.is_none(),
        "the loader refused the held wait: {refusal:?}"
    );
}

#[test]
fn a_catalog_git_step_may_stage_remove_push_to_an_origin_and_install_hooks() {
    // The git step's further keys (Python `corpus_v3.GIT_STEP_KEYS`).
    let seeds = json!([
        {"project": {}},
        {
            "git": "synthetic",
            "staged": {"c.txt": "c\n"},
            "removed": ["b.txt"],
            "origin": {"dir": "origins/synthetic", "push": {"trunk": "trunk"}, "hooks": {}},
            "hooks": {"pre-commit": "#!/bin/sh\nexit 1\n"}
        }
    ]);
    let refusal = parse_case(&seeded_case("catalog_probe_git_steps", seeds))
        .err()
        .map(|error| error.to_string());
    assert!(
        refusal.is_none(),
        "the loader refused the new git step keys: {refusal:?}"
    );
}

#[test]
fn a_catalog_case_may_name_the_git_delta_channel() {
    // A git_delta effect names the repositories it snapshots (Python `corpus_v3.CHANNELS`).
    let listed = case_with_side_effects(
        "catalog_probe_git_delta",
        json!([{"channel": "git_delta", "match": {"repos": ["checkout", "wt-side"]}}]),
    );
    let refusal = parse_case(&listed).err().map(|error| error.to_string());
    assert!(
        refusal.is_none(),
        "the loader refused a git_delta side effect: {refusal:?}"
    );
    for (what, matched) in [
        ("no repos", json!({})),
        ("an empty list", json!({"repos": []})),
        ("an absolute path", json!({"repos": ["/tmp/elsewhere"]})),
        ("an escaping path", json!({"repos": ["../elsewhere"]})),
        ("a non-list", json!({"repos": "checkout"})),
    ] {
        let unnamed = case_with_side_effects(
            "catalog_probe_git_delta",
            json!([{"channel": "git_delta", "match": matched}]),
        );
        let refusal = parse_case(&unnamed).err().map(|error| error.to_string());
        assert!(
            refusal
                .as_deref()
                .is_some_and(|text| text.contains("repos")),
            "{what} loads: {refusal:?}"
        );
    }
}

#[test]
fn a_catalog_case_validates_git_delta_paths() {
    for (paths, accepted) in [
        (json!([]), true),
        (json!(["src/main.rs"]), true),
        (json!(["/tmp/elsewhere"]), false),
        (json!(["../elsewhere"]), false),
        (json!([5]), false),
        (json!("src/main.rs"), false),
    ] {
        let candidate = case_with_side_effects(
            "catalog_probe_git_delta_paths",
            json!([{"channel": "git_delta", "match": {"repos": ["checkout"], "paths": paths}}]),
        );
        let refusal = parse_case(&candidate).err().map(|error| error.to_string());
        if accepted {
            assert!(
                refusal.is_none(),
                "valid paths {paths} were refused: {refusal:?}"
            );
        } else {
            assert!(
                refusal.as_deref().is_some_and(|text| text.contains(
                    "a git_delta side effect's paths are relative paths in the repository"
                )),
                "invalid paths {paths} must be refused: {refusal:?}"
            );
        }
    }
}

/// The multipart parts of a platform probe request: one file part and one form field.
fn multipart_parts() -> Value {
    json!([
        {"name": "file", "filename": "note.txt", "content_type": "text/plain",
         "content_base64": "aGVsbG8gcHJvYmU="},
        {"name": "purpose", "value": "chat"}
    ])
}

/// A POST probe request with the given extra request keys (`multipart`, `content`, `body`).
fn probe_request(extra: &[(&str, Value)]) -> Value {
    let mut request = json!({
        "method": "POST", "path": "/api/chat/attachments", "query": {}, "headers": {}, "body": null
    });
    for (key, value) in extra {
        request[*key] = value.clone();
    }
    request
}

/// An http case on the probe route with `request`, and `platform_http` right before `mask`.
fn platform_case(platform_http: Option<Value>, request: Value) -> Value {
    let mut object = case("pilot_probe_platform", "none", &[])
        .as_object()
        .expect("case object")
        .clone();
    object.insert(
        "ledger_key".into(),
        json!("HTTP POST /api/chat/attachments"),
    );
    object.insert("request".into(), request);
    let mask = object.remove("mask").expect("mask");
    if let Some(value) = platform_http {
        object.insert("platform_http".into(), value);
    }
    object.insert("mask".into(), mask);
    Value::Object(object)
}

/// A REST-transport MCP case whose invocation is `invocation`.
fn rest_case(invocation: Value, response: Value) -> Value {
    json!({
        "schema_version": 3,
        "name": "pilot_probe_rest",
        "kind": "mcp",
        "family": "pilot_probe",
        "backend": "up",
        "credential": "operator",
        "ledger_key": "MCP gobby-probe:probe",
        "invocation": invocation,
        "response": response,
        "mask": []
    })
}

#[test]
fn the_loader_accepts_the_platform_case_keys() {
    // Python corpus_v3: platform_http true on an http case, a multipart or raw request body with
    // a null body, and expected_status on a REST invocation.
    let raw = json!({"content_type": "application/octet-stream", "base64": "AAEC"});
    let accepted = [
        platform_case(
            Some(json!(true)),
            probe_request(&[("multipart", multipart_parts())]),
        ),
        platform_case(None, probe_request(&[("content", raw)])),
        rest_case(
            json!({"transport": "rest", "server": "gobby-probe", "tool": "probe",
                   "arguments": {}, "expected_status": 404}),
            json!({"detail": "probe"}),
        ),
    ];
    for value in &accepted {
        let parsed = parse_case(value);
        assert!(
            parsed.is_ok(),
            "the loader refuses a platform case key: {parsed:?}"
        );
        let checked = check_pilot_keys(value);
        assert!(
            checked.is_ok(),
            "the pilot check refuses a platform case key: {checked:?}"
        );
    }
}

#[test]
fn the_loader_refuses_a_malformed_platform_case_key() {
    let raw = json!({"content_type": "application/octet-stream", "base64": "AAEC"});
    let malformed = [
        (
            "multipart with a body",
            platform_case(
                None,
                probe_request(&[("multipart", multipart_parts()), ("body", json!({}))]),
            ),
        ),
        (
            "multipart and content",
            platform_case(
                None,
                probe_request(&[("multipart", multipart_parts()), ("content", raw)]),
            ),
        ),
        (
            "a part without a name",
            platform_case(
                None,
                probe_request(&[("multipart", json!([{"value": "x"}]))]),
            ),
        ),
        (
            "a part with a value and content_base64",
            platform_case(
                None,
                probe_request(&[(
                    "multipart",
                    json!([{"name": "f", "value": "x", "content_base64": ""}]),
                )]),
            ),
        ),
        (
            "content without base64",
            platform_case(
                None,
                probe_request(&[("content", json!({"content_type": "text/plain"}))]),
            ),
        ),
        (
            "expected_status off the REST transport",
            rest_case(
                json!({"transport": "http", "server": "gobby-probe", "tool": "probe",
                       "arguments": {}, "expected_status": 404}),
                json!({"jsonrpc": "2.0", "id": 2, "result": {}}),
            ),
        ),
        (
            "an expected_status that is not an integer",
            rest_case(
                json!({"transport": "rest", "server": "gobby-probe", "tool": "probe",
                       "arguments": {}, "expected_status": "404"}),
                json!({"detail": "probe"}),
            ),
        ),
        (
            "platform_http false",
            platform_case(Some(json!(false)), probe_request(&[])),
        ),
    ];
    for (form, value) in &malformed {
        let parsed = parse_case(value).and_then(|_| check_pilot_keys(value));
        assert!(parsed.is_err(), "the loader accepts {form}");
    }
}

#[test]
fn the_loader_refuses_request_base64_that_does_not_decode_strictly() {
    // Python base64.b64decode(text, validate=True) refuses a character outside the alphabet, a
    // missing pad and an embedded newline, for a multipart file part (http_corpus.check_multipart)
    // and for content (platform_http) alike.
    for text in ["not base64!!", "AAE", "AA\nEC"] {
        let content = json!({"content_type": "application/octet-stream", "base64": text});
        let part = json!([{"name": "file", "filename": "probe.bin",
                           "content_type": "application/octet-stream", "content_base64": text}]);
        for (form, request, refusal) in [
            (
                "content",
                probe_request(&[("content", content)]),
                "content's base64 is not valid base64",
            ),
            (
                "multipart",
                probe_request(&[("multipart", part)]),
                "multipart content_base64 is not base64",
            ),
        ] {
            let value = platform_case(Some(json!(true)), request);
            let refused = parse_case(&value).and_then(|_| check_pilot_keys(&value));
            let detail = refused.map_or_else(|error| error.to_string(), |_| String::new());
            assert!(
                detail.contains(refusal),
                "the loader accepts {form} base64 {text:?}: {detail:?}"
            );
        }
    }
}

/// A field part and a file part in the request part shapes every corpus case shares.
fn shared_shape_parts() -> Value {
    json!([
        {"name": "purpose", "value": "chat"},
        {"name": "file", "filename": "note.txt", "content_type": "text/plain",
         "content_base64": "aGVsbG8gcHJvYmU="}
    ])
}

/// The loader's refusal of a platform probe case whose request lists `parts`, or None.
fn parts_refusal(parts: Value) -> Option<String> {
    let value = platform_case(Some(json!(true)), probe_request(&[("multipart", parts)]));
    parse_case(&value)
        .and_then(|_| check_pilot_keys(&value))
        .err()
        .map(|error| error.to_string())
}

#[test]
fn a_platform_case_takes_the_shared_field_and_file_part_shapes() {
    // Python corpus_v3: each part is exactly a field {name, value} or a file {name, filename,
    // content_type, content_base64}, every key but a field's value non-empty, and the bytes base64.
    let accepted = parts_refusal(shared_shape_parts());
    assert!(
        accepted.is_none(),
        "the loader refuses the shared part shapes: {accepted:?}"
    );
    let file = shared_shape_parts()[1].clone();
    let mut without_type = file.clone();
    without_type
        .as_object_mut()
        .expect("file part")
        .remove("content_type");
    let mut blank_filename = file.clone();
    blank_filename["filename"] = json!("");
    let mut not_base64 = file;
    not_base64["content_base64"] = json!("not base64!");
    let mut unknown_key = shared_shape_parts()[0].clone();
    unknown_key["extra"] = json!("x");
    let loaded: Vec<&str> = [
        (
            "a field with an empty name",
            json!({"name": "", "value": "chat"}),
        ),
        (
            "a field with a filename",
            json!({"name": "purpose", "filename": "note.txt", "value": "chat"}),
        ),
        ("a file without its content type", without_type),
        ("a file with an empty filename", blank_filename),
        ("a file whose bytes are not base64", not_base64),
        ("a part with an unknown key", unknown_key),
    ]
    .into_iter()
    .filter(|(_, part)| {
        !parts_refusal(json!([part]))
            .as_deref()
            .is_some_and(|text| text.contains("multipart"))
    })
    .map(|(what, _)| what)
    .collect();
    assert!(
        loaded.is_empty(),
        "the loader takes parts off the shared shapes: {loaded:?}"
    );
}

#[test]
fn a_platform_case_refuses_the_text_and_base64_part_forms() {
    let loaded: Vec<&str> = [
        (
            "a field as text",
            json!({"name": "purpose", "text": "chat"}),
        ),
        (
            "a file as text",
            json!({"name": "file", "filename": "note.txt", "content_type": "text/plain",
                   "text": "hello probe"}),
        ),
        (
            "a file as base64",
            json!({"name": "file", "filename": "note.txt", "content_type": "text/plain",
                   "base64": "aGVsbG8gcHJvYmU="}),
        ),
        (
            "a file as text without a content type",
            json!({"name": "file", "filename": "note.txt", "text": "hello probe"}),
        ),
    ]
    .into_iter()
    .filter(|(_, part)| {
        !parts_refusal(json!([part]))
            .as_deref()
            .is_some_and(|text| text.contains("multipart"))
    })
    .map(|(what, _)| what)
    .collect();
    assert!(
        loaded.is_empty(),
        "the loader accepts the text and base64 part forms: {loaded:?}"
    );
}
