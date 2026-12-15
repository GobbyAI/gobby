//! Public config patches through admission, the installed rule runner, and the run database.

use std::fs;

use serde_json::{Value, json};

use crate::common::gw2_harness::{
    AgentSession, GatewayHarness, HarnessOptions, POLICY_PROBE_BOOTSTRAP, SEED_PROJECT_ID,
};

const PATH: &str = "/api/config/values";
const AUTH_EVENT: &str = "config_patch_authorization";
const PUBLIC_KEY: &str = "workflow.ownership_release_lock_timeout_ms";
const SECRET_KEY: &str = "ai.embeddings.api_key";
const BLOCK_REASON: &str = "Fixture policy blocks this configuration change";
const VARIABLE: &str = "fixture_config_authorization_effect";

#[test]
fn public_config_patch_uses_only_its_installed_authorization_policy() {
    let daemon = GatewayHarness::start(HarnessOptions {
        configure: Some(Box::new(|context| {
            let path = context.home.join("bootstrap.yaml");
            let text = fs::read_to_string(&path)
                .map_err(|error| format!("read fixture bootstrap: {error}"))?;
            let yaml = gobby_runtime::yaml::load(&text)
                .map_err(|_| "parse the seeded fixture bootstrap as YAML".to_string())?;
            let mut bootstrap: Value = serde_json::from_str(&gobby_runtime::json::dumps(&yaml))
                .map_err(|_| "convert the seeded fixture bootstrap to JSON".to_string())?;
            bootstrap["front_door"]["routes"]["runtime"] = json!("native");
            fs::write(path, bootstrap.to_string())
                .map_err(|error| format!("write fixture runtime route override: {error}"))
        })),
        backend_script: Some(POLICY_PROBE_BOOTSTRAP),
        ..HarnessOptions::default()
    });
    let permitted = daemon.agent_session(SEED_PROJECT_ID);
    let blocked = daemon.agent_session(SEED_PROJECT_ID);
    let unmatched = daemon.agent_session(SEED_PROJECT_ID);
    let invalid_policy = daemon.agent_session(SEED_PROJECT_ID);
    let allow = json!({"type": "set_permission_response", "permission_decision": "allow"});
    install_rule(
        &daemon,
        "fixture-generic-permit",
        "before_tool",
        &unmatched,
        json!([allow]),
    );
    install_rule(
        &daemon,
        "fixture-patch-permit",
        AUTH_EVENT,
        &permitted,
        json!([allow]),
    );
    install_rule(
        &daemon,
        "fixture-patch-block",
        AUTH_EVENT,
        &blocked,
        json!([{"type": "block", "reason": BLOCK_REASON}]),
    );
    install_rule(
        &daemon,
        "fixture-patch-effect",
        AUTH_EVENT,
        &invalid_policy,
        json!([allow, {"type": "set_variable", "variable": VARIABLE, "value": true}]),
    );

    let initial = stored_config(&daemon);
    let (status, body) = patch(
        &daemon,
        agent_headers(&blocked),
        initial.0,
        PUBLIC_KEY,
        json!(2345),
    );
    assert_eq!(status, 403, "config block must refuse the patch: {body}");
    assert_eq!(body["error"]["message"], BLOCK_REASON);
    assert_eq!(stored_config(&daemon), initial);

    let (status, body) = patch(
        &daemon,
        agent_headers(&permitted),
        initial.0,
        PUBLIC_KEY,
        json!(1234),
    );
    assert_eq!(
        status, 200,
        "explicit config permit must reach the guarded write: {body}"
    );
    let allowed = stored_config(&daemon);
    assert_eq!(allowed.0, initial.0 + 1);
    assert_eq!(allowed.1[PUBLIC_KEY]["value"], 1234);

    let (status, body) = patch(
        &daemon,
        agent_headers(&unmatched),
        allowed.0,
        PUBLIC_KEY,
        json!(2345),
    );
    assert_eq!(
        status, 403,
        "generic BeforeTool permission must not grant config authority: {body}"
    );
    assert_eq!(stored_config(&daemon), allowed);

    let (status, body) = patch(
        &daemon,
        agent_headers(&invalid_policy),
        allowed.0,
        PUBLIC_KEY,
        json!(2345),
    );
    assert_eq!(status, 503, "policy evaluation must fail closed: {body}");
    assert_eq!(
        daemon.stored_variable(&invalid_policy.session_id, VARIABLE),
        None
    );
    assert_eq!(stored_config(&daemon), allowed);

    let (status, body) = patch(
        &daemon,
        agent_headers(&permitted),
        allowed.0,
        SECRET_KEY,
        json!("fixture-secret-value"),
    );
    assert_eq!(
        status, 403,
        "public patch must refuse a secret-classified key after a permit: {body}"
    );
    assert!(!body.to_string().contains("fixture-secret-value"));
    assert_eq!(stored_config(&daemon), allowed);

    let (status, body) = patch(
        &daemon,
        agent_headers(&permitted),
        initial.0,
        PUBLIC_KEY,
        json!(2345),
    );
    assert_eq!(
        status, 409,
        "a permit must preserve the revision guard: {body}"
    );
    assert_eq!(stored_config(&daemon), allowed);

    let operator = json!({"authorization": format!("Bearer {}", daemon.operator_key())});
    let (status, body) = patch(&daemon, operator, allowed.0, PUBLIC_KEY, json!(2345));
    assert_eq!(
        status, 200,
        "operator patch must reach the guarded write: {body}"
    );
    let after_operator = stored_config(&daemon);
    assert_eq!(after_operator.0, allowed.0 + 1);
    assert_eq!(after_operator.1[PUBLIC_KEY]["value"], 2345);
    daemon.teardown();
}

fn install_rule(
    daemon: &GatewayHarness,
    name: &str,
    event: &str,
    agent: &AgentSession,
    effects: Value,
) {
    let condition = format!(
        "event.metadata.get('_platform_session_id') == '{}'",
        agent.session_id
    );
    let definition = json!({"event": event, "when": condition, "effects": effects});
    assert_eq!(daemon.execute(
        "INSERT INTO rule_definitions (id, name, priority, definition_json, enabled, tags, project_id)
         VALUES (gen_random_uuid(), $1, 10, $2::text::jsonb, true, '[\"default\"]'::jsonb, $3::text::uuid)",
        &[&name, &definition.to_string(), &SEED_PROJECT_ID],
    ), 1);
}

fn agent_headers(agent: &AgentSession) -> Value {
    Value::Object(
        agent
            .headers()
            .into_iter()
            .map(|(key, value)| (key.into(), value.into()))
            .collect(),
    )
}

fn patch(
    daemon: &GatewayHarness,
    headers: Value,
    revision: i64,
    key: &str,
    value: Value,
) -> (u16, Value) {
    daemon.request(
        "PATCH",
        PATH,
        headers,
        json!({"expected_revision": revision, "values": {key: value}}),
    )
}

fn stored_config(daemon: &GatewayHarness) -> (i64, Value) {
    let rows = daemon.query(
        "SELECT revision, (SELECT COALESCE(jsonb_object_agg(key, to_jsonb(config_store)), '{}'::jsonb)
                          FROM config_store) FROM config_state WHERE id",
        &[],
    );
    assert_eq!(rows.len(), 1);
    (rows[0].get(0), rows[0].get(1))
}
