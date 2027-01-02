//! Public config patches through admission, the installed rule runner, and the run database.

use std::fs;

use axum::http::Method;
use gobby_core::grant::GRANT_HEADER;
use gobby_core::project::GLOBAL_PROJECT_ID;
use gobby_daemon::front_door::admission::matrix::capability_allows;
use gobby_test_support::http_sender::agent;
use serde_json::{Value, json};

use crate::common::gw2_harness::{
    AgentSession, GatewayHarness, HarnessOptions, POLICY_PROBE_BOOTSTRAP, SEED_MACHINE_ID,
    SEED_PROJECT_ID, seed_project,
};

#[path = "config_hub_read_tools.rs"]
mod config_hub_read_tools;

const PATH: &str = "/api/config/values";
const AUTH_EVENT: &str = "config_patch_authorization";
const PUBLIC_KEY: &str = "workflow.ownership_release_lock_timeout_ms";
const SECRET_KEY: &str = "ai.embeddings.api_key";
const BLOCK_REASON: &str = "Fixture policy blocks this configuration change";
const VARIABLE: &str = "fixture_config_authorization_effect";
const INVALID_POLICY_PROJECT: &str = "4c000000-0000-4000-8000-000000002636";
const MCP_TOOL: &str = "gobby-config:patch_config_values";
const MCP_PATH: &str = "/api/mcp/gobby-config/tools/patch_config_values";
const ENDPOINT_ADDRESS: &str = "ai.generation.endpoints.fixture-address.api_base";
const ENDPOINT_MODEL: &str = "ai.generation.endpoints.fixture-address.model";
const FIXTURE_ADDRESS: &str = "http://127.0.0.1:34/v1";
const REPLACEMENT_ADDRESS: &str = "http://127.0.0.1:35/v1";

fn config_harness(backend: &'static str) -> GatewayHarness {
    GatewayHarness::start(config_options(backend))
}

#[test]
fn operator_can_write_preserve_and_unset_a_config_secret() {
    const PLAINTEXT: &str = "fixture-operator-config-secret";
    let daemon = config_harness("native");
    let operator = json!({"authorization": format!("Bearer {}", daemon.operator_key())});
    let initial = stored_config(&daemon);
    let (status, body) = daemon.request(
        "PATCH",
        PATH,
        operator.clone(),
        json!({"expected_revision": initial.0, "values": {SECRET_KEY: PLAINTEXT, PUBLIC_KEY: 2345}}),
    );
    assert_eq!(status, 200, "{body}");
    assert!(!body.to_string().contains(PLAINTEXT));
    let written = stored_config(&daemon);
    assert_eq!(written.0, initial.0 + 1);
    assert_eq!(written.1[PUBLIC_KEY]["revision"], written.0);
    assert_eq!(written.1[SECRET_KEY]["revision"], written.0);
    assert_eq!(
        written.1[SECRET_KEY]["value"],
        r#""$secret:embeddings_api_key""#
    );
    assert_eq!(written.1[SECRET_KEY]["is_secret"], true);
    let ciphertext = || {
        let rows = daemon.query(
            "SELECT encrypted_value FROM secrets WHERE name = 'embeddings_api_key' AND project_id = $1::text::uuid",
            &[&GLOBAL_PROJECT_ID],
        );
        assert_eq!(rows.len(), 1);
        rows[0].get::<_, String>(0)
    };
    let encrypted = ciphertext();
    assert!(!encrypted.is_empty());
    assert!(!encrypted.contains(PLAINTEXT));

    let (status, body) = patch(
        &daemon,
        operator.clone(),
        written.0,
        SECRET_KEY,
        json!("********"),
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["revision"], written.0);
    assert_eq!(body["changed_keys"], json!([]));
    assert_eq!(stored_config(&daemon), written);
    assert!(
        ciphertext() == encrypted,
        "the mask replaced the encrypted value"
    );

    let (status, body) = daemon.request(
        "PATCH",
        PATH,
        operator.clone(),
        json!({"expected_revision": initial.0, "values": {SECRET_KEY: "fixture-stale-secret", PUBLIC_KEY: 3456}}),
    );
    assert_eq!(status, 409, "{body}");
    assert!(!body.to_string().contains("fixture-stale-secret"));
    assert_eq!(stored_config(&daemon), written);
    assert!(
        ciphertext() == encrypted,
        "the stale patch changed the encrypted value"
    );

    let (status, body) = daemon.request(
        "PATCH",
        PATH,
        operator,
        json!({"expected_revision": written.0, "unset": [SECRET_KEY]}),
    );
    assert_eq!(status, 200, "{body}");
    let unset = stored_config(&daemon);
    assert_eq!(unset.0, written.0 + 1);
    assert!(unset.1.get(SECRET_KEY).is_none());
    assert_eq!(unset.1[PUBLIC_KEY], written.1[PUBLIC_KEY]);
    let rows = daemon.query(
        "SELECT count(*) FROM secrets WHERE name = 'embeddings_api_key' AND project_id = $1::text::uuid",
        &[&GLOBAL_PROJECT_ID],
    );
    assert_eq!(rows[0].get::<_, i64>(0), 0);
    daemon.teardown();
}

#[test]
fn operator_config_patch_rejects_a_secret_reference_without_writing() {
    const REFERENCE: &str = "$secret:fixture-absent-config-secret";
    let daemon = config_harness("native");
    let operator = json!({"authorization": format!("Bearer {}", daemon.operator_key())});
    let initial = stored_config(&daemon);
    let (status, body) = patch(&daemon, operator, initial.0, SECRET_KEY, json!(REFERENCE));
    assert_eq!(status, 422, "{body}");
    assert_eq!(
        body,
        json!({"error": {
            "code": "validation_error",
            "message": "Secret references are not accepted as plaintext values",
            "path": ["values", SECRET_KEY],
            "retryable": false,
        }})
    );
    assert!(!body.to_string().contains(REFERENCE));
    assert_eq!(stored_config(&daemon), initial);
    daemon.teardown();
}

#[test]
fn operator_config_patch_preserves_structured_secret_references() {
    const KEY: &str = "voice.openai_compatible_audio";
    const PLAINTEXT: &str = "fixture-structured-secret";
    const SECRET: &str = "fixture_audio_key";
    const REFERENCE: &str = "$secret:fixture_audio_key";
    let daemon = config_harness("native");
    let operator = json!({"authorization": format!("Bearer {}", daemon.operator_key())});
    let (status, body) = daemon.request(
        "POST",
        "/api/config/secrets",
        operator.clone(),
        json!({"name": SECRET, "value": PLAINTEXT}),
    );
    assert_eq!(status, 200, "{body}");
    let allowed_agent = daemon.agent_session(SEED_PROJECT_ID);
    install_rule(
        &daemon,
        "fixture-structured-patch-permit",
        AUTH_EVENT,
        &allowed_agent,
        json!([{"type": "set_permission_response", "permission_decision": "allow"}]),
    );
    let initial = stored_config(&daemon);
    let mut items = json!([{
        "provider": "fixture",
        "model": "fixture",
        "url": "https://example.invalid",
        "api_key": REFERENCE,
    }]);
    let (status, body) = patch(
        &daemon,
        agent_headers(&allowed_agent),
        initial.0,
        KEY,
        items.clone(),
    );
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["error"]["code"], "secret_key_requires_secrets_route");
    assert_eq!(stored_config(&daemon), initial);

    let (status, body) = patch(&daemon, operator.clone(), initial.0, KEY, items.clone());
    assert_eq!(status, 200, "{body}");
    assert!(!body.to_string().contains(PLAINTEXT));
    let written = stored_config(&daemon);
    assert_eq!(written.0, initial.0 + 1);
    let raw = written.1[KEY]["value"]
        .as_str()
        .expect("serialized config value");
    let stored: Value = serde_json::from_str(raw).expect("structured config JSON");
    assert_eq!(stored[0]["api_key"], REFERENCE);
    items[0]["api_key"] = json!("********");
    let (status, body) = patch(&daemon, operator.clone(), written.0, KEY, items.clone());
    assert_eq!(status, 200, "{body}");
    assert_eq!(stored_config(&daemon), written);

    items[0]["api_key"] = json!(PLAINTEXT);
    let (status, body) = patch(&daemon, operator, written.0, KEY, items);
    assert_eq!(status, 422, "{body}");
    assert_eq!(body["error"]["code"], "validation_error");
    assert_eq!(body["error"]["path"], json!(["values", KEY]));
    assert!(!body.to_string().contains(PLAINTEXT));
    assert_eq!(stored_config(&daemon), written);
    daemon.teardown();
}

#[test]
fn operator_can_set_the_serve_pool_acquisition_timeout_through_gobby_config() {
    const KEY: &str = "database_concurrency.serve_pool_acquire_timeout_ms";
    let daemon = GatewayHarness::start_with_native_tools(
        HarnessOptions {
            native_mount: true,
            ..config_options("native")
        },
        &[MCP_TOOL],
    );
    let operator = json!({"authorization": format!("Bearer {}", daemon.operator_key())});
    let (revision, _) = stored_config(&daemon);
    let (status, body) = daemon.request(
        "POST",
        MCP_PATH,
        operator,
        json!({"expected_revision": revision, "values": {KEY: 250}}),
    );
    assert_eq!(status, 200);
    assert!(body.get("error").is_none(), "configuration patch: {body}");
    assert_eq!(stored_config(&daemon).1[KEY]["value"], "250");
}

fn config_options(backend: &'static str) -> HarnessOptions {
    HarnessOptions {
        configure: Some(Box::new(move |context| {
            seed_project(
                context,
                INVALID_POLICY_PROJECT,
                "fixture-invalid-config-policy",
            )?;
            let path = context.home.join("bootstrap.yaml");
            let text = fs::read_to_string(&path)
                .map_err(|error| format!("read fixture bootstrap: {error}"))?;
            let yaml = gobby_runtime::yaml::load(&text)
                .map_err(|_| "parse the seeded fixture bootstrap as YAML".to_string())?;
            let mut bootstrap: Value = serde_json::from_str(&gobby_runtime::json::dumps(&yaml))
                .map_err(|_| "convert the seeded fixture bootstrap to JSON".to_string())?;
            bootstrap["front_door"]["routes"]["runtime"] = json!(backend);
            fs::write(path, bootstrap.to_string())
                .map_err(|error| format!("write fixture runtime route override: {error}"))
        })),
        backend_script: Some(POLICY_PROBE_BOOTSTRAP),
        ..HarnessOptions::default()
    }
}

#[test]
fn public_config_patch_uses_only_its_installed_authorization_policy() {
    let daemon = config_harness("native");
    let permitted = daemon.agent_session(SEED_PROJECT_ID);
    let blocked = daemon.agent_session(SEED_PROJECT_ID);
    let unmatched = daemon.agent_session(SEED_PROJECT_ID);
    let invalid_policy = daemon.agent_session(INVALID_POLICY_PROJECT);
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
        "fixture-patch-blocked-agent-grant",
        AUTH_EVENT,
        &blocked,
        json!([allow]),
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
    assert_eq!(allowed.1[PUBLIC_KEY]["value"], "1234");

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

    let (status, body) = daemon.request(
        "PATCH",
        PATH,
        agent_headers(&permitted),
        json!({"expected_revision": allowed.0, "unset": [SECRET_KEY]}),
    );
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["error"]["code"], "secret_key_requires_secrets_route");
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
    let (front_door, ..) = daemon.replay_target();
    let url = format!("{front_door}{PATH}");
    let client = agent();
    let valid_body =
        json!({"expected_revision": allowed.0, "values": {PUBLIC_KEY: 2345}}).to_string();
    let wrong_shape = json!({"expected_revision": allowed.0, "values": [2345]}).to_string();
    for (case, content_type, payload, expected_status) in [
        ("missing media type", None, valid_body.as_str(), 415),
        (
            "wrong media type",
            Some("text/plain"),
            valid_body.as_str(),
            415,
        ),
        ("malformed JSON", Some("application/json"), "{", 400),
        (
            "wrong shape",
            Some("application/json"),
            wrong_shape.as_str(),
            422,
        ),
    ] {
        let mut request = client.request("PATCH", &url).set("host", "localhost").set(
            "authorization",
            operator["authorization"].as_str().expect("operator bearer"),
        );
        if let Some(content_type) = content_type {
            request = request.set("content-type", content_type);
        }
        let response = request
            .send_bytes(payload.as_bytes())
            .expect_err(case)
            .into_response()
            .expect("request returned an HTTP error");
        assert_eq!(response.status(), expected_status, "{case}");
        assert_eq!(stored_config(&daemon), allowed, "{case} must not write");
    }

    let (status, body) = patch(
        &daemon,
        operator.clone(),
        allowed.0,
        "ai.generation.endpoints.fixture.probed_model",
        json!("fixture-model"),
    );
    assert_eq!(
        status, 422,
        "native probe evidence patch must be refused: {body}"
    );
    assert_eq!(body["error"]["code"], "probe_required");
    assert_eq!(stored_config(&daemon), allowed);

    let (status, body) = patch(&daemon, operator, allowed.0, PUBLIC_KEY, json!(2345));
    assert_eq!(
        status, 200,
        "operator patch must reach the guarded write: {body}"
    );
    let after_operator = stored_config(&daemon);
    assert_eq!(after_operator.0, allowed.0 + 1);
    assert_eq!(after_operator.1[PUBLIC_KEY]["value"], "2345");
    daemon.teardown();
}

#[test]
fn public_config_patch_deny_overrides_allow_in_both_rule_orders() {
    let daemon = config_harness("native");
    let deny_first = daemon.agent_session(SEED_PROJECT_ID);
    let allow_first = daemon.agent_session(SEED_PROJECT_ID);
    let allow = json!({"type": "set_permission_response", "permission_decision": "allow"});
    let deny = json!({"type": "set_permission_response", "permission_decision": "deny"});
    for (name, principal, effect) in [
        ("fixture-first-deny", &deny_first, &deny),
        ("fixture-later-allow", &deny_first, &allow),
        ("fixture-first-allow", &allow_first, &allow),
        ("fixture-later-deny", &allow_first, &deny),
    ] {
        install_rule(&daemon, name, AUTH_EVENT, principal, json!([effect]));
    }
    assert_eq!(
        daemon.execute(
            "UPDATE rule_definitions SET priority = 20 WHERE name IN ($1, $2)",
            &[&"fixture-later-allow", &"fixture-later-deny"],
        ),
        2
    );

    let initial = stored_config(&daemon);
    for principal in [&deny_first, &allow_first] {
        let (status, body) = patch(
            &daemon,
            agent_headers(principal),
            initial.0,
            PUBLIC_KEY,
            json!(2345),
        );
        assert_eq!(
            status, 403,
            "an explicit deny must dominate a grant: {body}"
        );
        assert_eq!(stored_config(&daemon), initial);
    }
    daemon.teardown();
}

#[test]
fn public_config_patch_keeps_agent_admission_on_the_exact_native_route() {
    assert!(
        capability_allows(&Method::PATCH, PATH).is_none(),
        "legacy and runtime-grant admission share this matrix"
    );
    for backend in ["proxy", "compare", "native"] {
        let daemon = config_harness(backend);
        let permitted = daemon.agent_session(SEED_PROJECT_ID);
        install_rule(
            &daemon,
            "fixture-boundary-permit",
            AUTH_EVENT,
            &permitted,
            json!([{"type": "set_permission_response", "permission_decision": "allow"}]),
        );
        let initial = stored_config(&daemon);
        let payload = json!({"expected_revision": initial.0, "values": {PUBLIC_KEY: 2345}});
        let path = if backend == "native" {
            "/api/config/%76alues"
        } else {
            PATH
        };
        let (status, body) =
            daemon.request("PATCH", path, agent_headers(&permitted), payload.clone());
        assert_eq!(
            status, 401,
            "{backend} PATCH {path} may not admit the agent: {body}"
        );
        assert_eq!(stored_config(&daemon), initial);
        if backend == "native" {
            let mut grant_headers = agent_headers(&permitted);
            grant_headers[GRANT_HEADER] = json!("fixture-presented-runtime-grant");
            let (status, body) = daemon.request("PATCH", PATH, grant_headers, payload.clone());
            assert_eq!(
                status, 401,
                "the native patch may not admit a runtime-grant request: {body}"
            );
            assert_eq!(stored_config(&daemon), initial);
        }
        for (method, route) in [
            ("PUT", "/api/config/template"),
            ("POST", "/api/config/import"),
            ("POST", "/api/embeddings/switch/start"),
            ("POST", "/api/embeddings/switch/resume"),
            (
                "PUT",
                "/api/config/generation-endpoints/fixture-address/activate",
            ),
        ] {
            let (status, body) =
                daemon.request(method, route, agent_headers(&permitted), json!({}));
            assert_eq!(
                status, 401,
                "{backend} {method} {route} admitted an agent: {body}"
            );
            assert_eq!(stored_config(&daemon), initial);
            assert!(
                daemon
                    .backend_log()
                    .iter()
                    .all(|entry| entry["path"] != route)
            );
        }
        daemon.teardown();
    }
}

#[test]
fn public_config_patch_operator_alias_stays_on_the_worker() {
    let daemon = config_harness("native");
    let initial = stored_config(&daemon);
    let operator = json!({"authorization": format!("Bearer {}", daemon.operator_key())});
    let (status, body) = daemon.request(
        "PATCH",
        "/api/config/%76alues",
        operator,
        json!({"expected_revision": initial.0, "values": {"logging": {"missing_fixture_key": 1}}}),
    );
    assert_eq!(status, 422, "the worker handles the encoded alias: {body}");
    assert_eq!(
        body["error"]["path"],
        json!(["values", "logging", "missing_fixture_key"])
    );
    assert_eq!(stored_config(&daemon), initial);
    daemon.teardown();
}

#[test]
fn mcp_config_patch_uses_only_its_installed_authorization_policy() {
    let daemon = GatewayHarness::start_with_native_tools(
        HarnessOptions {
            native_mount: true,
            ..config_options("native")
        },
        &[MCP_TOOL],
    );
    let permitted = daemon.agent_session(SEED_PROJECT_ID);
    let blocked = daemon.agent_session(SEED_PROJECT_ID);
    let unmatched = daemon.agent_session(SEED_PROJECT_ID);
    let invalid_policy = daemon.agent_session(INVALID_POLICY_PROJECT);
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
    let body = mcp_patch(
        &daemon,
        agent_headers(&blocked),
        initial.0,
        PUBLIC_KEY,
        json!(2345),
    );
    assert_eq!(body["error"]["code"], "config_patch_forbidden", "{body}");
    assert_eq!(body["error"]["message"], BLOCK_REASON);
    assert_eq!(stored_config(&daemon), initial);

    let body = mcp_patch(
        &daemon,
        agent_headers(&permitted),
        initial.0,
        PUBLIC_KEY,
        json!(1234),
    );
    assert!(
        body.get("error").is_none(),
        "an installed permit must reach the guarded write: {body}"
    );
    let allowed = stored_config(&daemon);
    assert_eq!(allowed.0, initial.0 + 1);
    assert_eq!(allowed.1[PUBLIC_KEY]["value"], "1234");
    assert_eq!(allowed.1[PUBLIC_KEY]["source"], "agent");

    let body = mcp_patch(
        &daemon,
        agent_headers(&unmatched),
        allowed.0,
        PUBLIC_KEY,
        json!(2345),
    );
    assert_eq!(
        body["error"]["code"], "config_patch_forbidden",
        "generic BeforeTool permission must not grant config authority: {body}"
    );
    assert_eq!(stored_config(&daemon), allowed);

    let body = mcp_patch(
        &daemon,
        agent_headers(&invalid_policy),
        allowed.0,
        PUBLIC_KEY,
        json!(2345),
    );
    assert_eq!(
        body["error"]["code"], "config_policy_unavailable",
        "policy evaluation must fail closed: {body}"
    );
    assert_eq!(
        daemon.stored_variable(&invalid_policy.session_id, VARIABLE),
        None
    );
    assert_eq!(stored_config(&daemon), allowed);

    let body = mcp_patch(
        &daemon,
        agent_headers(&permitted),
        allowed.0,
        SECRET_KEY,
        json!("fixture-secret-value"),
    );
    assert_eq!(
        body["error"]["code"], "secret_key_requires_secrets_route",
        "a permit must not open secret-classified keys: {body}"
    );
    assert!(!body.to_string().contains("fixture-secret-value"));
    assert_eq!(stored_config(&daemon), allowed);

    let body = mcp_patch(
        &daemon,
        agent_headers(&permitted),
        initial.0,
        PUBLIC_KEY,
        json!(2345),
    );
    assert_eq!(
        body["error"]["code"], "revision_conflict",
        "a permit must preserve the revision guard: {body}"
    );
    assert_eq!(stored_config(&daemon), allowed);

    let operator = json!({"authorization": format!("Bearer {}", daemon.operator_key())});
    let body = mcp_patch(&daemon, operator, allowed.0, PUBLIC_KEY, json!(2345));
    assert!(
        body.get("error").is_none(),
        "the operator keeps its authority: {body}"
    );
    let after_operator = stored_config(&daemon);
    assert_eq!(after_operator.0, allowed.0 + 1);
    assert_eq!(after_operator.1[PUBLIC_KEY]["value"], "2345");
    assert_eq!(after_operator.1[PUBLIC_KEY]["source"], "user");

    assert!(
        daemon.backend_log().iter().all(|event| {
            event["path"] != MCP_PATH && event["tool_name"] != "patch_config_values"
        }),
        "the native registry serves every patch"
    );
    daemon.teardown();
}

/// The token's run names the caller through its live child session. A foreign key keeps the row
/// until that link is empty, so this proves the refusal on this route, ahead of the policy.
/// The policy's own check for a missing row is not reached here.
#[test]
fn mcp_config_patch_refuses_a_live_run_without_a_child_session_before_the_policy() {
    let daemon = GatewayHarness::start_with_native_tools(
        HarnessOptions {
            native_mount: true,
            ..config_options("native")
        },
        &[MCP_TOOL],
    );
    let agent = daemon.agent_session(SEED_PROJECT_ID);
    install_rule(
        &daemon,
        "fixture-gone-session-permit",
        AUTH_EVENT,
        &agent,
        json!([{"type": "set_permission_response", "permission_decision": "allow"}]),
    );
    let other = daemon.agent_session(SEED_PROJECT_ID);

    let initial = stored_config(&daemon);
    let body = mcp_patch(
        &daemon,
        agent_headers(&agent),
        initial.0,
        PUBLIC_KEY,
        json!(1234),
    );
    assert!(
        body.get("error").is_none(),
        "the permit holds while the row exists: {body}"
    );
    let permitted = stored_config(&daemon);
    assert_eq!(permitted.0, initial.0 + 1);
    assert_eq!(permitted.1[PUBLIC_KEY]["value"], "1234");

    assert_eq!(
        daemon.execute(
            "UPDATE agent_runs SET parent_session_id = $1::text::uuid, child_session_id = NULL
             WHERE id = $2::text::uuid",
            &[&other.session_id, &agent.run_id],
        ),
        1
    );
    assert_eq!(
        daemon.execute(
            "DELETE FROM sessions WHERE id = $1::text::uuid",
            &[&agent.session_id],
        ),
        1
    );

    let refused = daemon.request(
        "POST",
        MCP_PATH,
        agent_headers(&agent),
        json!({"expected_revision": permitted.0, "values": {PUBLIC_KEY: 2345}}),
    );
    assert_eq!(
        refused,
        (403, json!({"detail": "Invalid agent run identity"}))
    );
    assert_eq!(stored_config(&daemon), permitted);
    assert!(
        daemon.backend_log().iter().all(|event| {
            event["path"] != MCP_PATH && event["tool_name"] != "patch_config_values"
        }),
        "the refused patch never reaches the worker"
    );
    daemon.teardown();
}

#[test]
fn http_endpoint_address_patch_requires_operator_even_with_grant() {
    let values = exercise_endpoint_patch_authority("PATCH", PATH);
    assert!(values.get(ENDPOINT_ADDRESS).is_none());
    assert_eq!(values[PUBLIC_KEY]["value"], "2345");
}

#[test]
fn mcp_endpoint_address_patch_requires_operator_even_with_grant() {
    let values = exercise_endpoint_patch_authority("POST", MCP_PATH);
    assert!(values.get(ENDPOINT_ADDRESS).is_none());
    assert_eq!(values[PUBLIC_KEY]["value"], "2345");
}

#[test]
fn other_ai_address_keys_require_operator_on_both_patch_surfaces() {
    let daemon = GatewayHarness::start_with_native_tools(
        HarnessOptions {
            native_mount: true,
            ..config_options("native")
        },
        &[MCP_TOOL],
    );
    let managed = daemon.agent_session(SEED_PROJECT_ID);
    install_rule(
        &daemon,
        "fixture-allow-ai-address-patch",
        AUTH_EVENT,
        &managed,
        json!([{"type": "set_permission_response", "permission_decision": "allow"}]),
    );
    let decision_address = "ai.decisions.api_base";
    let operator = json!({"authorization": format!("Bearer {}", daemon.operator_key())});
    let revision = stored_config(&daemon).0;
    let (status, body) = daemon.request(
        "PATCH",
        PATH,
        operator,
        json!({
            "expected_revision": revision,
            "values": {decision_address: FIXTURE_ADDRESS, "ai.decisions.model": "fixture-model"}
        }),
    );
    assert_eq!(status, 200, "seed decision endpoint: {body}");
    let initial = stored_config(&daemon);
    assert_eq!(initial.0, revision + 1);
    assert!(initial.1.get(decision_address).is_some());
    for (method, path, denied) in [("PATCH", PATH, 403), ("POST", MCP_PATH, 200)] {
        let mut changes = [
            "ai.embeddings.api_base",
            decision_address,
            "ai.decisions.overrides.choice.api_base",
        ]
        .map(|key| (key, json!({"values": {key: REPLACEMENT_ADDRESS}})))
        .to_vec();
        changes.push((decision_address, json!({"unset": [decision_address]})));
        for (key, mut request) in changes {
            request["expected_revision"] = json!(initial.0);
            let (status, body) = daemon.request(method, path, agent_headers(&managed), request);
            assert_eq!(status, denied, "{method} {key}: {body}");
            let error = body
                .get("error")
                .expect("address patch refused")
                .to_string();
            assert!(error.contains(key), "{method} {key}: {body}");
            assert!(!error.contains(REPLACEMENT_ADDRESS));
            assert_eq!(stored_config(&daemon), initial, "{method} {key}");
        }
    }
}

#[test]
fn address_keys_require_operator_on_both_patch_surfaces() {
    let daemon = GatewayHarness::start_with_native_tools(
        HarnessOptions {
            native_mount: true,
            ..config_options("native")
        },
        &[MCP_TOOL],
    );
    let managed = daemon.agent_session(SEED_PROJECT_ID);
    install_rule(
        &daemon,
        "fixture-allow-plain-address-patch",
        AUTH_EVENT,
        &managed,
        json!([{"type": "set_permission_response", "permission_decision": "allow"}]),
    );
    let addresses = [
        "voice.tts_crane_url",
        "skills.hubs.fixture%2Eaddress.base_url",
        "communications.webhook_base_url",
    ];
    let revision = stored_config(&daemon).0;
    let mut values = json!({
        "voice.tts_enabled": false,
        "communications.enabled": false,
        "skills.hubs.fixture%2Eaddress.type": "clawdhub"
    });
    for address in addresses {
        values[address] = json!(FIXTURE_ADDRESS);
    }
    let (status, body) = daemon.request(
        "PATCH",
        PATH,
        json!({"authorization": format!("Bearer {}", daemon.operator_key())}),
        json!({"expected_revision": revision, "values": values}),
    );
    assert_eq!(status, 200, "operator address write: {body}");
    let initial = stored_config(&daemon);
    assert_eq!(initial.0, revision + 1);
    for address in addresses {
        let stored_address = initial.1[address]["value"].as_str().unwrap();
        assert_eq!(
            serde_json::from_str::<String>(stored_address).unwrap(),
            FIXTURE_ADDRESS,
            "operator address write for {address}"
        );
    }

    let mut failures = Vec::new();
    for address in addresses {
        for (method, path, denied) in [("PATCH", PATH, 403), ("POST", MCP_PATH, 200)] {
            for (operation, mut request) in [
                ("replace", json!({"values": {address: REPLACEMENT_ADDRESS}})),
                ("unset", json!({"unset": [address]})),
            ] {
                let before = stored_config(&daemon);
                request["expected_revision"] = json!(before.0);
                let (status, body) = daemon.request(method, path, agent_headers(&managed), request);
                let after = stored_config(&daemon);
                let error = &body["error"];
                let diagnostic = error.to_string();
                if status != denied
                    || error["code"] != "config_patch_forbidden"
                    || !diagnostic.contains(address)
                    || diagnostic.contains(FIXTURE_ADDRESS)
                    || diagnostic.contains(REPLACEMENT_ADDRESS)
                    || after != before
                {
                    failures.push(format!(
                        "{method} {operation} {address}: status {status}, expected {denied}; \
                         error {diagnostic}; revision {} to {}",
                        before.0, after.0
                    ));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn break_glass_keeps_endpoint_address_write_authority() {
    let daemon = config_harness("native");
    let revision = stored_config(&daemon).0;
    let (status, body) = daemon.request(
        "PATCH",
        PATH,
        json!({"X-Gobby-Break-Glass": daemon.break_glass().trim()}),
        json!({"expected_revision": revision, "values": {ENDPOINT_ADDRESS: FIXTURE_ADDRESS, ENDPOINT_MODEL: "fixture-model"}}),
    );
    assert_eq!(status, 200, "break-glass endpoint write: {body}");
    let (after_revision, values) = stored_config(&daemon);
    assert_eq!(after_revision, revision + 1);
    let stored = values[ENDPOINT_ADDRESS]["value"].as_str().unwrap();
    assert_eq!(
        serde_json::from_str::<String>(stored).unwrap(),
        FIXTURE_ADDRESS
    );
}

fn exercise_endpoint_patch_authority(method: &str, path: &str) -> Value {
    let daemon = GatewayHarness::start_with_native_tools(
        HarnessOptions {
            native_mount: true,
            ..config_options("native")
        },
        &[MCP_TOOL],
    );
    let managed = daemon.agent_session(SEED_PROJECT_ID);
    install_rule(
        &daemon,
        "fixture-allow-endpoint-patch",
        AUTH_EVENT,
        &managed,
        json!([{"type": "set_permission_response", "permission_decision": "allow"}]),
    );
    let operator = json!({"authorization": format!("Bearer {}", daemon.operator_key())});
    let revision = stored_config(&daemon).0;
    let (_, body) = daemon.request(
        method,
        path,
        agent_headers(&managed),
        json!({"expected_revision": revision, "values": {PUBLIC_KEY: 1234}}),
    );
    assert!(
        body.get("error").is_none(),
        "the ordinary key keeps its grant: {body}"
    );
    assert_eq!(stored_config(&daemon).1[PUBLIC_KEY]["value"], "1234");

    for (label, mut request) in [
        (
            "direct set",
            json!({"values": {ENDPOINT_ADDRESS: FIXTURE_ADDRESS, ENDPOINT_MODEL: "fixture-model"}}),
        ),
        (
            "whole endpoint",
            json!({"values": {"ai.generation.endpoints.fixture-address": {"api_base": REPLACEMENT_ADDRESS, "model": "fixture-model"}}}),
        ),
        (
            "ancestor",
            json!({"values": {"ai": {"generation": {"endpoints": {"fixture-address": {"api_base": FIXTURE_ADDRESS}}}}}}),
        ),
        (
            "mixed patch",
            json!({"values": {ENDPOINT_ADDRESS: REPLACEMENT_ADDRESS, PUBLIC_KEY: 2345}}),
        ),
        (
            "direct unset",
            json!({"unset": [
                ENDPOINT_ADDRESS,
                ENDPOINT_MODEL,
                "ai.generation.endpoints.fixture-address.probed_model",
                "ai.generation.endpoints.fixture-address.input_modalities",
                "ai.generation.endpoints.fixture-address.probed_json",
                "ai.generation.endpoints.fixture-address.probed_tools",
            ]}),
        ),
    ] {
        let before = stored_config(&daemon);
        request["expected_revision"] = json!(before.0);
        let (status, body) = daemon.request(method, path, agent_headers(&managed), request.clone());
        assert_eq!(
            status,
            if path == MCP_PATH { 200 } else { 403 },
            "{label}: {body}"
        );
        assert!(body.get("error").is_some(), "{label}: {body}");
        let refusal = body.to_string();
        assert!(refusal.contains(ENDPOINT_ADDRESS), "{label}: {body}");
        assert!(!refusal.contains(FIXTURE_ADDRESS) && !refusal.contains(REPLACEMENT_ADDRESS));
        assert_eq!(
            stored_config(&daemon),
            before,
            "{label} wrote configuration"
        );

        let (status, body) = daemon.request(method, path, operator.clone(), request);
        assert_eq!(status, 200, "operator {label}: {body}");
        assert!(body.get("error").is_none(), "operator {label}: {body}");
        assert_eq!(
            stored_config(&daemon).0,
            before.0 + 1,
            "operator {label} committed"
        );
    }
    stored_config(&daemon).1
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
        &[&name, &definition.to_string(), &agent.project_id],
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

fn mcp_patch(
    daemon: &GatewayHarness,
    headers: Value,
    revision: i64,
    key: &str,
    value: Value,
) -> Value {
    let (status, body) = daemon.request(
        "POST",
        MCP_PATH,
        headers,
        json!({"expected_revision": revision, "values": {key: value}}),
    );
    assert_eq!(status, 200, "the tool answers its result: {body}");
    body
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

#[test]
fn internal_tool_discovery_preserves_python_registration_order() {
    let listed = |daemon: &GatewayHarness| {
        ["gobby-hub", "gobby-tasks"].map(|server| {
            let (status, reply) = daemon.get(&format!("/api/mcp/{server}/tools"));
            assert_eq!((status, &reply["success"]), (200, &json!(true)), "{reply}");
            let tools = reply["tools"].as_array().expect("tools array");
            assert!(tools.len() > 1);
            tools
                .iter()
                .map(|tool| tool["name"].as_str().expect("tool name").to_owned())
                .collect::<Vec<_>>()
        })
    };
    let proxy = GatewayHarness::start_with_native_tools(config_options("proxy"), &[]);
    let python = listed(&proxy);
    proxy.teardown();

    let native = GatewayHarness::start_with_native_tools(
        HarnessOptions {
            native_mount: true,
            ..config_options("native")
        },
        &[
            crate::common::gw2_harness::NATIVE_EXTERNAL_FIXTURE,
            "gobby-hub:list_cross_project_tasks",
            "gobby-tasks:get_task",
        ],
    );
    assert_eq!(listed(&native), python);
    native.teardown();
}

#[test]
fn native_gateway_accepts_legacy_worker_inventory() {
    let mut options = config_options("native");
    let configure = options.configure.take().expect("fixture configuration");
    options.configure = Some(Box::new(move |context| {
        configure(context)?;
        fs::write(context.home.join("legacy-mcp-inventory"), "")
            .map_err(|error| format!("request legacy inventory: {error}"))
    }));
    options.native_mount = true;
    let daemon = GatewayHarness::start_with_native_tools(
        options,
        &[
            crate::common::gw2_harness::NATIVE_EXTERNAL_FIXTURE,
            "gobby-tasks:get_task",
        ],
    );
    let (status, reply) = daemon.get("/api/mcp/gobby-tasks/tools");
    assert_eq!((status, &reply["success"]), (200, &json!(true)), "{reply}");
    let names = reply["tools"]
        .as_array()
        .expect("legacy tools array")
        .iter()
        .map(|tool| tool["name"].as_str().expect("tool name"))
        .collect::<Vec<_>>();
    assert!(names.contains(&"get_task") && names.contains(&"create_task"));
    assert!(names.is_sorted(), "expected legacy tool order: {names:?}");
    daemon.teardown();
}
