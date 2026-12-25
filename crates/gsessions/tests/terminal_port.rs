//! The terminal owner the daemon binds reaches registration's revival, over HTTP and MCP
//! alike, and stops a tracked terminal for the HTTP expiry.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, Response, request::Parts};
use gobby_core::admission::{Admission, Caller};
use gobby_core::domain_error::DomainError;
use gobby_core::family::{
    ConfigEpoch, ContextParts, Extensions, FamilyContext, FramePublisher, PublishRefused,
    config_channel,
};
use gobby_core::mcp::{ToolCaller, ToolContext, ToolRegistry};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::{BoxFut, RouteFamily};
use gobby_sessions::git_views::{CheckoutRead, CheckoutSession, Workspace};
use gobby_sessions::mcp::{SERVER, SessionsTools};
use gobby_sessions::model::TaskRefs;
use gobby_sessions::ports::{
    DefinitionCapabilities, ProjectScope, SessionTerminalsPort, TaskRead, TerminalBinding,
};
use gobby_sessions::terminal_kill::ExpiryTerminal;
use gobby_sessions::{SESSIONS, SessionServices, SessionsHost};
use serde_json::{Map, Value, json};
use uuid::Uuid;

mod support;
use support::{MACHINE, PROJECT, SESSION, USER, with_session};

const TERMINAL: &str = "33000000-0000-4000-8000-0000000000f1";
const TRACKED: Uuid = Uuid::from_u128(0x330000000000400080000000000000f2);

/// Records every call the routes make on the bound terminal owner.
#[derive(Default)]
struct RecordingTerminals {
    calls: Mutex<Vec<String>>,
}

impl RecordingTerminals {
    fn record(&self, call: String) {
        self.calls.lock().unwrap().push(call);
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

impl TerminalBinding for RecordingTerminals {
    fn bind_session<'a>(
        &'a self,
        terminal_id: &'a str,
        session_id: Uuid,
        project_id: Uuid,
    ) -> BoxFut<'a, ()> {
        self.record(format!("bind {terminal_id} {session_id} {project_id}"));
        Box::pin(async {})
    }
}

impl ExpiryTerminal for RecordingTerminals {
    fn find_tracked(&self, session_id: Uuid) -> BoxFut<'_, Result<Option<Uuid>, DomainError>> {
        self.record(format!("find tracked {session_id}"));
        Box::pin(async { Ok(Some(TRACKED)) })
    }

    fn terminate_tracked(
        &self,
        session_id: Uuid,
        terminal_id: Uuid,
    ) -> BoxFut<'_, Result<bool, DomainError>> {
        self.record(format!("terminate tracked {session_id} {terminal_id}"));
        Box::pin(async { Ok(true) })
    }

    fn verify_and_terminate_untracked<'a>(
        &'a self,
        _context: &'a Map<String, Value>,
    ) -> BoxFut<'a, bool> {
        self.record("terminate untracked".to_owned());
        Box::pin(async { false })
    }

    fn clear_trackers(&self, session_id: Uuid) {
        self.record(format!("clear trackers {session_id}"));
    }
}

fn bound() -> (Arc<RecordingTerminals>, SessionTerminalsPort) {
    let terminals = Arc::new(RecordingTerminals::default());
    let port = SessionTerminalsPort(Arc::clone(&terminals) as _);
    (terminals, port)
}

#[derive(Clone)]
struct Host(Option<SessionServices>);

impl SessionsHost for Host {
    fn session_services(&self) -> Option<SessionServices> {
        self.0.clone()
    }

    fn definitions(&self) -> Option<Arc<dyn DefinitionCapabilities>> {
        None
    }

    fn presents_recovery_key(&self, _parts: &Parts) -> bool {
        false
    }
}

struct SilentPublisher;

impl FramePublisher for SilentPublisher {
    fn publish_frames(&self, _filter: &Value, _frames: Vec<String>) -> Result<(), PublishRefused> {
        Ok(())
    }
}

fn router(pool: &Arc<Pool>, home: &Path, port: SessionTerminalsPort) -> Router {
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let mut extensions = Extensions::new();
    extensions.insert(port);
    let context = FamilyContext::new(ContextParts {
        publisher: Arc::new(SilentPublisher),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(Arc::clone(pool)),
        config,
        home: home.to_owned(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions,
    });
    let router: Router<Host> = SESSIONS.router();
    router.with_state(Host(SessionServices::from_context(&context)))
}

fn api_key() -> Caller {
    Caller::ApiKey {
        user_id: USER.to_string(),
        machine_id: MACHINE.to_string(),
        key_id: "synthetic-terminal-caller".into(),
    }
}

async fn invoke<S>(mut service: S, request: Request<Body>) -> Result<(u16, Value)>
where
    S: axum::ServiceExt<Request<Body>, Response = Response<Body>, Error = Infallible>,
{
    let response = service.call(request).await?;
    let status = response.status().as_u16();
    let body = serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await?)?;
    Ok((status, body))
}

/// Parks the fixture session as an expired terminal seat that names its gobby terminal.
async fn park_terminal_seat(pool: &Pool) -> Result<()> {
    let client = pool.get().await?;
    client
        .execute(
            "UPDATE sessions SET session_type = 'terminal', status = 'expired',
                 terminal_context = $2
             WHERE id = $1",
            &[&SESSION, &json!({ "gobby_terminal_id": TERMINAL })],
        )
        .await?;
    Ok(())
}

async fn status(pool: &Pool) -> Result<String> {
    let client = pool.get().await?;
    let row = client
        .query_one("SELECT status FROM sessions WHERE id = $1", &[&SESSION])
        .await?;
    Ok(row.try_get(0)?)
}

/// The session a terminal row is bound to.
async fn bound_session(pool: &Pool, terminal: Uuid) -> Result<Option<Uuid>> {
    let client = pool.get().await?;
    let row = client
        .query_one(
            "SELECT session_id FROM terminals WHERE id = $1",
            &[&terminal],
        )
        .await?;
    Ok(row.try_get(0)?)
}

/// Registers the fixture session over HTTP with the bound terminal owner `port`.
async fn http_register(pool: &Arc<Pool>, port: SessionTerminalsPort) -> Result<u16> {
    let home = tempfile::tempdir()?;
    std::fs::write(home.path().join("machine_id"), MACHINE.to_string())?;
    let body = json!({
        "external_id": "fixture-session",
        "source": "codex",
        "project_id": PROJECT,
    });
    let request = Request::post("/api/sessions/register")
        .header("content-type", "application/json")
        .header("x-gobby-session-id", SESSION.to_string())
        .extension(Admission::Admitted(api_key()))
        .body(Body::from(body.to_string()))?;
    let (code, _) = invoke(router(pool, home.path(), port), request).await?;
    Ok(code)
}

/// Expiry stops the session's tracked terminal through the bound owner, never through the
/// unbound default, and the owner's proven kill expires the session.
#[test]
fn http_expiry_stops_a_tracked_terminal_through_the_bound_owner() -> Result<()> {
    with_session("active", async |pool| {
        let home = tempfile::tempdir()?;
        let (terminals, port) = bound();
        let request = Request::post(format!("/api/sessions/{SESSION}/expire"))
            .extension(Admission::Admitted(api_key()))
            .body(Body::empty())?;
        let pool = Arc::new(pool);
        let answer = invoke(router(&pool, home.path(), port), request).await?;
        assert_eq!(
            answer,
            (
                200,
                json!({"status": "expired", "session_id": SESSION, "terminal_killed": true})
            )
        );
        assert_eq!(status(&pool).await?, "expired");
        assert_eq!(
            terminals.calls(),
            [
                format!("find tracked {SESSION}"),
                format!("terminate tracked {SESSION} {TRACKED}"),
                format!("clear trackers {SESSION}"),
            ]
        );
        Ok(())
    })
}

/// Registration revives a parked terminal seat without binding the pane its stored context
/// names: only a later attested hook binds a pane, so the owner sees no call.
#[test]
fn http_registration_revival_binds_no_terminal() -> Result<()> {
    with_session("active", async |pool| {
        park_terminal_seat(&pool).await?;
        let (terminals, port) = bound();
        let pool = Arc::new(pool);
        assert_eq!(http_register(&pool, port).await?, 200);
        assert_eq!(status(&pool).await?, "active");
        assert_eq!(terminals.calls(), Vec::<String>::new());
        Ok(())
    })
}

/// Control: a pane bound to the session before revival stays bound through it.
#[test]
fn http_registration_revival_keeps_a_pane_bound_before_it() -> Result<()> {
    with_session("active", async |pool| {
        park_terminal_seat(&pool).await?;
        let terminal = Uuid::parse_str(TERMINAL)?;
        pool.get()
            .await?
            .execute(
                "INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id,
                   locator, locator_key, host_epoch, rows, cols, project_id, session_id)
                 VALUES ($1, 'native', 'gobby', 'live', 'fixture-spawn', $2,
                   '{\"host_terminal_id\":\"fixture-host\"}', 'fixture-host',
                   'fixture-host-epoch', 24, 80, $3, $4)",
                &[&terminal, &MACHINE, &PROJECT, &SESSION],
            )
            .await?;
        let (_, port) = bound();
        let pool = Arc::new(pool);
        assert_eq!(http_register(&pool, port).await?, 200);
        assert_eq!(status(&pool).await?, "active");
        assert_eq!(bound_session(&pool, terminal).await?, Some(SESSION));
        Ok(())
    })
}

struct NoCheckouts;

impl CheckoutRead for NoCheckouts {
    fn isolated_workspace(
        &self,
        _: CheckoutSession,
        _: ProjectScope,
    ) -> BoxFut<'_, Result<Vec<Workspace>, DomainError>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    fn primary_checkout(
        &self,
        _: Uuid,
        _: Uuid,
    ) -> BoxFut<'_, Result<Option<PathBuf>, DomainError>> {
        Box::pin(async { Ok(None) })
    }
}

struct NoTaskReads;

impl TaskRead for NoTaskReads {
    fn task_refs_by_session<'a>(
        &'a self,
        _ids: &'a [Uuid],
        _scope: ProjectScope,
    ) -> BoxFut<'a, Result<BTreeMap<Uuid, TaskRefs>, DomainError>> {
        Box::pin(async { Ok(BTreeMap::new()) })
    }
    fn closed_task_count(
        &self,
        _session_id: Uuid,
        _scope: ProjectScope,
    ) -> BoxFut<'_, Result<i64, DomainError>> {
        Box::pin(async { Ok(0) })
    }
}

/// The MCP registration revives the same seat without binding a pane either.
#[test]
fn mcp_registration_revival_binds_no_terminal() -> Result<()> {
    with_session("active", async |pool| {
        park_terminal_seat(&pool).await?;
        // The pane the stored context names is live and unbound, so a revival bind would land.
        let terminal = Uuid::parse_str(TERMINAL)?;
        pool.get()
            .await?
            .execute(
                "INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id,
                   locator, locator_key, host_epoch, rows, cols, project_id)
                 VALUES ($1, 'native', 'gobby', 'live', 'fixture-spawn', $2,
                   '{\"host_terminal_id\":\"fixture-host\"}', 'fixture-host',
                   'fixture-host-epoch', 24, 80, $3)",
                &[&terminal, &MACHINE, &PROJECT],
            )
            .await?;
        let (terminals, _port) = bound();
        let pool = Arc::new(pool);
        let tools = SessionsTools::new(
            Arc::clone(&pool),
            Arc::new(NoTaskReads),
            Arc::new(NoCheckouts),
            || Ok(MACHINE.to_string()),
        );
        let registry = ToolRegistry::new(vec![Box::new(tools)])?;
        let context = ToolContext {
            session_id: Some(SESSION.to_string()),
            project_id: Some(PROJECT.to_string()),
            machine_id: Some(MACHINE.to_string()),
            caller: Some(ToolCaller::ApiKey {
                user_id: USER.to_string(),
            }),
            ..ToolContext::default()
        };
        let args = json!({
            "external_id": "fixture-session",
            "source": "codex",
            "machine_id": MACHINE,
            "project_id": PROJECT,
        });
        let answer = registry
            .call(SERVER, "register_session", context, args)
            .await?;
        assert_eq!(answer["session_id"], json!(SESSION));
        assert_eq!(status(&pool).await?, "active");
        assert_eq!(terminals.calls(), Vec::<String>::new());
        assert_eq!(bound_session(&pool, terminal).await?, None);
        Ok(())
    })
}
