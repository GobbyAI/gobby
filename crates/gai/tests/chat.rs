use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, header};
use gobby_ai::llm::chat::{ChatCompletion, ChatRequest, ChatService, chat_router};
use gobby_ai::llm::tool_lease::{ToolLease, ToolLeaseIssuer, with_tool_lease};
use gobby_ai::llm::{CapabilityUnavailable, GenerationError};
use gobby_core::admission::grant::{GrantBearer, RuntimeGrantCaller};
use gobby_core::grant::{
    AiCapability, EXPECTED_API_CONTRACT, FalkorCapability, GRANT_VERSION, GrantBundle,
    GrantCapabilities, GrantDeployment, GrantPrincipal, PostgresCapability, PrincipalKind,
    QdrantCapability, expected_schema_identity,
};
use gobby_core::route_family::BoxFut;
use gobby_runtime::managed::ManagedLaunch;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tokio::sync::Notify;
use tower_service::Service;
use uuid::Uuid;

const SESSION: &str = "09bee100-0000-4000-8000-000000000001";
const MACHINE: &str = "09bee100-0000-4000-8000-000000000002";
const PROJECT: &str = "09bee100-0000-4000-8000-000000000003";
const PROJECT_PATH: &str = "/synthetic/checkout";

fn admitted_caller() -> RuntimeGrantCaller {
    let principal = GrantPrincipal {
        kind: PrincipalKind::Interactive,
        machine_id: MACHINE.into(),
        project_id: PROJECT.into(),
        execution_id: None,
        session_id: Some(SESSION.into()),
        code_overlay_project_id: None,
    };
    let grant = GrantBundle {
        version: GRANT_VERSION,
        api_contract: EXPECTED_API_CONTRACT,
        config_revision: 1,
        deployment: GrantDeployment {
            token: "synthetic-deployment".into(),
            fencing_epoch: 1,
        },
        schema_identity: expected_schema_identity(),
        principal: principal.clone(),
        capabilities: GrantCapabilities {
            postgres: PostgresCapability::Unavailable {},
            falkordb: FalkorCapability::Unavailable {},
            qdrant: QdrantCapability::Unavailable {},
            embed: AiCapability::Unavailable {},
            text_generate: AiCapability::Unavailable {},
            tool_chat: AiCapability::Daemon {},
            audio_transcribe: AiCapability::Unavailable {},
            broker_operations: Vec::new(),
        },
        issued_at: 1,
        expires_at: 2,
        payload_checksum: String::new(),
        signature: String::new(),
    };
    RuntimeGrantCaller {
        principal,
        grant,
        bearer: GrantBearer::Operator {
            machine_id: Some(MACHINE.into()),
            user_id: None,
            key_id: None,
        },
    }
}

struct FixtureService {
    calls: Mutex<Vec<ChatRequest>>,
    outcome: Mutex<Option<Result<ChatCompletion, GenerationError>>>,
}

impl ChatService for FixtureService {
    fn complete(
        &self,
        caller: RuntimeGrantCaller,
        request: ChatRequest,
    ) -> BoxFut<'_, Result<ChatCompletion, GenerationError>> {
        assert_eq!(caller.principal.session_id.as_deref(), Some(SESSION));
        self.calls.lock().expect("recorded calls").push(request);
        let outcome = self
            .outcome
            .lock()
            .expect("scripted outcome")
            .take()
            .expect("the route calls the service once on admitted valid input");
        Box::pin(async move { outcome })
    }
}

async fn replay(
    source: &str,
    admitted: bool,
    messages: Option<Value>,
    outcome: Option<Result<ChatCompletion, GenerationError>>,
) -> Vec<ChatRequest> {
    let case: Value = serde_json::from_str(source).expect("recorded chat case");
    let service = Arc::new(FixtureService {
        calls: Mutex::new(Vec::new()),
        outcome: Mutex::new(outcome),
    });
    let mut payload = case["request"]["body"].clone();
    if payload["project_path"] == "@checkout@" {
        payload["project_path"] = json!(PROJECT_PATH);
    }
    if let Some(messages) = messages {
        payload["messages"] = messages;
    }
    let mut request = Request::post("/api/llm/chat/completions")
        .header(header::CONTENT_TYPE, "application/json")
        .header("x-gobby-session-id", SESSION)
        .body(Body::from(payload.to_string()))
        .expect("chat request");
    if admitted {
        request.extensions_mut().insert(admitted_caller());
    }
    let mut router = chat_router(service.clone());
    let response = router.call(request).await.expect("chat response");
    assert_eq!(
        u64::from(response.status().as_u16()),
        case["response"]["status"]
            .as_u64()
            .expect("recorded status"),
        "{}: HTTP status",
        case["name"],
    );
    let body = response.into_body().collect().await.expect("chat body");
    let actual: Value = serde_json::from_slice(&body.to_bytes()).expect("JSON chat response");
    assert_eq!(actual, case["response"]["body"], "{}: body", case["name"]);
    std::mem::take(&mut *service.calls.lock().expect("recorded chat calls"))
}

#[tokio::test]
async fn chat_completions_match_python() {
    let calls = replay(
        include_str!("../../../tests/contracts/v3/catalog_ai_chat_max_turns.json"),
        true,
        Some(json!([
            {"role": "system", "content": "First instruction."},
            {"role": "user", "content": "First question."},
            {"role": "assistant", "content": "Earlier answer."},
            {"role": "system", "content": "Second instruction."},
            {"role": "user", "content": "  "},
        ])),
        Some(Ok(ChatCompletion {
            text: String::new(),
            model: "synthetic-loop-model".into(),
            tool_use_count: 1,
            turns: 2,
            tools: [("gcode_search".into(), 1)].into(),
            adapter_style: "openai_compatible".into(),
            stop_reason: Some("max_turns".into()),
            usage: None,
            applied_reasoning_effort: None,
        })),
    )
    .await;
    let [call] = calls.as_slice() else {
        panic!("expected exactly one chat call");
    };
    assert_eq!(call.project_path, PathBuf::from(PROJECT_PATH));
    assert_eq!(
        call.prompt,
        "User:\nFirst question.\n\nAssistant:\nEarlier answer."
    );
    assert_eq!(
        call.system_prompt.as_deref(),
        Some("First instruction.\n\nSecond instruction."),
    );
    assert_eq!(call.profile, None);
    assert_eq!(call.provider.as_deref(), Some("endpoint:synthetic-loop"));
    assert_eq!(call.tool_policy.tools, ["search"]);
    assert!(!call.tool_policy.allow_mutation);
    assert_eq!(
        call.limits.as_ref().expect("request limits").max_turns,
        Some(2)
    );
}

#[tokio::test]
async fn missing_session_refuses_even_with_a_session_header() {
    let calls = replay(
        include_str!("../../../tests/contracts/v3/catalog_ai_chat_missing_session.json"),
        false,
        None,
        None,
    )
    .await;
    assert!(calls.is_empty());
}

#[tokio::test]
async fn invalid_request_id_matches_python() {
    let calls = replay(
        include_str!("../../../tests/contracts/v3/catalog_ai_chat_invalid_request_id.json"),
        true,
        None,
        None,
    )
    .await;
    assert!(calls.is_empty());
}

#[tokio::test]
async fn blank_messages_refuse_before_service_dispatch() {
    let calls = replay(
        include_str!("../../../tests/contracts/v3/catalog_ai_chat_missing_message_content.json"),
        true,
        None,
        None,
    )
    .await;
    assert!(calls.is_empty());
}

#[tokio::test]
async fn chat_errors_match_python() {
    let unavailable =
        include_str!("../../../tests/contracts/v3/catalog_ai_chat_error_mapping.json");
    let recorded: Value = serde_json::from_str(unavailable).expect("capability refusal recording");
    let reason = recorded["response"]["body"]["reason"]
        .as_str()
        .expect("capability refusal reason");
    let calls = replay(
        unavailable,
        true,
        None,
        Some(Err(GenerationError::Unavailable(CapabilityUnavailable {
            provider: None,
            model: None,
            reason: Some(reason.into()),
        }))),
    )
    .await;
    assert_eq!(calls.len(), 1);
}

#[tokio::test]
async fn adapter_failures_keep_private_diagnostics_out_of_the_response() {
    let calls = replay(
        include_str!("../../../tests/contracts/v3/catalog_ai_chat_provider_errors.json"),
        true,
        None,
        Some(Err(GenerationError::Failed(
            "synthetic private failure".into(),
        ))),
    )
    .await;
    assert_eq!(calls.len(), 1);
}

const EXECUTION: Uuid = Uuid::from_u128(0x09bee100_0000_4000_8000_000000000004);
const LEASE_TIME: Duration = Duration::from_secs(60);

#[derive(Debug, PartialEq, Eq)]
enum LeaseEvent {
    Issue(Uuid, PathBuf, Duration),
    Run,
    Revoke(Uuid),
}

#[derive(Default)]
struct LeaseFixture {
    events: Mutex<Vec<LeaseEvent>>,
    issue_entered: Notify,
    issue_release: Option<Notify>,
    revoked: Notify,
}

impl LeaseFixture {
    fn record(&self, event: LeaseEvent) {
        self.events.lock().expect("lease event log").push(event);
    }
}

impl ToolLeaseIssuer for LeaseFixture {
    fn issue(
        &self,
        session: Uuid,
        path: &std::path::Path,
        lifetime: Duration,
    ) -> BoxFut<'_, Result<ToolLease, GenerationError>> {
        self.record(LeaseEvent::Issue(session, path.to_owned(), lifetime));
        let authorized = path == std::path::Path::new(PROJECT_PATH);
        Box::pin(async move {
            self.issue_entered.notify_one();
            if let Some(release) = &self.issue_release {
                release.notified().await;
            }
            if !authorized {
                return Err(GenerationError::Rejected(
                    "authenticated session project path mismatch".into(),
                ));
            }
            let grant_path = PathBuf::from("/synthetic/private/grant.json");
            let env = [(
                "GOBBY_MANAGED_EXECUTION_BOOTSTRAP".into(),
                grant_path.display().to_string(),
            )]
            .into();
            Ok(ToolLease {
                execution_id: EXECUTION,
                project_path: PROJECT_PATH.into(),
                launch: ManagedLaunch { grant_path, env },
            })
        })
    }

    fn revoke(&self, execution: Uuid) -> BoxFut<'_, Result<(), GenerationError>> {
        Box::pin(async move {
            self.record(LeaseEvent::Revoke(execution));
            self.revoked.notify_one();
            Ok(())
        })
    }
}

#[tokio::test]
async fn managed_tool_credential_lifecycle() {
    let session = SESSION.parse().expect("fixture session");
    for outcome in [
        Ok("complete"),
        Err(GenerationError::Failed("adapter failed".into())),
    ] {
        let issuer = Arc::new(LeaseFixture::default());
        let running_issuer = issuer.clone();
        let returned = with_tool_lease(issuer.clone(), session, PROJECT_PATH.into(), LEASE_TIME, {
            let outcome = outcome.clone();
            move |lease| async move {
                assert_eq!(lease.project_path, PathBuf::from(PROJECT_PATH));
                assert_eq!(
                    lease.launch.env["GOBBY_MANAGED_EXECUTION_BOOTSTRAP"],
                    "/synthetic/private/grant.json",
                );
                running_issuer.record(LeaseEvent::Run);
                outcome
            }
        })
        .await;
        assert_eq!(returned, outcome);
        assert_eq!(
            *issuer.events.lock().expect("lease event log"),
            [
                LeaseEvent::Issue(session, PROJECT_PATH.into(), LEASE_TIME),
                LeaseEvent::Run,
                LeaseEvent::Revoke(EXECUTION),
            ],
        );
    }
}

#[tokio::test]
async fn managed_tool_credential_refuses_an_unregistered_operation_root() {
    let session = SESSION.parse().expect("fixture session");
    let issuer = Arc::new(LeaseFixture::default());
    let path = PathBuf::from("/synthetic/foreign-overlay");
    let returned: Result<(), GenerationError> = with_tool_lease(
        issuer.clone(),
        session,
        path.clone(),
        LEASE_TIME,
        |_| async {
            panic!("a refused lease must never enter the tool executor");
        },
    )
    .await;
    assert_eq!(
        returned,
        Err(GenerationError::Rejected(
            "authenticated session project path mismatch".into()
        )),
    );
    assert_eq!(
        *issuer.events.lock().expect("lease event log"),
        [LeaseEvent::Issue(session, path, LEASE_TIME)],
    );
}

#[tokio::test]
async fn cancelled_request_revokes_a_credential_issued_after_disconnect() {
    let session = SESSION.parse().expect("fixture session");
    let issuer = Arc::new(LeaseFixture {
        issue_release: Some(Notify::new()),
        ..LeaseFixture::default()
    });
    let running_issuer = issuer.clone();
    let mut task = tokio::spawn(with_tool_lease(
        issuer.clone(),
        session,
        PROJECT_PATH.into(),
        LEASE_TIME,
        move |_| async move {
            running_issuer.record(LeaseEvent::Run);
            Ok(())
        },
    ));
    tokio::time::timeout(Duration::from_secs(1), async {
        tokio::select! {
            () = issuer.issue_entered.notified() => {}
            result = &mut task => panic!("lease returned before issuance: {result:?}"),
        }
    })
    .await
    .expect("issuance began before cancellation");
    task.abort();
    assert!(
        task.await
            .expect_err("the caller disconnected")
            .is_cancelled()
    );
    issuer
        .issue_release
        .as_ref()
        .expect("issue gate")
        .notify_one();
    tokio::time::timeout(Duration::from_secs(1), issuer.revoked.notified())
        .await
        .expect("issuance completed and cleanup revoked the abandoned credential");
    assert_eq!(
        *issuer.events.lock().expect("lease event log"),
        [
            LeaseEvent::Issue(session, PROJECT_PATH.into(), LEASE_TIME),
            LeaseEvent::Revoke(EXECUTION),
        ],
    );
}
