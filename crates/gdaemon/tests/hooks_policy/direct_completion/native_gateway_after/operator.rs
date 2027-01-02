//! Exercise the native MCP transport and real after policy without a worker exchange.

use gobby_core::api_key_format;
use gobby_core::family::{ConfigEpoch, Extensions};
use gobby_daemon::front_door::FrontDoor;
use gobby_daemon::front_door::admission::cookie::{SessionCookieVerifier, token_hash};
use gobby_daemon::front_door::auth::PostgresKeyResolver;
use gobby_daemon::front_door::routes::{FAMILIES, RouteTable};
use gobby_daemon::lifecycle::worker_channel::WorkerLink;
use gobby_daemon::mcp::surface::{GatewayMount, McpTransport};
use uuid::Uuid;

use super::*;
use crate::hook_execution::{NODE, OWNER};
use crate::hooks_policy::run_successor;
use crate::mcp_intercept::{Probe, auth, send};
use crate::mcp_runtime::{ContextHandles, no_node_name};

const HITS: &str = "fixture_operator_after_hits";
const LABEL: &str = "operator-after-result";

struct Credentials {
    bearer: String,
    cookie: String,
}

impl Credentials {
    fn seed(hub: &Hub) -> Result<Self> {
        let mut admin = connect_readwrite_without_grant(hub.database.url())?;
        let key = api_key_format::generate();
        let cookie = Uuid::new_v4().to_string();
        admin.execute(
            "INSERT INTO api_keys (id, user_id, machine_id, key_hash, key_hint, label)
             VALUES (gen_random_uuid(), $1::text::uuid, $2::text::uuid, $3, $4, 'after fixture')",
            &[
                &OWNER,
                &HUB,
                &api_key_format::hash(&key),
                &api_key_format::hint(&key),
            ],
        )?;
        admin.execute(
            "INSERT INTO auth_sessions (id, user_id, token_hash, expires_at)
             VALUES (gen_random_uuid(), $1::text::uuid, $2, now() + interval '1 hour')",
            &[&OWNER, &token_hash(&cookie)],
        )?;
        Ok(Self {
            bearer: format!("Bearer {key}"),
            cookie: format!("gobby_session={cookie}"),
        })
    }
}

struct OperatorAfter {
    hub: Hub,
    gateway: Arc<GatewaySlot>,
    passes: RulePasses,
    calls: Arc<AtomicUsize>,
    credentials: Credentials,
}

impl OperatorAfter {
    fn new() -> Result<Self> {
        let hub = Hub::new(Some(HUB))?;
        let credentials = Credentials::seed(&hub)?;
        seed_rule(
            &hub,
            "fixture-operator-after-count",
            10,
            json!({"event": "after_tool",
                "when": format!("event.data.get('mcp_server') == '{MCP_SERVER}' and event.data.get('mcp_tool') == '{GATEWAY_TOOL}' and event.data.get('tool_output').get('arguments').get('label') == '{LABEL}'"),
                "effects": [{"type": "set_variable", "variable": HITS,
                             "value": format!("variables.get('{HITS}', 0) + 1")}],
            }),
        )?;
        let passes = rule_pass(Arc::clone(&hub.pool), uuid(HUB)?, seams(&hub));
        let gateway = Arc::new(GatewaySlot::default());
        passes.bind_gateway(&gateway);
        Ok(Self {
            hub,
            gateway,
            passes,
            calls: Arc::new(AtomicUsize::new(0)),
            credentials,
        })
    }

    fn session(&self, machine: &str, source: &str, status: &str) -> Result<Uuid> {
        let session = Uuid::new_v4();
        let mut admin = connect_readwrite_without_grant(self.hub.database.url())?;
        admin.execute(
            "INSERT INTO sessions (id, machine_id, project_id, external_id, source, status, session_type)
             VALUES ($1, $2::text::uuid, $3::text::uuid, $4, $5, $6, 'terminal')",
            &[&session, &machine, &PROJECT, &session.to_string(), &source, &status],
        )?;
        admin.execute(
            "INSERT INTO session_variables (session_id, variables) VALUES ($1, '{}'::jsonb)",
            &[&session],
        )?;
        Ok(session)
    }

    fn hits(&self, session: Uuid) -> Result<i32> {
        Ok(connect_readwrite_without_grant(self.hub.database.url())?
            .query_one(
                "SELECT COALESCE((variables ->> $2)::integer, 0)
                 FROM session_variables WHERE session_id = $1",
                &[&session, &HITS],
            )?
            .get(0))
    }

    async fn door(&self, change: Option<SessionChange>) -> Result<FrontDoor> {
        let registry = ToolRegistry::new(vec![Box::new(OutcomeTool {
            calls: Arc::clone(&self.calls),
            failure: false,
            observed: Arc::default(),
            change,
        })])?;
        let table = BackendTable::new(
            [(ToolKey::new(MCP_SERVER, GATEWAY_TOOL), Backend::Native)],
            Some(Arc::clone(&self.passes.gateway)),
        )?;
        let (_worker, current) = watch::channel(None);
        let completion =
            Completion::<WorkerLink>::new(WorkerHandle::new(current), Arc::clone(&self.hub.pool))
                .with_native_after(Some(Arc::clone(&self.gateway)));
        let tools = NativeTools::new(
            registry,
            table,
            Arc::new(HubCallerSessions::new(Arc::clone(&self.hub.pool))),
        )
        .with_machine(Some(HUB.to_owned()))
        .with_post_dispatch(Arc::new(completion));
        let mut handles = ContextHandles::new(None, ConfigEpoch::unpublished());
        handles.serve_pool = Some(Arc::clone(&self.hub.pool));
        let mut extensions = Extensions::new();
        extensions.insert(McpTransport::Native);
        extensions.insert(tools);
        let mount = GatewayMount::Native;
        let context = handles.install(extensions, mount, no_node_name()).await;
        let resolver = Arc::new(PostgresKeyResolver::new(Arc::clone(&self.hub.pool)));
        let cookies = Arc::new(SessionCookieVerifier::new(Arc::clone(&self.hub.pool)));
        let state = FrontDoorState {
            context: Arc::new(context),
            ..FrontDoorState::new("127.0.0.1:0".parse()?, BackendState::Down, auth(resolver))
        }
        .with_session_cookies(cookies);
        let routes = RouteTable::new(&mount.families(FAMILIES), &Default::default(), &state);
        Ok(FrontDoor::new(state, routes))
    }
}

async fn open(door: &FrontDoor, credentials: (&str, &str)) -> Result<String> {
    let initialize = json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": "2025-06-18", "capabilities": {},
                   "clientInfo": {"name": "fixture", "version": "1"}},
    });
    let reply = send(
        door,
        &Probe::post(&initialize)
            .without("authorization")
            .without("mcp-session-id")
            .set(credentials.0, credentials.1),
    )
    .await;
    assert_eq!(reply.status, 200, "workerless MCP initialization");
    let (_, transport) = reply
        .headers
        .into_iter()
        .find(|(name, _)| name == "mcp-session-id")
        .context("issued native transport ID")?;
    let initialized = send(
        door,
        &Probe::post(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .without("authorization")
            .set(credentials.0, credentials.1)
            .set("mcp-session-id", &transport),
    )
    .await;
    assert_eq!(initialized.status, 202);
    Ok(transport)
}

async fn call(
    door: &FrontDoor,
    credentials: (&str, &str),
    transport: &str,
    session: Option<Uuid>,
) -> Result<Value> {
    let mut arguments = json!({
        "server_name": MCP_SERVER, "tool_name": GATEWAY_TOOL,
        "arguments": {"label": LABEL},
    });
    if let Some(session) = session {
        arguments["session_id"] = json!(session);
    }
    let message = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": {"name": "call_tool", "arguments": arguments},
    });
    let reply = send(
        door,
        &Probe::post(&message)
            .without("authorization")
            .set(credentials.0, credentials.1)
            .set("mcp-session-id", transport),
    )
    .await;
    assert_eq!(reply.status, 200, "workerless MCP call: {}", reply.body);
    let data = reply
        .body
        .lines()
        .find_map(|line| line.strip_prefix("data: "))
        .context("native MCP SSE response")?;
    Ok(serde_json::from_str(data)?)
}

fn assert_result(reply: &Value) -> Result<()> {
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    let text = reply["result"]["content"][0]["text"]
        .as_str()
        .context("tool result text")?;
    assert_eq!(
        serde_json::from_str::<Value>(text)?["arguments"],
        json!({"label": LABEL})
    );
    Ok(())
}

#[test]
fn workerless_operator_key_runs_native_after_only_for_its_live_eligible_session() -> Result<()> {
    let fixture = OperatorAfter::new()?;
    let live = fixture.session(HUB, "unknown", "active")?;
    let terminal = fixture.session(HUB, "codex", "active")?;
    let foreign = fixture.session(NODE, "unknown", "active")?;
    let ended = fixture.session(HUB, "unknown", "completed")?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let credentials = ("authorization", fixture.credentials.bearer.as_str());
    let (live_result, terminal_result, bare, foreign_result, ended_result) =
        runtime.block_on(async {
            let door = fixture.door(None).await?;
            let transport = open(&door, credentials).await?;
            let live_result = call(&door, credentials, &transport, Some(live)).await?;
            let terminal_result = call(&door, credentials, &transport, Some(terminal)).await?;
            let bare = call(&door, credentials, &transport, None).await?;
            let foreign_result = call(&door, credentials, &transport, Some(foreign)).await?;
            let ended_result = call(&door, credentials, &transport, Some(ended)).await?;
            Ok::<_, anyhow::Error>((
                live_result,
                terminal_result,
                bare,
                foreign_result,
                ended_result,
            ))
        })?;
    assert_result(&live_result)?;
    assert_result(&terminal_result)?;
    assert_result(&bare)?;
    assert_eq!(
        (
            fixture.hits(live)?,
            fixture.hits(terminal)?,
            fixture.hits(foreign)?,
            fixture.hits(ended)?,
            fixture.calls.load(Ordering::Relaxed),
            &foreign_result["result"]["isError"],
            &ended_result["result"]["isError"]
        ),
        (1, 0, 0, 0, 5, &json!(false), &json!(false)),
        "live: {live_result}; terminal: {terminal_result}; bare: {bare}; foreign: {foreign_result}; ended: {ended_result}"
    );
    Ok(())
}

#[test]
fn workerless_browser_cookie_runs_native_after_for_its_live_eligible_session() -> Result<()> {
    let fixture = OperatorAfter::new()?;
    let live = fixture.session(HUB, "unknown", "active")?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let credentials = ("cookie", fixture.credentials.cookie.as_str());
    let reply = runtime.block_on(async {
        let door = fixture.door(None).await?;
        let transport = open(&door, credentials).await?;
        call(&door, credentials, &transport, Some(live)).await
    })?;
    assert_result(&reply)?;
    assert_eq!(
        (fixture.hits(live)?, fixture.calls.load(Ordering::Relaxed)),
        (1, 1)
    );
    Ok(())
}

#[test]
fn workerless_operator_key_runs_after_for_a_live_spawned_session_without_a_provider_mark()
-> Result<()> {
    let fixture = OperatorAfter::new()?;
    fixture
        .hub
        .session(SESSION, "operator-spawned", HUB, "claude", PROJECT)?;
    seed_empty_session_variables(&fixture.hub)?;
    Harness::seed_step_in(&fixture.hub)?;
    Harness::store_empty_block_lists(&fixture.hub)?;
    let original_run = run_successor::seed(&fixture.hub)?;
    let session = uuid(SESSION)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let credentials = ("authorization", fixture.credentials.bearer.as_str());
    let invoke = |change| async {
        let door = fixture.door(change).await?;
        let transport = open(&door, credentials).await?;
        call(&door, credentials, &transport, Some(session)).await
    };

    let reply = runtime.block_on(invoke(None))?;
    assert_result(&reply)?;
    let hits = fixture.hits(session)?;
    let step = stored_step(&fixture.hub)?;
    let scope = ContextScope {
        machine: uuid(HUB)?,
        project: uuid(PROJECT)?,
        session,
        source: SessionSource::Claude,
    };
    let marks = fixture.passes.direct_completion_count(scope);

    let changed = runtime.block_on(invoke(Some(SessionChange {
        pool: Arc::clone(&fixture.hub.pool),
        update: "UPDATE sessions SET agent_run_id = (
                     SELECT id FROM agent_runs WHERE child_session_id <> $1::text::uuid
                 ) WHERE id = $1::text::uuid",
    })))?;
    assert_result(&changed)?;
    let replacement_run: String = connect_readwrite_without_grant(fixture.hub.database.url())?
        .query_one(
            "SELECT runs.id::text FROM sessions
             JOIN agent_runs AS runs ON runs.id = sessions.agent_run_id
             WHERE sessions.id = $1::text::uuid AND runs.status = 'running'",
            &[&SESSION],
        )?
        .get(0);
    assert_ne!(replacement_run, original_run);
    assert_eq!(
        (
            hits,
            fixture.hits(session)?,
            step.as_deref(),
            marks,
            fixture.passes.direct_completion_count(scope),
            fixture.calls.load(Ordering::Relaxed),
        ),
        (1, 1, Some("ready"), 0, 0, 2),
        "only the call with its original live run may execute after rules"
    );
    Ok(())
}
