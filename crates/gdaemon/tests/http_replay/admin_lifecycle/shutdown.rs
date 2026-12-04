use gobby_daemon::admin_lifecycle::ports::Blockers;
use serde_json::{Value, json};

use super::restart::observe_lifecycle_case;
use super::{Replay, corpus, read_value, v3_manifest};
use crate::admin_lifecycle::support::Script;

const ADMITTED: [&str; 6] = [
    "admin_admission_api_key_lease",
    "admin_admission_api_key_shutdown",
    "admin_admission_break_glass_lease",
    "admin_admission_break_glass_shutdown",
    "admin_admission_cookie_live_lease",
    "admin_admission_cookie_live_shutdown",
];

fn shutdown_script(case: &corpus::Case) -> Script {
    let body = &case.response.as_ref().unwrap()["body"];
    let mut script = Script::default();
    match case.name.as_str() {
        "admin_shutdown_protected" => {
            script.protected = Ok(body["protected_runs"].as_array().unwrap().clone());
        }
        "admin_shutdown_protected_forced" => {
            script.protected = Ok(vec![json!({"job_name": "corpus-protected"})]);
        }
        "admin_shutdown_handoff_pending" => {
            script.blocked_handoff = Some(body["message"].as_str().unwrap().to_owned());
        }
        "admin_shutdown_handoff_pending_forced" => {
            script.blocked_handoff = Some("fixture handoff pending".to_owned());
        }
        "admin_lease_handoff_agent_blocker"
        | "admin_lease_handoff_both_blockers"
        | "admin_lease_handoff_cron_blocker" => {
            let blockers = &body["detail"]["blockers"];
            script.blockers = Ok(Blockers {
                agent_runs: blockers["active_agent_runs"].as_i64().unwrap_or(0),
                cron_runs: blockers["active_cron_runs"].as_i64().unwrap_or(0),
            });
        }
        _ => {}
    }
    script
}

#[test]
fn native_shutdown_and_lease_recordings_match_python_response_and_w1() {
    let manifest = v3_manifest();
    let dir = manifest.parent().unwrap();
    let mut replay = Replay::new();
    let mut shutdown_cases = 0;
    let mut lease_cases = 0;
    let mut admitted_cases = Vec::new();
    let mut mismatches = Vec::new();
    for case in corpus::load_manifest(&manifest).unwrap() {
        if case.name.starts_with("admin_shutdown_") {
            shutdown_cases += 1;
        } else if case.name.starts_with("admin_lease_handoff_") {
            lease_cases += 1;
        } else if ADMITTED.contains(&case.name.as_str()) {
            admitted_cases.push(case.name.clone());
        } else {
            continue;
        }
        let raw = read_value(&dir.join(format!("{}.json", case.name)));
        let Some(observed) =
            observe_lifecycle_case(&mut replay, &case, &raw, shutdown_script(&case), false)
        else {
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
    assert_eq!(shutdown_cases, 10);
    assert_eq!(lease_cases, 4);
    admitted_cases.sort_unstable();
    assert_eq!(admitted_cases, ADMITTED);
    assert_eq!(mismatches, Vec::<(String, Value, Value)>::new());
}
