use std::sync::Arc;

use axum::body::to_bytes;
use axum::http::StatusCode;
use axum::http::header::CONTENT_TYPE;
use gobby_daemon::admin_lifecycle::ports::ManagedVerdict;
use gobby_daemon::front_door::proxy::client_for;
use gobby_daemon::front_door::registry::FAMILIES;
use gobby_daemon::lifecycle::stop::control::StopControl;
use gobby_daemon::lifecycle::worker_handshake::RunnerMode;
use gobby_daemon::startup::StartForm;
use gobby_test_support::corpus_v2::apply_masks;
use serde_json::{Value, json};

use super::{Replay, corpus, no_worker_class_b, read_value, replay_request, v3_manifest};
use crate::admin_lifecycle::support::{
    Script, context, native_door, peer, ports, state, write_w1_marker,
};

const ADMITTED: [&str; 3] = [
    "admin_admission_api_key_restart",
    "admin_admission_break_glass_restart",
    "admin_admission_cookie_live_restart",
];

fn restart_script(case: &corpus::Case) -> Script {
    let body = &case.response.as_ref().unwrap()["body"];
    let mut script = Script::default();
    match case.name.as_str() {
        "admin_restart_signed_bad_mac" | "admin_restart_signed_replayed_nonce" => {
            script.managed = Ok(ManagedVerdict::Refused {
                status: StatusCode::UNAUTHORIZED,
                body: body.clone(),
            });
        }
        "admin_restart_start_refused" | "admin_restart_start_refused_forced" => {
            script.proof = Ok(Some(body["message"].as_str().unwrap().to_owned()));
        }
        "admin_restart_protected" => {
            script.protected = Ok(body["protected_runs"].as_array().unwrap().clone());
        }
        "admin_restart_protected_forced" => {
            script.protected = Ok(vec![json!({"job_name": "corpus-protected"})]);
        }
        "admin_restart_handoff_pending" => {
            script.blocked_handoff = Some(body["message"].as_str().unwrap().to_owned());
        }
        "admin_restart_handoff_pending_forced" => {
            script.blocked_handoff = Some("fixture handoff pending".to_owned());
        }
        _ => {}
    }
    script
}

/// The case's observed answer, or `None` when its recipe cannot be sent here.
pub(super) fn observe_lifecycle_case(
    replay: &mut Replay,
    case: &corpus::Case,
    raw: &Value,
    script: Script,
    hold_ticket: bool,
) -> Option<Value> {
    if !replay.prepare(raw["credential"].as_str().unwrap()) {
        return None;
    }
    let observed = send_lifecycle_case(replay, case, raw, script, hold_ticket);
    Some(replay.runtime.block_on(observed))
}

async fn send_lifecycle_case(
    replay: &Replay,
    case: &corpus::Case,
    raw: &Value,
    script: Script,
    hold_ticket: bool,
) -> Value {
    let recipe = raw["credential"].as_str().unwrap();
    let home = tempfile::tempdir().unwrap();
    let class_b = no_worker_class_b();
    let request = replay_request(case, recipe, home.path(), &class_b);
    let (stop, mut requests) = StopControl::new();
    let bindings = ports(Arc::new(script), stop.clone());
    let _held_ticket = hold_ticket.then(|| bindings.restart_gate.try_take().unwrap());
    let mut state = state(
        peer(),
        context(home.path(), RunnerMode::Rust, Some(bindings)),
    );
    state.client = client_for(StartForm::NoWorker);
    state.browser_testing = class_b;
    let state = replay.credentials(state, home.path());
    let response = native_door(state, FAMILIES)
        .handle(request, peer(), false)
        .await;
    let status = response.status().as_u16();
    let content_type = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|header| header.to_str().ok())
        .map(str::to_owned);
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|err| panic!("{} returned invalid JSON: {err}", case.name))
    };
    let marker_path = home.path().join("shutdown_source.json");
    for path in [
        &marker_path,
        &home.path().join("shutdown_intent_active.json"),
    ] {
        assert!(
            !path.exists(),
            "{} wrote {} before W1",
            case.name,
            path.display()
        );
    }
    let recorded = if let Some(committed) = requests.try_recv() {
        write_w1_marker(home.path(), &stop, committed).await;
        vec![read_value(&marker_path)]
    } else {
        assert!(!stop.in_progress(), "{}", case.name);
        Vec::new()
    };
    let mut observed = json!({
        "response": {"status": status, "headers": {"content-type": content_type}, "body": body},
        "side_effects": [{
            "channel": "shutdown_marker",
            "match": {"file": "shutdown_source.json"},
            "recorded": recorded
        }]
    });
    apply_masks(&mut observed, &case.mask);
    observed
}

#[test]
fn native_restart_recordings_match_python_response_and_w1() {
    let manifest = v3_manifest();
    let dir = manifest.parent().unwrap();
    let mut replay = Replay::new();
    let mut restart_cases = 0;
    let mut admitted_cases = Vec::new();
    let mut mismatches = Vec::new();
    for case in corpus::load_manifest(&manifest).unwrap() {
        if case.name.starts_with("admin_restart_") {
            restart_cases += 1;
        } else if ADMITTED.contains(&case.name.as_str()) {
            admitted_cases.push(case.name.clone());
        } else {
            continue;
        }
        let raw = read_value(&dir.join(format!("{}.json", case.name)));
        let Some(observed) = observe_lifecycle_case(
            &mut replay,
            &case,
            &raw,
            restart_script(&case),
            case.name == "admin_restart_already_restarting",
        ) else {
            continue;
        };
        let expected = json!({
            "response": raw["response"],
            "side_effects": raw["side_effects"]
        });
        if observed != expected {
            mismatches.push((case.name, expected, observed));
        }
    }
    assert_eq!(restart_cases, 13);
    admitted_cases.sort_unstable();
    let mut expected_admitted = ADMITTED;
    expected_admitted.sort_unstable();
    assert_eq!(admitted_cases, expected_admitted);
    assert_eq!(mismatches, Vec::<(String, Value, Value)>::new());
}
