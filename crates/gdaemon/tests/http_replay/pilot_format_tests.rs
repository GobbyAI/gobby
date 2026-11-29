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
fn case(name: &str, credential: &str, extra: &[(&str, Value)]) -> Value {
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
const GRANT_FORMS: [&str; 7] = [
    "grant_tampered",
    "grant_wrong_deployment",
    "grant_wrong_schema",
    "grant_wrong_api_contract",
    "grant_stale_epoch",
    "grant_expired",
    "grant_revoked",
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
fn reorder_seed(object: Map<String, Value>) -> Value {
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
    assert_eq!(replay_vectors(""), 9, "the pilot vector file has 9 vectors");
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
