//! The native-answer rule of the Rust loader, pinned against the Python loader
//! (`tests/contracts/test_corpus_cli.py`).
//!
//! A case that cites a waiver carries a `native_response` with its kind's response shape, and a
//! case that cites none carries no `native_response`. A native-extension citation omits the
//! Python response but still carries its native answer.

use super::corpus::parse_case;
use serde_json::{Value, json};

const BEHAVIOUR_WAIVER: &str = "probe.surface.waived";
const NATIVE_EXTENSION_WAIVER: &str = "probe.surface.native-extension";

/// A valid uncited schema 3 cli case.
fn cli_case() -> Value {
    json!({
        "schema_version": 3,
        "name": "native_answer_probe",
        "kind": "cli",
        "family": "health",
        "backend": "up",
        "credential": "none",
        "ledger_key": "CLI gobby tasks list",
        "invocation": {"argv": ["tasks", "list"], "stdin": null},
        "response": {"exit": 0, "stdout": "", "stderr": ""},
        "mask": []
    })
}

/// A valid uncited schema 3 http case.
fn http_case() -> Value {
    json!({
        "schema_version": 3,
        "name": "native_answer_probe",
        "kind": "http",
        "family": "health",
        "backend": "up",
        "credential": "none",
        "ledger_key": "HTTP GET /api/probe",
        "request": {"method": "GET", "path": "/api/probe"},
        "response": {"status": 200},
        "mask": []
    })
}

/// `case` citing `waiver`, with `native` as its `native_response` when given. A native-extension
/// citation drops the Python response. `waiver` and `native_response` are the last keys, in the
/// loader's key order.
fn cited(mut case: Value, waiver: &str, native: Option<Value>) -> Value {
    let object = case.as_object_mut().expect("case object");
    if waiver.ends_with(".native-extension") {
        object.shift_remove("response");
    }
    object.insert("waiver".to_owned(), json!(waiver));
    if let Some(native) = native {
        object.insert("native_response".to_owned(), native);
    }
    case
}

/// The loader's refusal of `value`, or `None` when it loads.
fn refusal(value: &Value) -> Option<String> {
    parse_case(value).err().map(|error| error.to_string())
}

fn refused_for_native(refused: Option<&String>) -> bool {
    refused.is_some_and(|message| message.contains("native_response"))
}

/// One kind's probe: its label, a builder of its uncited case and a well-formed native answer.
type KindProbe = (&'static str, fn() -> Value, Value);

#[test]
fn a_cited_case_loads_only_with_its_native_response() {
    let kinds: [KindProbe; 2] = [
        (
            "cli",
            cli_case,
            json!({"exit": 0, "stdout": "native answer\n", "stderr": ""}),
        ),
        ("http", http_case, json!({"status": 200})),
    ];
    for (kind, build, native) in kinds {
        for waiver in [BEHAVIOUR_WAIVER, NATIVE_EXTENSION_WAIVER] {
            let answered = cited(build(), waiver, Some(native.clone()));
            assert_eq!(
                refusal(&answered),
                None,
                "a {kind} case citing {waiver:?} with a well-formed native_response does not load"
            );
            let unanswered = refusal(&cited(build(), waiver, None));
            assert!(
                refused_for_native(unanswered.as_ref()),
                "a {kind} case citing {waiver:?} without a native_response is not refused for it: \
                 {unanswered:?}"
            );
        }
    }
}

#[test]
fn an_uncited_case_cannot_carry_a_native_response() {
    let kinds: [(&str, Value, Value); 2] = [
        (
            "cli",
            cli_case(),
            json!({"exit": 0, "stdout": "", "stderr": ""}),
        ),
        ("http", http_case(), json!({"status": 200})),
    ];
    for (kind, mut case, native) in kinds {
        case.as_object_mut()
            .expect("case object")
            .insert("native_response".to_owned(), native);
        let refused = refusal(&case);
        assert!(
            refused_for_native(refused.as_ref()),
            "a {kind} case that cites no waiver loads with a native_response: {refused:?}"
        );
    }
}

#[test]
fn a_cited_cli_native_response_must_have_the_cli_response_shape() {
    let malformed = [
        (
            "text-exit",
            json!({"exit": "0", "stdout": "", "stderr": ""}),
        ),
        ("no-stderr", json!({"exit": 0, "stdout": ""})),
        (
            "null-stderr",
            json!({"exit": 0, "stdout": "", "stderr": null}),
        ),
        ("http-shape", json!({"status": 200})),
        ("a-list", json!(["exit", 0])),
        ("null", Value::Null),
    ];
    for (label, native) in malformed {
        for waiver in [BEHAVIOUR_WAIVER, NATIVE_EXTENSION_WAIVER] {
            let refused = refusal(&cited(cli_case(), waiver, Some(native.clone())));
            assert!(
                refused_for_native(refused.as_ref()),
                "a cli case citing {waiver:?} loads with the {label} native_response {native}"
            );
        }
    }
}
