#[path = "support/pipeline.rs"]
mod pipeline;

use std::collections::{HashMap, HashSet};
use std::path::Path;

use gobby_ingress::seams::{Collaborator, Operation, SessionsOperation, WebhooksOperation};
use serde_json::{Value, json};

use pipeline::scripted::{Call, Script, ScriptError};
use pipeline::{Delivery, TraceOutcome, project_case, recorded_step, rust_known_bad_expectation};

const MANIFEST: &str = include_str!("../../../tests/contracts/pipeline/manifest.json");
const KNOWN_BAD: &str = include_str!("../../../tests/contracts/rules_known_bad.json");

fn records() -> Vec<Value> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/contracts/pipeline/cases");
    let mut paths = std::fs::read_dir(root)
        .expect("pipeline case directory")
        .map(|entry| entry.expect("pipeline case file").path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "json")
        })
        .collect::<Vec<_>>();
    paths.sort();
    paths
        .into_iter()
        .flat_map(|path| {
            let text = std::fs::read_to_string(&path).expect("read pipeline case file");
            let mut file: Value = serde_json::from_str(&text)
                .unwrap_or_else(|error| panic!("parse {}: {error}", path.display()));
            serde_json::from_value::<Vec<Value>>(file["cases"].take()).expect("case array")
        })
        .collect()
}

#[test]
fn every_recorded_collaborator_maps_to_a_seam() {
    let manifest: Value = serde_json::from_str(MANIFEST).expect("pipeline manifest");
    let mut kinds = HashSet::new();
    for name in manifest["collaborators"]
        .as_array()
        .expect("collaborator list")
    {
        let name = name.as_str().expect("collaborator name");
        let kind = Collaborator::from_recorded_name(name);
        assert!(kind.is_some(), "missing collaborator seam for {name}");
        assert!(kinds.insert(kind), "duplicate collaborator seam for {name}");
    }
    assert_eq!(
        Collaborator::from_recorded_name("memory_manager"),
        Some(Collaborator::MemoryManager)
    );
    assert_eq!(
        Collaborator::from_recorded_name("webhook_dispatcher"),
        Some(Collaborator::WebhookDispatcher)
    );
    assert_eq!(
        Collaborator::from_recorded_name("call_tool"),
        Some(Collaborator::CallTool)
    );
    assert_eq!(Collaborator::from_recorded_name("unknown"), None);
    assert_eq!(
        Operation::from_recorded_call(Collaborator::CallTool, "__call__"),
        None
    );
    let unread = manifest["unread_collaborators"]
        .as_object()
        .expect("unread collaborators");
    assert!(unread.contains_key("call_tool"));

    let mut mapped_calls = HashMap::new();
    let cases = records();
    for case in &cases {
        for call in case["expect"]["collaborator_calls"]
            .as_array()
            .expect("call trace")
        {
            let name = call["collaborator"].as_str().expect("trace collaborator");
            let method = call["method"].as_str().expect("trace method");
            let (step, _) = recorded_step(call)
                .unwrap_or_else(|| panic!("invalid recorded call {name}.{method}: {call}"));
            let operation = step.operation;
            if let Some(prior) = mapped_calls.insert(operation, (name, method)) {
                assert_eq!(
                    prior,
                    (name, method),
                    "distinct recorded calls share {operation:?}"
                );
            }
        }
    }
    assert!(!mapped_calls.is_empty());
}

#[test]
fn recorded_script_distinguishes_omitted_arguments_from_null() {
    let rows = [
        json!({"collaborator": "session_manager", "method": "get", "outcome": "ok"}),
        json!({"collaborator": "webhook_dispatcher", "method": "config", "args": null, "outcome": "failed"}),
    ];
    let mut script = Script::new(
        rows.iter()
            .map(|row| recorded_step(row).expect("script row")),
    );
    let lookup = Call {
        operation: Operation::Sessions(SessionsOperation::Get),
        args: Some(json!({"session_id": "synthetic"})),
    };
    let config = Call {
        operation: Operation::Webhooks(WebhooksOperation::ReadConfig),
        args: None,
    };
    assert_eq!(script.call(&lookup), Ok(TraceOutcome::Ok));
    assert_eq!(script.call(&config), Err(ScriptError::MismatchedCall));
    assert_eq!(
        script.call(&Call {
            args: Some(Value::Null),
            ..config
        }),
        Ok(TraceOutcome::Failed)
    );
    assert_eq!(script.finish(), Ok(()));
}

fn assert_delivery(delivery: &Delivery<'_>, row: &Value) {
    match delivery {
        Delivery::Native {
            source,
            hook_type,
            payload,
        } => {
            assert_eq!(*source, &row["source"]);
            assert_eq!(*hook_type, &row["hook_type"]);
            assert_eq!(Some(*payload), row.get("payload"));
            assert!(row.get("event").is_none());
        }
        Delivery::Direct { event, reason } => {
            assert_eq!(Some(*event), row.get("event"));
            assert_eq!(Some(*reason), row.get("reason"));
            assert!(row.get("payload").is_none());
        }
    }
}

#[test]
fn every_recorded_delivery_loads_and_preserves_expectations() {
    let cases = records();
    assert!(!cases.is_empty());
    let mut native = 0;
    let mut direct = 0;
    let mut setup_deliveries = 0;
    let mut failures = 0;
    let mut raised = 0;
    let mut unread_control = false;
    for row in &cases {
        let id = &row["id"];
        let projected = project_case(row).unwrap_or_else(|| panic!("missing pipeline case {id}"));
        let setup = row["setup"].as_array().expect("recorded setup array");
        assert_eq!(
            projected.setup.len(),
            setup.len(),
            "setup delivery count for {id}"
        );
        for (delivery, original) in projected.setup.iter().zip(setup) {
            assert_delivery(delivery, original);
            setup_deliveries += 1;
        }
        assert_delivery(&projected.delivery, row);
        match projected.delivery {
            Delivery::Native { .. } => native += 1,
            Delivery::Direct { .. } => direct += 1,
        }

        let expect = &row["expect"];
        assert_eq!(projected.event_type, &expect["event_type"], "{id}");
        assert_eq!(projected.response, &expect["response"], "{id}");
        assert_eq!(
            Some(projected.native_output),
            expect.get("native_output"),
            "{id}"
        );
        assert_eq!(projected.raised, expect.get("raised"), "{id}");
        assert_eq!(projected.trace, &expect["collaborator_calls"], "{id}");
        assert_eq!(projected.script, &row["collaborator_script"], "{id}");
        let trace = projected
            .trace
            .as_array()
            .expect("recorded collaborator trace");
        failures += trace
            .iter()
            .filter(|call| call["outcome"] == "failed")
            .count();
        raised += usize::from(projected.raised.is_some());
        if id == "failing-call-tool" {
            unread_control = true;
            assert!(!trace.iter().any(|call| call["collaborator"] == "call_tool"));
            assert_ne!(projected.native_output, &Value::Null);
            assert_eq!(projected.raised, None);
        }
    }
    assert!(native > 0 && direct > 0 && setup_deliveries > 0);
    assert!(failures > 0 && raised > 0 && unread_control);

    let registry: Value = serde_json::from_str(KNOWN_BAD).expect("D18 registry");
    let rows = registry["rows"].as_array().expect("D18 rows");
    assert!(!rows.is_empty());
    for row in rows {
        let corrected = rust_known_bad_expectation(row);
        assert_eq!(
            corrected,
            row.get("correct"),
            "Rust expectation for {}",
            row["id"]
        );
        assert_ne!(
            corrected,
            row.get("python_observed"),
            "Python observation used for {}",
            row["id"]
        );
    }
}
