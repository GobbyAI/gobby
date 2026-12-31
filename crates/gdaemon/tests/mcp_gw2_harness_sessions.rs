//! `/mcp` requests that name a session, sent by several callers through the full daemon.

use std::time::Instant;

use gobby_core::api_key_format;
use gobby_daemon::front_door::admission::cookie::BROWSER_COOKIE_PREFIX;

use super::*;
use crate::common::gw2_harness::{RECORDING_SERVER, RECORDING_TOOL, seed_recording_server};
use crate::mcp_gw2_agent::poll_fixture;
use crate::memory_native::{MemoryDependencies, publish_memory_config};

/// How long one answer may take. No call here is held longer than [`HELD`].
const WAIT: Duration = Duration::from_secs(30);
/// How long the held call waits for the other request to answer or to reach the tool.
const HELD: Duration = Duration::from_secs(10);
/// A session id the backend never issued.
const UNISSUED: &str = "4a0000000000400080000000000000f1";

type Credential = Vec<(&'static str, String)>;
type Answer = Option<(u16, Vec<(String, String)>, String)>;

fn harness() -> GatewayHarness {
    GatewayHarness::start(HarnessOptions {
        configure: Some(Box::new(|context| {
            seed_recording_server(context)?;
            seed_session(context, OWN_SESSION, SEED_MACHINE_ID, SEED_PROJECT_ID)
        })),
        backend_script: Some(POLICY_PROBE_BOOTSTRAP),
        native_mount: true,
        connect_fixture: false,
    })
}

fn bearer(key: &str) -> Credential {
    vec![("authorization", format!("Bearer {key}"))]
}

/// A live API key of `user` on `machine`.
fn plant_key(harness: &GatewayHarness, user: &str, machine: &str) -> Credential {
    let key = api_key_format::generate();
    harness.execute(
        "INSERT INTO api_keys (id, user_id, machine_id, key_hash, key_hint, label)
         VALUES (gen_random_uuid(), $1::text::uuid, $2::text::uuid, $3, $4, 'fixture')",
        &[
            &user,
            &machine,
            &api_key_format::hash(&key),
            &api_key_format::hint(&key),
        ],
    );
    bearer(&key)
}

/// One `method` request in `session` under `credential`; a POST carries `body`.
fn send(
    harness: &GatewayHarness,
    credential: &Credential,
    session: &str,
    method: &str,
    body: &Value,
) -> Answer {
    let mut headers = credential.clone();
    headers.push(("mcp-session-id", session.to_owned()));
    let answer = harness.mcp_exchange(method, &headers, (method == "POST").then_some(body), WAIT);
    // The date is the one header that differs between two equal answers.
    answer.map(|(status, mut headers, body)| {
        headers.retain(|(name, _)| name != "date");
        headers.sort();
        (status, headers, body)
    })
}

fn ping() -> Value {
    json!({"jsonrpc": "2.0", "id": 5, "method": "ping"})
}

fn status(answer: &Answer) -> Option<u16> {
    answer.as_ref().map(|(status, _, _)| *status)
}

/// The session a break-glass `initialize` opens.
fn break_glass_session(harness: &GatewayHarness, credential: &Credential) -> String {
    let initialize = json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "gw2-harness", "version": "1"},
        },
    });
    let (status, headers, body) = harness
        .mcp_exchange("POST", credential, Some(&initialize), WAIT)
        .expect("the initialize answers");
    assert_eq!(status, 200, "initialize answered {body}");
    headers
        .into_iter()
        .find_map(|(name, value)| (name == "mcp-session-id").then_some(value))
        .expect("initialize names a session")
}

/// Each caller's POST, GET and DELETE in a session the operator opened, against the
/// backend's own answer to a session it never issued, then the operator's next request.
#[test]
fn each_caller_and_method_in_an_open_session() {
    let harness = harness();
    seed_other_user(&harness);
    let operator = bearer(&harness.operator_key());
    let operator_user = operator_identity(&harness).user_id;
    let second = plant_key(&harness, OTHER_USER, OTHER_MACHINE);
    let same_user = plant_key(&harness, &operator_user, SEED_MACHINE_ID);
    let break_glass: Credential = vec![("x-gobby-break-glass", harness.break_glass())];

    let mut differing = Vec::new();
    for (caller, credential, method) in [
        ("second user", &second, "POST"),
        ("second user", &second, "GET"),
        ("second user", &second, "DELETE"),
        ("break-glass", &break_glass, "POST"),
    ] {
        let session = harness.mcp_session();
        let expected = send(&harness, credential, UNISSUED, method, &ping());
        assert_eq!(status(&expected), Some(404), "the backend's own answer");
        let answered = send(&harness, credential, &session, method, &ping());
        let after = status(&send(&harness, &operator, &session, "POST", &ping()));
        if answered != expected || after != Some(200) {
            differing.push(format!(
                "{caller} {method}: answered {answered:?}, the operator's next ping {after:?}"
            ));
        }
    }

    // Requests that are answered as before.
    let session = harness.mcp_session();
    let agent = harness.agent_session(SEED_PROJECT_ID).headers();
    let unowned = break_glass_session(&harness, &break_glass);
    let unchanged = [
        ("operator", &operator, &session),
        ("same user, another key", &same_user, &session),
        ("agent token", &agent, &session),
        ("second user, session without an entry", &second, &unowned),
    ]
    .map(|(caller, credential, session)| {
        let answered = send(&harness, credential, session, "POST", &ping());
        (caller, status(&answered))
    });
    harness.teardown();
    assert_eq!(
        unchanged,
        [
            ("operator", Some(200)),
            ("same user, another key", Some(200)),
            ("agent token", Some(401)),
            ("second user, session without an entry", Some(200)),
        ]
    );
    assert!(differing.is_empty(), "{}", differing.join("\n"));
}

fn native_memory_harness() -> anyhow::Result<(GatewayHarness, Arc<MemoryDependencies>)> {
    let dependencies = Arc::new(MemoryDependencies::start()?);
    let settings = Arc::clone(&dependencies);
    let harness = GatewayHarness::start_with_native_tools(
        HarnessOptions {
            configure: Some(Box::new(move |context| {
                settings
                    .configure(context.database_url, context.home)
                    .and_then(|()| {
                        publish_memory_config(
                            context.database_url,
                            context.home,
                            context.project_dir,
                        )
                    })
                    .and_then(|()| {
                        settings.verify_active_config(context.database_url, context.home)
                    })
                    .map_err(|error| error.to_string())
            })),
            backend_script: Some(POLICY_PROBE_BOOTSTRAP),
            native_mount: true,
            connect_fixture: false,
        },
        &["gobby-memory:list_memories", "gobby-memory:create_memory"],
    );
    let (_, _, home, _, _) = harness.replay_target();
    dependencies.verify_active_config(harness.database_url(), &home)?;
    Ok((harness, dependencies))
}

fn ordinary_browser_cookie(harness: &GatewayHarness) -> String {
    use gobby_daemon::front_door::admission::cookie::{SESSION_COOKIE, token_hash};

    let user = operator_identity(harness).user_id;
    let cookie = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    harness.execute(
        "INSERT INTO auth_sessions (id, user_id, token_hash, expires_at)
         VALUES (gen_random_uuid(), $1::text::uuid, $2, now() + interval '1 hour')",
        &[&user, &token_hash(&cookie)],
    );
    format!("{SESSION_COOKIE}={cookie}")
}

fn assert_browser_memory_write(
    harness: &GatewayHarness,
    headers: &[(&'static str, String)],
    content: &str,
    project_id: &str,
    session_id: Option<&str>,
) -> anyhow::Result<()> {
    let (status, answer) = harness.post_with(
        "/api/mcp/gobby-memory/tools/create_memory",
        headers,
        &json!({"content": content, "rationale": "Synthetic browser gateway row"}),
    );
    let reply: Value = serde_json::from_str(&answer)?;
    assert_eq!(status, 200, "browser Memory REST response: {reply}");
    assert_eq!(
        reply["success"], true,
        "browser Memory REST response: {reply}"
    );
    assert!(
        !harness.backend_log().iter().any(|entry| {
            entry["event"] == "internal_call"
                && entry["server_name"] == "gobby-memory"
                && entry["tool_name"] == "create_memory"
        }),
        "the Python worker handled the browser Memory write"
    );
    let rows = harness.query(
        "SELECT project_id::text, source_session_id::text FROM memories WHERE content = $1",
        &[&content],
    );
    assert_eq!(rows.len(), 1, "one browser Memory write persisted");
    assert_eq!(rows[0].get::<_, String>(0), project_id);
    assert_eq!(rows[0].get::<_, Option<String>>(1).as_deref(), session_id);
    Ok(())
}

#[test]
fn ordinary_browser_creates_memory_natively_through_rest_without_a_logical_session()
-> anyhow::Result<()> {
    let (harness, _dependencies) = native_memory_harness()?;
    let headers = [("cookie", ordinary_browser_cookie(&harness))];
    assert_browser_memory_write(
        &harness,
        &headers,
        "Memory created by an ordinary browser with no logical session",
        gobby_core::project::PERSONAL_PROJECT_ID,
        None,
    )?;
    harness.teardown();
    Ok(())
}

#[test]
fn ordinary_browser_creates_native_memory_for_a_named_logical_session() -> anyhow::Result<()> {
    let (harness, _dependencies) = native_memory_harness()?;
    let session = harness.agent_session(SEED_PROJECT_ID);
    let headers = [
        ("cookie", ordinary_browser_cookie(&harness)),
        ("x-gobby-session-id", session.session_id.clone()),
    ];
    assert_browser_memory_write(
        &harness,
        &headers,
        "Memory created by an ordinary browser for a named logical session",
        &session.project_id,
        Some(&session.session_id),
    )?;
    harness.teardown();
    Ok(())
}

#[test]
fn ordinary_browser_memory_refuses_an_unresolved_or_mismatched_session() -> anyhow::Result<()> {
    let (harness, _dependencies) = native_memory_harness()?;
    let session = harness.agent_session(SEED_PROJECT_ID);
    let other_project = uuid::Uuid::new_v4().to_string();
    harness.execute(
        "INSERT INTO projects (id, name) VALUES ($1::text::uuid, 'browser-memory-other')",
        &[&other_project],
    );
    let cookie = ordinary_browser_cookie(&harness);
    let unknown_session = uuid::Uuid::new_v4().to_string();
    for (reference, caller_project, target_project, content) in [
        (
            unknown_session.as_str(),
            SEED_PROJECT_ID,
            other_project.as_str(),
            "Memory refused for an unresolved session with an explicit project override",
        ),
        (
            session.session_id.as_str(),
            other_project.as_str(),
            SEED_PROJECT_ID,
            "Memory refused for a session outside the selected caller project",
        ),
    ] {
        let (status, answer) = harness.post_with(
            "/api/mcp/gobby-memory/tools/create_memory",
            &[
                ("cookie", cookie.clone()),
                ("x-gobby-session-id", reference.to_owned()),
                ("x-gobby-caller-project-id", caller_project.to_owned()),
                ("x-gobby-project-id", target_project.to_owned()),
            ],
            &json!({"content": content, "rationale": "Synthetic browser gateway row"}),
        );
        assert_eq!(status, 409, "browser Memory REST response: {answer}");
        assert_eq!(
            serde_json::from_str::<Value>(&answer)?,
            json!({"detail": {
                "success": false,
                "error_code": "SESSION_REQUIRED",
                "error": "Wrapper caller session could not be resolved",
                "terminal_context_seen": false,
            }}),
        );
        assert!(
            harness
                .query("SELECT id FROM memories WHERE content = $1", &[&content])
                .is_empty(),
            "refused Browser request wrote Memory",
        );
    }
    assert!(
        !harness.backend_log().iter().any(|entry| {
            entry["event"] == "internal_call"
                && entry["server_name"] == "gobby-memory"
                && entry["tool_name"] == "create_memory"
        }),
        "the Python worker received a refused Browser Memory request",
    );
    harness.teardown();
    Ok(())
}

#[test]
fn direct_rest_memory_honors_browser_target_and_refuses_api_key_session() -> anyhow::Result<()> {
    let (harness, _dependencies) = native_memory_harness()?;
    let session = harness.agent_session(SEED_PROJECT_ID);
    let target_project = uuid::Uuid::new_v4().to_string();
    harness.execute(
        "INSERT INTO projects (id, name) VALUES ($1::text::uuid, 'browser-memory-target')",
        &[&target_project],
    );
    let selectors = [
        ("x-gobby-session-id", session.session_id.clone()),
        ("x-gobby-caller-project-id", session.project_id.clone()),
        ("x-gobby-project-id", target_project.clone()),
    ];

    let operator = operator_identity(&harness);
    let mut key_headers = plant_key(&harness, &operator.user_id, &operator.machine_id);
    key_headers.extend_from_slice(&selectors);
    let refused_content = "Memory refused for a direct API key selecting a session";
    let (status, answer) = harness.post_with(
        "/api/mcp/gobby-memory/tools/create_memory",
        &key_headers,
        &json!({"content": refused_content, "rationale": "Synthetic API key gateway control"}),
    );
    assert_eq!(status, 403, "API key Memory REST response: {answer}");
    assert_eq!(
        serde_json::from_str::<Value>(&answer)?,
        json!({
            "error": "Session selection requires a credential bound to that session",
            "code": "session_requires_bound_credential",
        }),
    );
    assert!(
        harness
            .query(
                "SELECT id FROM memories WHERE content = $1",
                &[&refused_content]
            )
            .is_empty(),
        "refused API key request wrote Memory",
    );

    let mut browser_headers = vec![("cookie", ordinary_browser_cookie(&harness))];
    browser_headers.extend(selectors);
    assert_browser_memory_write(
        &harness,
        &browser_headers,
        "Memory created by an ordinary browser in an explicitly selected target project",
        &target_project,
        Some(&session.session_id),
    )?;
    harness.teardown();
    Ok(())
}

#[test]
fn memory_calls_keep_the_authenticated_owner_across_gateway_entries() -> anyhow::Result<()> {
    use anyhow::Context as _;

    let (harness, _dependencies) = native_memory_harness()?;
    seed_other_user(&harness);
    let foreign = plant_key(&harness, OTHER_USER, OTHER_MACHINE);
    let session = harness.mcp_session();
    let rejected_content = "Foreign owner must not write this Memory fixture";
    let denied = json!({
        "jsonrpc": "2.0", "id": 41, "method": "tools/call",
        "params": {"name": "call_tool", "arguments": {
            "server_name": "gobby-memory", "tool_name": "create_memory",
            "arguments": {"content": rejected_content, "rationale": "Synthetic gateway row"},
        }},
    });
    let unissued = send(&harness, &foreign, UNISSUED, "POST", &denied);
    assert_eq!(status(&unissued), Some(404));
    assert_eq!(
        send(&harness, &foreign, &session, "POST", &denied),
        unissued
    );
    assert!(
        harness
            .query(
                "SELECT id FROM memories WHERE content = $1",
                &[&rejected_content]
            )
            .is_empty()
    );

    let native = harness.mcp_tool(
        &session,
        "call_tool",
        json!({"server_name": "gobby-memory", "tool_name": "list_memories", "arguments": {}}),
    );
    let managed = harness.agent_session(SEED_PROJECT_ID);
    // Native Memory policy reads the definition recorded by the spawn and bound to its child.
    let definition = uuid::Uuid::new_v4().to_string();
    let definition_name = "fixture-gateway-memory-writer";
    let definition_json = json!({
        "name": definition_name,
        "prompts": {"agent": "Fixture prompt"},
        "workflows": {"rules": [], "rule_selectors": {}, "variables": {}}
    })
    .to_string();
    harness.execute(
        "INSERT INTO agent_definitions (id, project_id, name, definition_json, enabled, source)
         VALUES ($1::text::uuid, $2::text::uuid, $3, $4::text::jsonb, true, 'installed')",
        &[
            &definition,
            &managed.project_id,
            &definition_name,
            &definition_json,
        ],
    );
    harness.execute(
        "UPDATE agent_runs SET agent_name = $2 WHERE id = $1::text::uuid",
        &[&managed.run_id, &definition_name],
    );
    harness.execute(
        "INSERT INTO session_agent_definition_bindings (session_id, session_project_id, definition_id)
         VALUES ($1::text::uuid, $2::text::uuid, $3::text::uuid)",
        &[&managed.session_id, &managed.project_id, &definition],
    );
    let mut headers = managed.headers();
    headers.push(("mcp-session-id", session));
    headers.push(("mcp-protocol-version", "2025-06-18".to_owned()));
    let mut rest_results = Vec::new();
    for (path, generic, content) in [
        (
            "/api/mcp/tools/call",
            true,
            "Memory fixture via the generic REST entry",
        ),
        (
            "/api/mcp/gobby-memory/tools/create_memory",
            false,
            "Memory fixture via the named REST entry",
        ),
    ] {
        let arguments = json!({"content": content, "rationale": "Synthetic gateway row"});
        let body = if generic {
            json!({"server_name": "gobby-memory", "tool_name": "create_memory", "arguments": arguments})
        } else {
            arguments
        };
        let answer = harness.post_with(path, &headers, &body);
        let rows = harness.query(
            "SELECT project_id::text, source_session_id::text FROM memories WHERE content = $1",
            &[&content],
        );
        let owners: Vec<_> = rows
            .iter()
            .map(|row| (row.get::<_, String>(0), row.get::<_, Option<String>>(1)))
            .collect();
        rest_results.push((path, answer, owners));
    }
    // Policy events may name a Memory tool before native dispatch. The backend log
    // is the witness for requests and tool invocations that actually reach Python.
    let python_called_memory = harness.backend_log().iter().any(|entry| {
        entry["tool_name"] == "list_memories" || entry["tool_name"] == "create_memory"
    });
    assert!(
        !python_called_memory,
        "the Python worker handled a Memory tool"
    );
    let native_text = native["content"][0]["text"]
        .as_str()
        .context("the native /mcp answer must contain tool text")?;
    assert_eq!(
        serde_json::from_str::<Value>(native_text).context("native Memory list_memories answer")?,
        json!({"count": 0, "memories": []}),
    );
    for (path, (status, answer), owners) in rest_results {
        assert_eq!(status, 200, "REST response at {path}");
        let answer: Value = serde_json::from_str(&answer).context("Memory REST answer")?;
        assert_eq!(answer["success"], true, "REST response at {path}: {answer}");
        assert_eq!(
            owners,
            [(SEED_PROJECT_ID.to_owned(), Some(managed.session_id.clone()))],
            "REST identity at {path}"
        );
    }
    harness.teardown();
    Ok(())
}

/// The class B cookie an agent's sign-in link leaves. No assertion here prints the link or
/// the cookie.
fn class_b_cookie(harness: &GatewayHarness, agent: &Credential) -> Credential {
    let minted = harness
        .exchange(
            "POST",
            "/api/auth/sign-in-link",
            agent,
            Some(&json!({})),
            WAIT,
        )
        .expect("the sign-in link request answers");
    assert_eq!(minted.0, 200, "the sign-in link request");
    let minted: Value = serde_json::from_str(&minted.2).expect("a JSON sign-in link");
    let link = minted["url"].as_str().expect("a sign-in link");
    let target = &link[link.find("/api/auth/sign-in?").expect("the sign-in route")..];
    let signed_in = harness
        .exchange("GET", target, &[], None, WAIT)
        .expect("the sign-in answers");
    assert_eq!(signed_in.0, 303, "the sign-in");
    let cookie = signed_in
        .1
        .iter()
        .find(|(name, _)| name == "set-cookie")
        .and_then(|(_, value)| value.split(';').next())
        .expect("the sign-in sets a cookie")
        .to_owned();
    assert!(
        cookie.starts_with(&format!("gobby_session={BROWSER_COOKIE_PREFIX}")),
        "an agent's sign-in sets a class B cookie"
    );
    vec![("cookie", cookie)]
}

/// A confined browser's GET and a POST with no credential in the operator's session, each
/// followed by the operator's next request.
#[test]
fn a_confined_browser_and_no_credential_in_an_open_session() {
    let harness = harness();
    let operator = bearer(&harness.operator_key());
    let agent = harness.agent_session(SEED_PROJECT_ID).headers();
    let session = harness.mcp_session();
    let cookie = class_b_cookie(&harness, &agent);
    let observed = [
        ("confined browser", &cookie, "GET"),
        ("no credential", &Credential::new(), "POST"),
    ]
    .map(|(caller, credential, method)| {
        let answered = status(&send(&harness, credential, &session, method, &ping()));
        let after = status(&send(&harness, &operator, &session, "POST", &ping()));
        (caller, answered, after)
    });
    harness.teardown();
    assert_eq!(
        observed,
        [
            ("confined browser", Some(403), Some(200)),
            ("no credential", Some(401), Some(200)),
        ]
    );
}

/// Two requests in one session with one request id, the first still running: the first
/// caller gets its own result, and the second caller gets the answer to an unissued session.
#[test]
fn a_running_calls_request_id_sent_again_by_a_second_caller() {
    let harness = harness();
    seed_other_user(&harness);
    // Another key of the user who opened the session, so the backend runs the first call.
    let operator_user = operator_identity(&harness).user_id;
    let same_user = plant_key(&harness, &operator_user, SEED_MACHINE_ID);
    let second = plant_key(&harness, OTHER_USER, OTHER_MACHINE);
    let session = harness.mcp_session();
    let call = |payload: &str| {
        json!({
            "jsonrpc": "2.0", "id": 7, "method": "tools/call",
            "params": {"name": "call_tool", "arguments": {
                "server_name": RECORDING_SERVER,
                "tool_name": RECORDING_TOOL,
                "arguments": {"payload": payload},
                "session_id": OWN_SESSION,
            }},
        })
    };
    let expected = send(&harness, &second, UNISSUED, "POST", &call("second payload"));
    assert_eq!(status(&expected), Some(404), "the backend's own answer");

    let handled = harness.recorded_calls().len();
    let (first, repeated) = std::thread::scope(|scope| {
        // Dropped before the scope joins the calls, on a failed assertion too.
        let held = harness.hold_recording_tool();
        let first = scope.spawn(|| {
            send(
                &harness,
                &same_user,
                &session,
                "POST",
                &call("first payload"),
            )
        });
        poll_fixture(Instant::now() + WAIT, || {
            (harness.recorded_calls().len() != handled || first.is_finished()).then_some(())
        })
        .expect("the recording tool receives the first call before its deadline");
        if harness.recorded_calls().len() == handled {
            panic!(
                "the call ended before its tool received it: {:?}",
                first.join()
            );
        }
        let repeated =
            scope.spawn(|| send(&harness, &second, &session, "POST", &call("second payload")));
        // Release the first call at the deadline even if the repeated request is still pending.
        let _ = poll_fixture(Instant::now() + HELD, || {
            (repeated.is_finished() || harness.recorded_calls().len() != handled + 1).then_some(())
        });
        drop(held);
        (
            first.join().expect("the first request ends"),
            repeated.join().expect("the second request ends"),
        )
    });
    harness.teardown();

    let holds_first = |answer: &Answer| {
        answer
            .as_ref()
            .is_some_and(|(status, _, body)| *status == 200 && body.contains("first payload"))
    };
    assert_eq!(
        (
            holds_first(&first),
            holds_first(&repeated),
            repeated == expected
        ),
        (true, false, true),
        "the first caller got {first:?}\nthe second caller got {repeated:?}"
    );
}
