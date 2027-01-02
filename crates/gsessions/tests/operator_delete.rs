use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, Response, StatusCode, request::Parts};
use gobby_core::admission::{Admission, AgentClaims, Caller, Confinement};
use gobby_core::family::{
    ConfigEpoch, ContextParts, Extensions, FamilyContext, FramePublisher, PublishRefused,
    config_channel,
};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::RouteFamily;
use gobby_sessions::ports::DefinitionCapabilities;
use gobby_sessions::{SESSIONS, SessionServices, SessionsHost};
use serde_json::{Value, json};
use uuid::Uuid;

mod support;
use support::{MACHINE, PROJECT, SESSION, USER, with_session};

const DELETE: &str = "/api/sessions/operator/delete";
const OTHER: Uuid = Uuid::from_u128(0x32000000000040008000000000000005);
const TASK: Uuid = Uuid::from_u128(0x32000000000040008000000000000006);

#[derive(Clone)]
struct Host(Option<SessionServices>);

impl SessionsHost for Host {
    fn session_services(&self) -> Option<SessionServices> {
        self.0.clone()
    }

    fn definitions(&self) -> Option<Arc<dyn DefinitionCapabilities>> {
        None
    }

    fn presents_recovery_key(&self, _: &Parts) -> bool {
        false
    }
}

#[derive(Default)]
struct Frames(Mutex<Vec<String>>);

impl FramePublisher for Frames {
    fn publish_frames(&self, _: &Value, frames: Vec<String>) -> Result<(), PublishRefused> {
        self.0.lock().expect("frame lock").extend(frames);
        Ok(())
    }
}

fn router(services: Option<SessionServices>) -> Router {
    let router: Router<Host> = SESSIONS.router();
    router.with_state(Host(services))
}

fn services(pool: Arc<Pool>, frames: Arc<Frames>) -> Option<SessionServices> {
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let context = FamilyContext::new(ContextParts {
        publisher: frames,
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(pool),
        config,
        home: PathBuf::new(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions: Extensions::new(),
    });
    SessionServices::from_context(&context)
}

async fn delete<S>(
    router: &S,
    caller: Caller,
    reference: &str,
    project: Uuid,
) -> Result<(StatusCode, Value)>
where
    S: Clone + axum::ServiceExt<Request<Body>, Response = Response<Body>, Error = Infallible>,
{
    let request = Request::builder()
        .method(Method::POST)
        .uri(DELETE)
        .header("content-type", "application/json")
        .header("x-gobby-project-id", project.to_string())
        .extension(Admission::Admitted(caller))
        .body(Body::from(json!({"reference": reference}).to_string()))?;
    let response = router.clone().call(request).await?;
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 16_384).await?;
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)?
    };
    Ok((status, body))
}

#[tokio::test]
async fn delete_denies_unverified_callers_before_lookup() -> Result<()> {
    let router = router(None);
    for caller in [
        Caller::ApiKey {
            user_id: USER.to_string(),
            machine_id: MACHINE.to_string(),
            key_id: "synthetic-key".to_owned(),
        },
        Caller::Browser {
            user_id: USER.to_string(),
        },
        Caller::BrowserConfined(Confinement {
            user_id: USER.to_string(),
            project_id: PROJECT.to_string(),
            session_id: None,
            run_id: None,
            expires_at: i64::MAX,
        }),
        Caller::Agent(AgentClaims {
            kind: "agent_run".into(),
            session_id: SESSION.to_string(),
            project_id: PROJECT.to_string(),
            machine_id: MACHINE.to_string(),
            agent_run_id: Some(TASK.to_string()),
            managed_execution_id: None,
            iat: 1,
            exp: i64::MAX,
        }),
    ] {
        let (status, _) = delete(&router, caller, &SESSION.to_string(), PROJECT).await?;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }
    Ok(())
}

#[test]
fn delete_preserves_project_resolution_and_retained_references() -> Result<()> {
    with_session("completed", async |pool| {
        let pool = Arc::new(pool);
        let frames = Arc::new(Frames::default());
        let router = router(services(Arc::clone(&pool), Arc::clone(&frames)));
        let db = pool.get().await?;
        db.execute(
            "INSERT INTO projects (id, name) VALUES ($1, 'other-project')",
            &[&OTHER],
        )
        .await?;
        db.execute(
            "INSERT INTO tasks (id, project_id, title, seq_num, created_in_session_id)
             VALUES ($1, $2, 'Retained task', 1, $3)",
            &[&TASK, &PROJECT, &SESSION],
        )
        .await?;

        let (mismatched, refusal) =
            delete(&router, Caller::BreakGlass, "other-project#9", PROJECT).await?;
        assert_eq!(mismatched, StatusCode::NOT_FOUND);
        assert_eq!(refusal["detail"]["code"], "session_reference_not_found");
        let (blocked, refusal) =
            delete(&router, Caller::BreakGlass, "fixture-project#9", OTHER).await?;
        assert_eq!(blocked, StatusCode::CONFLICT);
        assert_eq!(
            refusal["detail"],
            format!(
                "Cannot delete session {SESSION}: retained references: created tasks #1. Release or reassign them before deleting the session."
            )
        );
        let present = db
            .query_opt("SELECT id FROM sessions WHERE id = $1", &[&SESSION])
            .await?;
        assert!(present.is_some());
        assert!(frames.0.lock().expect("frame lock").is_empty());

        db.execute(
            "UPDATE tasks SET created_in_session_id = NULL WHERE id = $1",
            &[&TASK],
        )
        .await?;
        let (status, body) =
            delete(&router, Caller::BreakGlass, &SESSION.to_string(), OTHER).await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["session_id"], SESSION.to_string());
        let present = db
            .query_opt("SELECT id FROM sessions WHERE id = $1", &[&SESSION])
            .await?;
        assert!(present.is_none());
        let published = frames.0.lock().expect("frame lock");
        assert_eq!(published.len(), 1);
        let event: Value = serde_json::from_str(&published[0])?;
        assert_eq!(event["event"], "session_deleted");
        assert_eq!(event["session_id"], SESSION.to_string());
        Ok(())
    })
}
