//! The terminal owner the daemon binds reaches registration's revival, over HTTP and MCP
//! alike, and leaves expiry's refusal of a tracked terminal in place.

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
use gobby_sessions::{SESSIONS, SessionServices, SessionsHost};
use serde_json::{Value, json};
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

fn bind_call() -> Vec<String> {
    vec![format!("bind {TERMINAL} {SESSION} {PROJECT}")]
}

/// No owner can stop a tracked terminal yet, so a bound owner leaves expiry's refusal in
/// place: the session keeps running rather than reading expired over a live CLI.
#[test]
fn http_expiry_keeps_refusing_a_tracked_terminal_with_an_owner_bound() -> Result<()> {
    with_session("active", async |pool| {
        pool.get()
            .await?
            .execute(
                "INSERT INTO terminals (id, backend, ownership, state, machine_id, project_id,
                     spawn_key, session_id)
                 VALUES ($1, 'native', 'gobby', 'pending', $2, $3, 'fixture', $4)",
                &[&TRACKED, &MACHINE, &PROJECT, &SESSION],
            )
            .await?;
        let home = tempfile::tempdir()?;
        let (terminals, port) = bound();
        let request = Request::post(format!("/api/sessions/{SESSION}/expire"))
            .extension(Admission::Admitted(api_key()))
            .body(Body::empty())?;
        let pool = Arc::new(pool);
        let answer = invoke(router(&pool, home.path(), port), request).await?;
        assert_eq!(
            answer,
            (503, json!({"detail": "Terminal runtime not available"}))
        );
        assert_eq!(status(&pool).await?, "active");
        assert!(terminals.calls().is_empty());
        Ok(())
    })
}

#[test]
fn http_registration_revival_binds_the_terminal_through_the_bound_owner() -> Result<()> {
    with_session("active", async |pool| {
        park_terminal_seat(&pool).await?;
        let home = tempfile::tempdir()?;
        std::fs::write(home.path().join("machine_id"), MACHINE.to_string())?;
        let (terminals, port) = bound();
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
        let pool = Arc::new(pool);
        let (code, _) = invoke(router(&pool, home.path(), port), request).await?;
        assert_eq!(code, 200);
        assert_eq!(status(&pool).await?, "active");
        assert_eq!(terminals.calls(), bind_call());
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

#[test]
fn mcp_registration_revival_binds_the_terminal_through_the_bound_owner() -> Result<()> {
    with_session("active", async |pool| {
        park_terminal_seat(&pool).await?;
        let (terminals, port) = bound();
        let pool = Arc::new(pool);
        let tools = SessionsTools::new(
            Arc::clone(&pool),
            Arc::new(NoTaskReads),
            Arc::new(NoCheckouts),
            || Ok(MACHINE.to_string()),
        )
        .with_terminals(port);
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
        assert_eq!(terminals.calls(), bind_call());
        Ok(())
    })
}
