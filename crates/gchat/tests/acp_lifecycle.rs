use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header::CONTENT_TYPE};
use gobby_chat::acp_lifecycle::{
    AcpLifecycleHost, AcpLifecycleRoute, AcpSession, CLOSE_PATH, DELETE_PATH, DeleteOutcome,
    LifecycleError, Operation, WorkspacePaths,
};
use gobby_core::admission::{Admission, AgentClaims, Caller, Confinement, Refusal};
use gobby_core::route_family::BoxFut;
use serde_json::{Value, json};

const ID: &str = "21000000-0000-4000-8000-000000000003";
const PROJECT: &str = "031db608-bdcd-5066-b1e0-af6e22e9a875";
const SOURCE: &str = "fixture-provider";
const EXTERNAL: &str = "provider-session-34";
const SAVED_PATH: &str = "/saved/checkout";
const POLICY: &str = "saved-policy";

#[derive(Clone, Debug, PartialEq, Eq)]
enum Call {
    Lookup(String),
    Provider(String),
    Workspace(String, PathBuf),
    Sandbox(bool, Option<String>),
    Rpc(Operation, String, PathBuf, i32),
    Expire(String),
    Delete(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Block {
    Provider,
    OutsideWorkspace,
    Sandbox,
    NewGeneration,
    Capability,
    RpcFailure,
}

#[derive(Clone)]
struct Fixture {
    row: Option<AcpSession>,
    outcome: Result<DeleteOutcome, LifecycleError>,
    block: Option<Block>,
    calls: Arc<Mutex<Vec<Call>>>,
}

impl Fixture {
    fn acp(id: &str) -> Self {
        Self {
            row: Some(session(id, "web_chat")),
            outcome: Ok(DeleteOutcome::Deleted),
            block: None,
            calls: Arc::default(),
        }
    }

    fn log(&self, call: Call) {
        self.calls.lock().unwrap().push(call);
    }
}

impl AcpLifecycleHost for Fixture {
    fn lookup<'a>(&'a self, id: &'a str) -> BoxFut<'a, Result<Option<AcpSession>, LifecycleError>> {
        Box::pin(async move {
            let mut calls = self.calls.lock().unwrap();
            let was_loaded = calls.contains(&Call::Lookup(id.into()));
            calls.push(Call::Lookup(id.into()));
            let mut row = self.row.clone().filter(|row| row.id == id);
            if was_loaded
                && self.block == Some(Block::NewGeneration)
                && let Some(row) = &mut row
            {
                row.workspace_generation += 1;
            }
            Ok(row)
        })
    }

    fn is_acp_provider(&self, source: &str) -> bool {
        source == SOURCE
    }

    fn check_provider(&self, source: &str) -> Result<(), LifecycleError> {
        self.log(Call::Provider(source.into()));
        if self.block == Some(Block::Provider) {
            return Err(LifecycleError::ProviderUnavailable(source.into()));
        }
        Ok(())
    }

    fn workspace_paths<'a>(
        &'a self,
        project_id: &'a str,
        workspace: &'a Path,
    ) -> BoxFut<'a, Result<WorkspacePaths, LifecycleError>> {
        Box::pin(async move {
            self.log(Call::Workspace(project_id.into(), workspace.into()));
            let real_path = if self.block == Some(Block::OutsideWorkspace) {
                "/registered/worktree-neighbor/checkout"
            } else {
                "/registered/worktree/checkout"
            };
            Ok(WorkspacePaths {
                workspace: real_path.into(),
                registered_roots: vec!["/registered/root".into(), "/registered/worktree".into()],
            })
        })
    }

    fn check_sandbox_policy(&self, row: &AcpSession) -> Result<(), LifecycleError> {
        self.log(Call::Sandbox(
            row.sandbox_enabled,
            row.sandbox_policy_hash.clone(),
        ));
        if self.block == Some(Block::Sandbox) {
            return Err(LifecycleError::WorkspaceIdentity(
                "sandbox policy changed".into(),
            ));
        }
        Ok(())
    }

    fn invoke<'a>(
        &'a self,
        operation: Operation,
        row: &'a AcpSession,
    ) -> BoxFut<'a, Result<Option<Value>, LifecycleError>> {
        Box::pin(async move {
            if self.block == Some(Block::Capability) {
                return Err(LifecycleError::CapabilityUnsupported);
            }
            self.log(Call::Rpc(
                operation,
                row.external_id.clone(),
                row.workspace_path.clone().unwrap(),
                row.workspace_generation,
            ));
            if self.block == Some(Block::RpcFailure) {
                return Err(LifecycleError::Internal);
            }
            Ok(None)
        })
    }

    fn expire<'a>(
        &'a self,
        session: &'a AcpSession,
    ) -> BoxFut<'a, Result<Option<AcpSession>, LifecycleError>> {
        Box::pin(async move {
            self.log(Call::Expire(session.id.clone()));
            Ok(self.row.clone().map(|mut row| {
                row.wire.insert("status".into(), json!("expired"));
                row
            }))
        })
    }

    fn delete<'a>(
        &'a self,
        session: &'a AcpSession,
    ) -> BoxFut<'a, Result<DeleteOutcome, LifecycleError>> {
        Box::pin(async move {
            self.log(Call::Delete(session.id.clone()));
            self.outcome.clone()
        })
    }
}

#[tokio::test]
async fn recorded_not_acp_and_unknown_targets_have_no_side_effects() {
    for (capture, exists) in [
        (
            include_str!("../../../tests/contracts/v3/sessions_http_acp_close_not_acp.json"),
            true,
        ),
        (
            include_str!("../../../tests/contracts/v3/sessions_http_acp_close_unknown.json"),
            false,
        ),
        (
            include_str!("../../../tests/contracts/v3/sessions_http_acp_delete_not_acp.json"),
            true,
        ),
        (
            include_str!("../../../tests/contracts/v3/sessions_http_acp_delete_unknown.json"),
            false,
        ),
    ] {
        let case: Value = serde_json::from_str(capture).unwrap();
        let path = case["request"]["path"].as_str().unwrap();
        let id = path.split('/').nth(3).unwrap();
        let host = Fixture {
            row: exists.then(|| session(id, "terminal")),
            ..Fixture::acp(id)
        };
        let route = AcpLifecycleRoute::new(Some(host.clone()));
        let (status, media, body) = request(&route, operator(), path).await;
        assert_eq!(json!(status.as_u16()), case["response"]["status"], "{path}");
        assert_eq!(json!(media), case["response"]["headers"]["content-type"]);
        assert_eq!(body, case["response"]["body"], "{path}");
        assert_eq!(*host.calls.lock().unwrap(), [Call::Lookup(id.into())]);
    }
}

#[tokio::test]
async fn both_routes_preserve_the_recorded_post_admission_matrix() {
    macro_rules! cases {
        ($action:literal; $($kind:literal => $admission:expr),+ $(,)?) => {
            [$(($admission, include_str!(concat!(
                "../../../tests/contracts/v3/sessions_http_admission_post_sessions_session_id_acp_",
                $action, "_", $kind, ".json"
            )))),+]
        };
    }
    macro_rules! route_cases {
        ($action:literal) => {
            cases!($action;
                "local_operator" => operator(),
                "api_key" => api_key(),
                "cookie" => Admission::Admitted(Caller::Browser { user_id: "fixture-user".into() }),
                "managed_cookie" => confined(),
                "api_key_selector" => selector(),
                "machine_key_selector" => selector(),
                "break_glass_selector" => selector(),
                "agent_token" => agent("runner"),
                "own_session_token" => agent("session"),
                "none" => Admission::Unauthenticated,
            )
        };
    }
    for (admission, capture) in route_cases!("close")
        .into_iter()
        .chain(route_cases!("delete"))
    {
        let case: Value = serde_json::from_str(capture).unwrap();
        let path = case["request"]["path"].as_str().unwrap();
        let id = path.split('/').nth(3).unwrap();
        let host = Fixture {
            row: Some(session(id, "terminal")),
            ..Fixture::acp(id)
        };
        let route = AcpLifecycleRoute::new(Some(host.clone()));
        let (status, _, body) = request(&route, admission, path).await;
        assert_eq!(
            json!(status.as_u16()),
            case["response"]["status"],
            "{}",
            case["name"]
        );
        assert_eq!(body, case["response"]["body"]);
        let calls = host.calls.lock().unwrap();
        if status == StatusCode::BAD_REQUEST {
            assert_eq!(*calls, [Call::Lookup(id.into())]);
        } else {
            assert!(calls.is_empty());
        }
    }
}

#[tokio::test]
async fn close_passes_the_saved_identity_then_expires_once() {
    let host = Fixture::acp(ID);
    let route = AcpLifecycleRoute::new(Some(host.clone()));
    let (status, _, body) = request(&route, operator(), &path(CLOSE_PATH)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({"session": {"id": ID, "external_id": EXTERNAL, "status": "expired"}})
    );
    let mut expected = checked_calls(Operation::Close);
    expected.push(Call::Expire(ID.into()));
    assert_eq!(*host.calls.lock().unwrap(), expected);
}

#[tokio::test]
async fn delete_returns_the_saved_snapshot_with_the_delete_disposition() {
    let host = Fixture::acp(ID);
    let route = AcpLifecycleRoute::new(Some(host.clone()));
    let (status, _, body) = request(&route, operator(), &path(DELETE_PATH)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({"session": {"id": ID, "external_id": EXTERNAL, "status": "active"}, "disposition": "deleted"})
    );
    let mut expected = checked_calls(Operation::Delete);
    expected.push(Call::Delete(ID.into()));
    assert_eq!(*host.calls.lock().unwrap(), expected);
}

#[tokio::test]
async fn delete_uses_the_atomic_outcome_from_the_host() {
    let expired = json!({"id":ID,"external_id":EXTERNAL,"status":"expired"});
    for (outcome, expected_status, expected_response) in [
        (
            Ok(DeleteOutcome::Expired(expired.as_object().unwrap().clone())),
            StatusCode::OK,
            json!({"session":expired,"disposition":"expired"}),
        ),
        (
            Ok(DeleteOutcome::Missing),
            StatusCode::NOT_FOUND,
            json!({"detail":ID}),
        ),
        (
            Err(LifecycleError::Internal),
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"detail":"Internal server error"}),
        ),
    ] {
        let host = Fixture {
            outcome,
            ..Fixture::acp(ID)
        };
        let route = AcpLifecycleRoute::new(Some(host.clone()));
        let (status, _, body) = request(&route, operator(), &path(DELETE_PATH)).await;
        assert_eq!((status, body), (expected_status, expected_response));
        let mut expected = checked_calls(Operation::Delete);
        expected.push(Call::Delete(ID.into()));
        assert_eq!(*host.calls.lock().unwrap(), expected);
    }
}

#[tokio::test]
async fn unavailable_provider_and_workspace_refusals_precede_the_rpc() {
    let no_host = AcpLifecycleRoute::<Fixture>::new(None);
    let (status, _, body) = request(&no_host, operator(), &path(CLOSE_PATH)).await;
    assert_eq!(
        (status, body),
        (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"detail":"Session manager not available"})
        )
    );

    for (block, expected_status, call_count) in [
        (Block::Provider, StatusCode::SERVICE_UNAVAILABLE, 2),
        (Block::OutsideWorkspace, StatusCode::CONFLICT, 3),
        (Block::Sandbox, StatusCode::CONFLICT, 4),
        (Block::NewGeneration, StatusCode::CONFLICT, 5),
    ] {
        let host = Fixture {
            block: Some(block),
            ..Fixture::acp(ID)
        };
        let route = AcpLifecycleRoute::new(Some(host.clone()));
        let (status, _, body) = request(&route, operator(), &path(CLOSE_PATH)).await;
        assert_eq!(status, expected_status, "{body}");
        assert_eq!(
            *host.calls.lock().unwrap(),
            &checked_calls(Operation::Close)[..call_count]
        );
    }
}

#[tokio::test]
async fn unsupported_capability_and_rpc_failure_leave_the_row_alone() {
    for (block, expected_status, expected_detail, call_count) in [
        (Block::Capability, StatusCode::CONFLICT, "session/delete", 5),
        (
            Block::RpcFailure,
            StatusCode::INTERNAL_SERVER_ERROR,
            "Internal server error",
            6,
        ),
    ] {
        let host = Fixture {
            block: Some(block),
            ..Fixture::acp(ID)
        };
        let route = AcpLifecycleRoute::new(Some(host.clone()));
        let (status, _, body) = request(&route, operator(), &path(DELETE_PATH)).await;
        assert_eq!(status, expected_status, "{body}");
        assert!(body["detail"].as_str().unwrap().contains(expected_detail));
        assert_eq!(
            *host.calls.lock().unwrap(),
            &checked_calls(Operation::Delete)[..call_count]
        );
    }
}

fn session(id: &str, session_type: &str) -> AcpSession {
    AcpSession {
        id: id.into(),
        project_id: PROJECT.into(),
        source: SOURCE.into(),
        session_type: session_type.into(),
        external_id: EXTERNAL.into(),
        workspace_path: Some(SAVED_PATH.into()),
        workspace_generation: 7,
        sandbox_enabled: true,
        sandbox_policy_hash: Some(POLICY.into()),
        wire: json!({"id":id,"external_id":EXTERNAL,"status":"active"})
            .as_object()
            .unwrap()
            .clone(),
    }
}

fn checked_calls(operation: Operation) -> Vec<Call> {
    vec![
        Call::Lookup(ID.into()),
        Call::Provider(SOURCE.into()),
        Call::Workspace(PROJECT.into(), SAVED_PATH.into()),
        Call::Sandbox(true, Some(POLICY.into())),
        Call::Lookup(ID.into()),
        Call::Rpc(operation, EXTERNAL.into(), SAVED_PATH.into(), 7),
    ]
}

fn path(template: &str) -> String {
    template.replace("{session_id}", ID)
}

async fn request(
    route: &AcpLifecycleRoute<Fixture>,
    admission: Admission,
    path: &str,
) -> (StatusCode, Option<String>, Value) {
    let mut segments = path.trim_start_matches('/').split('/');
    assert_eq!(segments.next(), Some("api"));
    assert_eq!(segments.next(), Some("sessions"));
    let id = segments.next().unwrap();
    assert_eq!(segments.next(), Some("acp"));
    let operation = match segments.next() {
        Some("close") => Operation::Close,
        Some("delete") => Operation::Delete,
        other => panic!("unexpected action {other:?}"),
    };
    assert_eq!(segments.next(), None);
    let request = Request::post(path)
        .extension(admission)
        .body(Body::empty())
        .unwrap();
    let response = route.serve(request, id, operation).await;
    let status = response.status();
    let media = response
        .headers()
        .get(CONTENT_TYPE)
        .map(|value| value.to_str().unwrap().to_owned());
    let bytes = to_bytes(response.into_body(), 65_536).await.unwrap();
    (status, media, serde_json::from_slice(&bytes).unwrap())
}

fn operator() -> Admission {
    Admission::Admitted(Caller::BreakGlass)
}

fn api_key() -> Admission {
    Admission::Admitted(Caller::ApiKey {
        user_id: "fixture-user".into(),
        machine_id: "fixture-machine".into(),
        key_id: "fixture-key".into(),
    })
}

fn confined() -> Admission {
    Admission::Admitted(Caller::BrowserConfined(Confinement {
        user_id: "fixture-user".into(),
        project_id: PROJECT.into(),
        session_id: Some(ID.into()),
        run_id: Some("fixture-run".into()),
        expires_at: 100,
    }))
}

fn selector() -> Admission {
    Admission::Rejected(Refusal {
        message: "Session selection requires a credential bound to that session".into(),
        ..Refusal::new(
            StatusCode::FORBIDDEN,
            Some("session_requires_bound_credential"),
        )
    })
}

fn agent(kind: &str) -> Admission {
    Admission::Admitted(Caller::Agent(AgentClaims {
        kind: kind.into(),
        session_id: ID.into(),
        project_id: PROJECT.into(),
        machine_id: "fixture-machine".into(),
        agent_run_id: None,
        managed_execution_id: None,
        iat: 0,
        exp: 100,
    }))
}
