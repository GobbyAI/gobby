//! An `http` seed step's `capture_edge` on the Rust side: the loader admits the good shape and
//! refuses every malformed shape of the vector file the Python loader also reads, and refuses a
//! capture into a placeholder another capture already bound.

use std::path::PathBuf;

use serde_json::{Map, Value, json};

use super::corpus::parse_case;

fn vectors() -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/contracts/edge_capture_vectors.json");
    serde_json::from_slice(&std::fs::read(&path).expect("read vectors")).expect("json")
}

/// A minimal valid HTTP case seeded by `seed`, in the v3 key order.
fn seeded(seed: Value) -> Value {
    let mut object = Map::new();
    object.insert("schema_version".into(), json!(3));
    object.insert("name".into(), json!("pilot_probe_edge_capture"));
    object.insert("kind".into(), json!("http"));
    object.insert("family".into(), json!("pilot_probe"));
    object.insert("backend".into(), json!("up"));
    object.insert("credential".into(), json!("operator"));
    object.insert("ledger_key".into(), json!("HTTP GET /api/auth/status"));
    object.insert(
        "request".into(),
        json!({"method": "GET", "path": "/api/auth/status", "query": {}, "headers": {}, "body": null}),
    );
    object.insert("seed".into(), seed);
    object.insert(
        "response".into(),
        json!({"status": 200, "headers": {"content-type": "application/json"}, "body": {}}),
    );
    object.insert("mask".into(), json!([]));
    Value::Object(object)
}

fn edge_step(capture: &Value) -> Value {
    json!({"http": {
        "method": "POST",
        "path": "/probe/decide",
        "credential": "none",
        "body": {"ask": "pick one"},
        "capture_edge": capture
    }})
}

#[test]
fn the_loader_refuses_each_malformed_capture_edge() {
    let file = vectors();
    let admitted: Vec<&str> = file["malformed"]
        .as_array()
        .expect("malformed rows")
        .iter()
        .filter(|row| parse_case(&seeded(json!([edge_step(&row["capture"])]))).is_ok())
        .map(|row| row["label"].as_str().expect("label"))
        .collect();
    assert!(
        admitted.is_empty(),
        "the loader admitted these capture_edge shapes: {admitted:?}"
    );
    let good = parse_case(&seeded(json!([edge_step(&file["good"])])));
    assert!(good.is_ok(), "the loader refused a capture_edge: {good:?}");
}

#[test]
fn capture_edge_cannot_bind_a_placeholder_another_capture_bound() {
    let file = vectors();
    let placeholder = file["good"]["fields"]
        .as_object()
        .and_then(|fields| fields.values().next())
        .cloned()
        .expect("a good placeholder");
    let header = json!({
        "method": "POST",
        "path": "/probe/stream",
        "credential": "none",
        "body": {"open": true},
        "capture_header": {"Probe-Session": placeholder}
    });
    let across = parse_case(&seeded(json!([{"http": header}, edge_step(&file["good"])])));
    assert!(
        across
            .as_ref()
            .is_err_and(|error| error.to_string().contains("capture_edge")),
        "the loader admitted a capture_edge into a placeholder an earlier step bound: {across:?}"
    );
    let mut both = header.clone();
    both["capture_edge"] = file["good"].clone();
    let within = parse_case(&seeded(json!([{"http": both}])));
    assert!(
        within
            .as_ref()
            .is_err_and(|error| error.to_string().contains("capture_edge")),
        "the loader admitted one step capturing a header and an edge value into one placeholder: \
         {within:?}"
    );
}
