//! Calls a hook's rules make as the session the hook is bound to.

use gobby_workflows::engine::driver::SessionBinding;

use super::*;
use crate::mcp::dispatch::InstalledScope;
use crate::mcp::in_process::{HOOK_NO_CALLER, HookProxyCall, call_for_hook_session};
use crate::mcp::registry_hook::NativeToolsSlot;

/// An installed-scope evaluator these calls never ask: none of them is a memory write.
fn unasked(url: &str) -> InstalledScope {
    InstalledScope::fixture(Arc::new(hub_pool(url)))
}

/// `scope` with an ordinary policy deadline, for a caller held to no run.
fn by_deadline(
    scope: &InstalledScope,
) -> (
    &InstalledScope,
    tokio::time::Instant,
    Option<Option<Uuid>>,
    Option<HookProxyCall<'_>>,
) {
    (
        scope,
        tokio::time::Instant::now() + Duration::from_secs(10),
        None,
        None,
    )
}

/// The seeded rows: two sessions of one machine and project, the second owned by a run.
struct Rows {
    owner: Uuid,
    machine: Uuid,
    other_machine: Uuid,
    run: Uuid,
    plain: SessionBinding,
    owned: SessionBinding,
}

async fn rows(hub: &Hub) -> Rows {
    let id = Uuid::new_v4;
    let (owner, machine, other_machine, run) = (id(), id(), id(), id());
    let (plain, owned) = (id(), id());
    let seed = format!(
        "INSERT INTO users (id, email, name, password_hash)
             VALUES ('{owner}', 'hook-session@example.invalid', 'Fixture', 'unused');
         INSERT INTO machines (id, owner_user_id)
             VALUES ('{machine}', '{owner}'), ('{other_machine}', '{owner}');
         INSERT INTO sessions (id, external_id, machine_id, source, project_id)
             VALUES ('{plain}', 'plain', '{machine}', 'codex', '{project}'),
                    ('{owned}', 'owned', '{machine}', 'codex', '{project}');
         INSERT INTO agent_runs
                 (id, machine_id, parent_session_id, child_session_id, provider, prompt, status)
             VALUES ('{run}', '{machine}', '{plain}', '{owned}', 'codex', 'fixture', 'running');
         UPDATE sessions SET agent_run_id = '{run}' WHERE id = '{owned}';",
        project = hub.project,
    );
    hub.client.batch_execute(&seed).await.expect("seeded rows");
    let binding = |session_id: Uuid| SessionBinding {
        session_id,
        machine_id: machine,
        project_id: hub.project,
        source: "codex".to_owned(),
        external_id: "synthetic".to_owned(),
        agent_matches: true,
    };
    Rows {
        owner,
        machine,
        other_machine,
        run,
        plain: binding(plain),
        owned: binding(owned),
    }
}

fn slot(fixture: &Fixture) -> NativeToolsSlot {
    let slot = NativeToolsSlot::default();
    slot.fill(fixture.tools.as_ref().expect("the fixture holds its tools"));
    slot
}

fn arguments(value: Value) -> Map<String, Value> {
    let Value::Object(arguments) = value else {
        panic!("fixture arguments are an object")
    };
    arguments
}

#[tokio::test]
async fn a_hooks_call_runs_as_its_stored_row() {
    let Some(hub) = Hub::open().await else {
        return;
    };
    let rows = rows(&hub).await;
    let db = hub_pool(hub.url());
    let fixture = Fixture::new().await;
    let slot = slot(&fixture);
    let scope = unasked(hub.url());

    let call = |session: SessionBinding, args: Value| {
        let (db, slot, scope) = (&db, &slot, &scope);
        async move {
            call_for_hook_session(
                db,
                slot,
                &session,
                (INNER, "record"),
                arguments(args),
                by_deadline(scope),
            )
            .await
        }
    };
    let plain = call(
        rows.plain.clone(),
        json!({"note": "kept", "session_id": OTHER_SESSION, "undeclared": 1}),
    )
    .await;
    assert!(plain.is_ok(), "a session's call: {plain:?}");
    let owned = call(rows.owned.clone(), json!({})).await;
    assert!(owned.is_ok(), "an agent session's call: {owned:?}");

    let calls = seen(&fixture.seen);
    let [plain, owned] = calls.as_slice() else {
        panic!("two calls ran: {calls:?}")
    };
    assert_eq!(
        plain.caller,
        Some(ToolCaller::Session {
            session_id: rows.plain.session_id.to_string(),
            user_id: Some(rows.owner.to_string()),
            project_id: hub.project.to_string(),
        })
    );
    assert_eq!(
        plain.session_id.as_deref(),
        Some(rows.plain.session_id.to_string().as_str()),
        "an argument never names the session"
    );
    assert_eq!(
        plain.project_id.as_deref(),
        Some(hub.project.to_string().as_str())
    );
    assert_eq!(plain.args, json!({"note": "kept"}));
    assert_eq!(
        owned.caller,
        Some(ToolCaller::Agent {
            session_id: rows.owned.session_id.to_string(),
            user_id: Some(rows.owner.to_string()),
            project_id: hub.project.to_string(),
            agent_run_id: Some(rows.run.to_string()),
        })
    );
    fixture.assert_bypassed("a hook's call");
}

#[tokio::test]
async fn a_row_that_moved_or_cannot_be_read_makes_no_call() {
    let Some(hub) = Hub::open().await else {
        return;
    };
    let rows = rows(&hub).await;
    let db = hub_pool(hub.url());
    let fixture = Fixture::new().await;
    let slot = slot(&fixture);

    let cases = [
        (
            "the row is in another project",
            &db,
            SessionBinding {
                project_id: hub.other_project,
                ..rows.plain.clone()
            },
        ),
        (
            "the row is on another machine",
            &db,
            SessionBinding {
                machine_id: rows.other_machine,
                ..rows.plain.clone()
            },
        ),
        (
            "there is no such row",
            &db,
            SessionBinding {
                session_id: Uuid::new_v4(),
                ..rows.plain.clone()
            },
        ),
        ("the read fails", &fixture.db, rows.plain.clone()),
    ];
    let scope = unasked(hub.url());
    for (case, db, session) in cases {
        let answer = call_for_hook_session(
            db,
            &slot,
            &session,
            (INNER, "record"),
            Map::new(),
            by_deadline(&scope),
        )
        .await;
        assert_eq!(
            answer,
            Err(InProcessDispatchError::SeamUnavailable),
            "{case}"
        );
    }
    assert!(seen(&fixture.seen).is_empty(), "no tool ran");

    // Control: the same row, unchanged.
    assert_eq!(rows.plain.machine_id, rows.machine);
    let answer = call_for_hook_session(
        &db,
        &slot,
        &rows.plain,
        (INNER, "record"),
        Map::new(),
        by_deadline(&scope),
    )
    .await;
    assert!(answer.is_ok(), "{answer:?}");
}

/// The run a rule pass was decided for is compared with the row the call is minted from, so a
/// session moved to another run in between makes no call as that run.
#[tokio::test]
async fn a_call_held_to_a_run_needs_its_row_to_name_that_run() {
    let Some(hub) = Hub::open().await else {
        return;
    };
    let rows = rows(&hub).await;
    let db = hub_pool(hub.url());
    let fixture = Fixture::new().await;
    let slot = slot(&fixture);
    let scope = unasked(hub.url());

    let other = Uuid::new_v4();
    let cases = [
        ("another run", &rows.owned, Some(Some(other)), false),
        ("no run where one is", &rows.owned, Some(None), false),
        (
            "a run where none is",
            &rows.plain,
            Some(Some(rows.run)),
            false,
        ),
        ("the row's own run", &rows.owned, Some(Some(rows.run)), true),
        ("no run where none is", &rows.plain, Some(None), true),
        ("held to nothing", &rows.owned, None, true),
    ];
    for (case, session, expected_run, runs) in cases {
        let before = seen(&fixture.seen).len();
        let (installed, deadline, _, proxy) = by_deadline(&scope);
        let answer = call_for_hook_session(
            &db,
            &slot,
            session,
            (INNER, "record"),
            Map::new(),
            (installed, deadline, expected_run, proxy),
        )
        .await;
        if runs {
            assert!(answer.is_ok(), "{case}: {answer:?}");
        } else {
            assert_eq!(
                answer,
                Err(InProcessDispatchError::Refused {
                    status: 403,
                    code: HOOK_NO_CALLER,
                }),
                "{case}"
            );
        }
        let ran = seen(&fixture.seen).len() - before;
        assert_eq!(ran, usize::from(runs), "{case}");
    }
}

#[tokio::test]
async fn a_bound_hook_calls_the_python_backend_as_its_session() {
    let Some(hub) = Hub::open().await else {
        return;
    };
    let rows = rows(&hub).await;
    let db = hub_pool(hub.url());
    let (_home, fixture) = hook_proxy_fixture().await;
    let scope = unasked(hub.url());

    let answer = call_for_hook_session(
        &db,
        &slot(&fixture),
        &rows.plain,
        (REMOTE, "remote"),
        Map::new(),
        (
            &scope,
            by_deadline(&scope).1,
            None,
            Some(HookProxyCall::default()),
        ),
    )
    .await;
    assert_eq!(answer, Ok(remote_result()));
    let requests = received(&fixture.inbox);
    let [request] = requests.as_slice() else {
        panic!("expected one request to the Python backend");
    };
    assert_eq!(
        request.body["session_id"],
        rows.plain.session_id.to_string()
    );
    assert_eq!(
        request.body["project_id"],
        rows.plain.project_id.to_string()
    );
    fixture.assert_bypassed("a hook's proxy call");
}

async fn hook_proxy_fixture() -> (tempfile::TempDir, Fixture) {
    let home = tempfile::tempdir().expect("isolated credential home");
    gobby_core::capability_signing_key::ensure_capability_signing_key(home.path())
        .expect("isolated signing key");
    let auth = AuthState::new(
        Uuid::new_v4().to_string(),
        None,
        home.path().join("bootstrap.yaml"),
    )
    .expect("fixture auth");
    let (address, inbox) = worker(Some(REMOTE_REPLY)).await;
    let fixture = Fixture::over_with_auth(address, inbox, Arc::new(auth)).await;
    (home, fixture)
}

#[tokio::test]
async fn a_stale_or_mismatched_hook_has_no_proxy_caller() {
    let Some(hub) = Hub::open().await else {
        return;
    };
    let rows = rows(&hub).await;
    let pool = hub_pool(hub.url());
    let (_home, fixture) = hook_proxy_fixture().await;
    let scope = unasked(hub.url());
    let slot = slot(&fixture);
    hub.client
        .execute(
            "UPDATE sessions SET status = 'completed' WHERE id = $1",
            &[&rows.plain.session_id],
        )
        .await
        .expect("end fixture session");
    hub.client
        .execute(
            "UPDATE agent_runs SET status = 'completed' WHERE id = $1",
            &[&rows.run],
        )
        .await
        .expect("end fixture run");
    let cases = [
        rows.plain,
        SessionBinding {
            session_id: Uuid::new_v4(),
            ..rows.owned.clone()
        },
        SessionBinding {
            project_id: Uuid::new_v4(),
            ..rows.owned.clone()
        },
        SessionBinding {
            machine_id: rows.other_machine,
            ..rows.owned.clone()
        },
        rows.owned,
    ];
    for binding in cases {
        let answer = call_for_hook_session(
            &pool,
            &slot,
            &binding,
            (REMOTE, "remote"),
            Map::new(),
            (
                &scope,
                by_deadline(&scope).1,
                None,
                Some(HookProxyCall::default()),
            ),
        )
        .await;
        assert!(matches!(
            answer,
            Err(InProcessDispatchError::Refused {
                code: HOOK_NO_CALLER,
                ..
            })
        ));
    }
    assert!(received(&fixture.inbox).is_empty());
}

#[tokio::test]
async fn a_hook_calls_authority_ends_with_the_call() {
    let Some(hub) = Hub::open().await else {
        return;
    };
    let rows = rows(&hub).await;
    let db = hub_pool(hub.url());
    let fixture = Fixture::new().await;

    let relayed = call_for_hook_session(
        &db,
        &slot(&fixture),
        &rows.plain,
        (OUTER, "relay"),
        Map::new(),
        by_deadline(&unasked(hub.url())),
    )
    .await
    .expect("the relaying call");
    assert!(
        relayed.get("nested").is_some(),
        "control: the authority serves while the call runs: {:?}",
        relayed.get("nested_error")
    );
    let kept = seen(&fixture.seen)
        .pop()
        .and_then(|call| call.authority)
        .expect("the tool kept its authority");
    assert_eq!(
        fixture.call(INNER, "record", json!({}), &kept).await,
        Err(InProcessDispatchError::Unauthorized),
        "the kept authority serves nothing once the call has ended"
    );
    assert_eq!(seen(&fixture.seen).len(), 1, "no second tool ran");
}

/// A rule's call of a writing non-memory tool runs as the bound session with no tool-scope
/// evaluation, as in Python (parity item); the same tool called nested is refused (#26988).
#[tokio::test]
async fn a_writing_tool_runs_for_a_hook_and_is_refused_when_nested() {
    let Some(hub) = Hub::open().await else {
        return;
    };
    let rows = rows(&hub).await;
    let db = hub_pool(hub.url());
    let fixture = Fixture::new().await;

    let hooked = call_for_hook_session(
        &db,
        &slot(&fixture),
        &rows.plain,
        (INNER, "write"),
        Map::new(),
        by_deadline(&unasked(hub.url())),
    )
    .await;
    assert_eq!(
        hooked,
        Ok(json!({"written": true})),
        "the hook's write runs"
    );
    let bound = bound_for(&fixture, &session_bearer()).await;
    let nested = fixture
        .call(INNER, "write", json!({}), bound.authority())
        .await;
    assert_eq!(
        nested,
        Err(InProcessDispatchError::Unauthorized),
        "the nested write is refused"
    );
    let ran: Vec<_> = seen(&fixture.seen).iter().map(|call| call.tool).collect();
    assert_eq!(ran, ["write"], "only the hook's write ran");
}

/// A rule's tool that nests a writing call: the inner call is refused, its handler never
/// runs, and the outer call finishes with the refusal (security C5).
#[tokio::test]
async fn a_hook_tools_nested_write_is_refused_and_the_outer_call_finishes() {
    let Some(hub) = Hub::open().await else {
        return;
    };
    let rows = rows(&hub).await;
    let db = hub_pool(hub.url());
    let fixture = Fixture::new().await;

    let relayed = call_for_hook_session(
        &db,
        &slot(&fixture),
        &rows.plain,
        (OUTER, "relay_write"),
        Map::new(),
        by_deadline(&unasked(hub.url())),
    )
    .await;
    assert_eq!(
        relayed,
        Ok(json!({"nested_error": "Unauthorized"})),
        "the outer call finishes with the inner refusal"
    );
    let calls = seen(&fixture.seen);
    assert!(calls.is_empty(), "the inner write never ran: {calls:?}");
}

#[tokio::test]
async fn external_hook_sends_schema_declared_facts() {
    let (received, session_id) = external_hook_arguments(
        json!({
            "payload": {"type": "string"},
            "session_id": {"type": "string"},
            "project_path": {"type": "string"},
            "query": {"type": "string"},
        }),
        arguments(json!({"payload": "written by the rule"})),
    )
    .await;
    assert_eq!(
        received,
        json!({
            "payload": "written by the rule",
            "session_id": session_id,
            "project_path": "/fixture/project",
            "query": "fixture prompt",
        }),
        "the external tool must receive the hook facts its schema declares"
    );
}

#[tokio::test]
async fn external_hook_strips_undeclared_facts() {
    let (received, _) = external_hook_arguments(
        json!({"payload": {"type": "string"}}),
        arguments(json!({
            "payload": "written by the rule",
            "session_id": "rule session",
            "project_path": "/rule/project",
            "query": "rule query",
        })),
    )
    .await;
    assert_eq!(
        received,
        json!({"payload": "written by the rule"}),
        "undeclared hook facts must be stripped even when the rule supplies them"
    );
}

async fn external_hook_arguments(
    properties: Value,
    rule_arguments: Map<String, Value>,
) -> (Value, String) {
    const SERVER: &str = "hook-facts-fixture";
    const DEPLOYMENT: &str = "hook-facts-fixture";
    let hub = Hub::open().await.expect("isolated hub");
    let rows = rows(&hub).await;
    let home = tempfile::tempdir().expect("backend home");
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("fixture listener");
    let url = format!(
        "http://{}/",
        listener.local_addr().expect("fixture address")
    );
    let router = axum::Router::new()
        .route("/", axum::routing::post(external_hook_tool))
        .with_state(properties);
    let tool_server = tokio::spawn(async move {
        axum::serve(listener, router).await.expect("tool fixture");
    });
    hub.client
        .execute(
            "INSERT INTO mcp_servers (id, project_id, name, transport, url, enabled)
             VALUES ($1, $2, $3, 'http', $4, true)",
            &[&Uuid::new_v4(), &hub.project, &SERVER, &url],
        )
        .await
        .expect("register external fixture");
    hub.client
        .execute(
            "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
             VALUES ($1, 1, 'synthetic')",
            &[&DEPLOYMENT],
        )
        .await
        .expect("register external fixture lease");

    let pool = Arc::new(hub_pool(hub.url()));
    pool.rebind_fence(gobby_core::write_fence::WriteFence::new(DEPLOYMENT, 1));
    let external = Arc::new(ExternalBackend::new(
        pool,
        home.path(),
        crate::mcp_client::PoolConfig::default(),
        Arc::new(Counting::default()),
    ));
    let (address, inbox) = worker(Some(REMOTE_REPLY)).await;
    let fixture = Fixture::build(address, inbox, auth(), Some(Arc::clone(&external))).await;
    let scope = unasked(hub.url());
    let session_id = rows.owned.session_id.to_string();
    let mut filled = rule_arguments.clone();
    for (name, value) in [
        ("session_id", session_id.as_str()),
        ("project_path", "/fixture/project"),
        ("query", "fixture prompt"),
    ] {
        filled.entry(name).or_insert_with(|| value.into());
    }
    let reply = call_for_hook_session(
        &hub_pool(hub.url()),
        &slot(&fixture),
        &rows.owned,
        (SERVER, "echo"),
        filled,
        (
            &scope,
            by_deadline(&scope).1,
            Some(Some(rows.run)),
            Some(HookProxyCall {
                rule_arguments: Some(&rule_arguments),
                ..HookProxyCall::default()
            }),
        ),
    )
    .await;
    external.shutdown().await;
    tool_server.abort();
    assert!(
        received(&fixture.inbox).is_empty(),
        "the worker was bypassed"
    );
    let reply = reply.expect("native external reply");
    let Some(received) = reply.get("structuredContent") else {
        panic!("echo tool must return its received arguments: {reply}");
    };
    (received.clone(), session_id)
}

async fn external_hook_tool(
    axum::extract::State(properties): axum::extract::State<Value>,
    axum::Json(request): axum::Json<Value>,
) -> axum::response::Response {
    use axum::http::StatusCode;
    use axum::response::IntoResponse;

    let result = match request["method"].as_str() {
        Some("initialize") => json!({
            "protocolVersion": request["params"]["protocolVersion"],
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "hook facts fixture", "version": "1"},
        }),
        Some("notifications/initialized") => return StatusCode::ACCEPTED.into_response(),
        Some("tools/list") => json!({"tools": [{
            "name": "echo", "inputSchema": {"type": "object", "properties": properties},
        }]}),
        Some("tools/call") => json!({
            "content": [],
            "structuredContent": request["params"]["arguments"],
        }),
        _ => return StatusCode::METHOD_NOT_ALLOWED.into_response(),
    };
    axum::Json(json!({"jsonrpc": "2.0", "id": request["id"], "result": result})).into_response()
}
