use std::path::{Path, PathBuf};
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
                directory: Arc::new(tempfile::tempfile().expect("unused synthetic handle")),
                launch: ManagedLaunch { grant_path, env },
            })
        })
    }

    fn revoke(
        &self,
        execution: Uuid,
        _grant_path: &Path,
    ) -> BoxFut<'_, Result<(), GenerationError>> {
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
            move |lease, _| async move {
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
        |_, _| async {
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
        move |_, _| async move {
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

#[cfg(unix)]
#[tokio::test]
async fn managed_tool_launch_presents_a_live_scoped_grant_to_gcode() {
    use std::os::unix::fs::PermissionsExt;

    use gobby_ai::AiState;
    use gobby_ai::config::{AiConfigSnapshot, SecretSource};
    use gobby_ai::host::{
        AiHost, CommandError, CommandOutput, HostRequest, HostResponse, TransportError,
    };
    use gobby_ai::llm::chat::{ManagedChatRun, ManagedChatService, dispatch_native_chat};
    use gobby_ai::llm::tool_lease::ToolLeaseRuntime;
    use gobby_core::ai::generation::{ToolCall, ToolExecutor, ToolLoopLimits, ToolPolicy};
    use gobby_core::grant::presentation::signature_matches;
    use gobby_core::postgres::connect_readwrite_without_grant;
    use gobby_core::postgres_pool::{Pool, PoolSettings};
    use gobby_core::schema::{SchemaRunner, schema_identity};
    use gobby_runtime::config::ActiveState;
    use gobby_runtime::managed::{CredentialError, IssueRequest, ManagedCredentials, OwnerKind};
    use gobby_test_support::database::start_migrated_run_database;
    use gobby_test_support::hub_guard::{DbUrlError, check_test_hub, database_url_for_tests};

    struct EndpointFixture(Mutex<Vec<Value>>);

    impl AiHost for EndpointFixture {
        fn send(&self, request: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
            Box::pin(async move {
                assert_eq!(request.url, "http://127.0.0.1:9/v1/chat/completions");
                let mut requests = self.0.lock().expect("tool chat requests");
                requests.push(serde_json::from_slice(&request.body).expect("tool chat request"));
                let message = if requests.len() == 1 {
                    json!({"content": null, "tool_calls": [{
                        "id": "synthetic-call",
                        "function": {"name": "gcode_search", "arguments": "{\"args\":[\"symbol\"]}"}
                    }]})
                } else {
                    json!({"content":"The fixture was inspected."})
                };
                Ok(HostResponse {
                    status: axum::http::StatusCode::OK,
                    headers: Default::default(),
                    body: serde_json::to_vec(&json!({"choices": [{"message": message}]}))
                        .expect("encode synthetic provider completion")
                        .into(),
                })
            })
        }

        fn run(&self, _: &[&str], _: Duration) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
            panic!("the endpoint must use the scoped ToolRuntime")
        }

        fn which(&self, _: &str) -> Option<PathBuf> {
            None
        }

        fn jitter(&self, low: f64, _: f64) -> f64 {
            low
        }
    }

    struct NoSecrets;

    impl SecretSource for NoSecrets {
        fn open_sealed<'a>(
            &'a self,
            _: &'a str,
            _: &'a [u8],
        ) -> BoxFut<'a, Result<Vec<u8>, gobby_runtime::secrets::SecretError>> {
            panic!("the endpoint has no secret reference")
        }

        fn secret<'a>(
            &'a self,
            _: &'a str,
        ) -> BoxFut<'a, Result<Option<String>, gobby_runtime::secrets::SecretError>> {
            Box::pin(async { Ok(None) })
        }
    }

    let url = match database_url_for_tests() {
        Ok(url) => url,
        Err(DbUrlError::Unset) => {
            eprintln!("skipped: DATABASE_URL is not set");
            return;
        }
        Err(error) => panic!("{error}"),
    };
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
        .expect("isolated credential test hub");
    let identity = schema_identity();
    let database = start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut client = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )
    .expect("isolated migrated credential database");
    let pool = Arc::new(
        Pool::build(
            database.url(),
            PoolSettings {
                max_size: 4,
                application_name: "gobby-gdaemon-tool-chat-test".into(),
                acquire_timeout: Duration::from_secs(10),
            },
        )
        .expect("credential test pool"),
    );
    let (owner, machine, project, session) = (
        Uuid::new_v4(),
        MACHINE.parse::<Uuid>().expect("machine seed"),
        PROJECT.parse::<Uuid>().expect("project seed"),
        SESSION.parse::<Uuid>().expect("session seed"),
    );
    let workspace = tempfile::tempdir().expect("tool workspace");
    let workspace_path = workspace
        .path()
        .canonicalize()
        .expect("canonical workspace");
    let checkout = workspace_path.join("checkout");
    let foreign = workspace_path.join("unregistered");
    let bin = workspace_path.join("bin");
    for path in [&checkout, &foreign, &bin] {
        std::fs::create_dir(path).expect("tool fixture directory");
    }
    let gcode = bin.join("gcode");
    std::fs::write(
        &gcode,
        "#!/bin/sh\nset -eu\ntest \"$1\" = search\ntest -r \"$GOBBY_MANAGED_EXECUTION_BOOTSTRAP\"\ntest -z \"${DATABASE_URL-}\"\nprintf '%s\\n' \"$PWD\" \"$GOBBY_MANAGED_EXECUTION_ID\"\n",
    )
    .expect("write isolated tool executable");
    std::fs::set_permissions(&gcode, std::fs::Permissions::from_mode(0o700))
        .expect("make isolated tool executable");

    let root = checkout.to_str().expect("UTF-8 test checkout");
    pool.transaction(None, async |tx| {
        tx.execute(
            "INSERT INTO users (id, email, name, password_hash)
             VALUES ($1, 'tool-chat@example.test', 'tool chat', 'unused')",
            &[&owner],
        )
        .await?;
        tx.execute(
            "INSERT INTO machines (id, owner_user_id) VALUES ($1, $2)",
            &[&machine, &owner],
        )
        .await?;
        tx.execute(
            "INSERT INTO projects (id, name) VALUES ($1, 'tool chat')",
            &[&project],
        )
        .await?;
        tx.execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id)
             VALUES ($1, 'tool-chat-session', $2, 'test', $3)",
            &[&session, &machine, &project],
        )
        .await?;
        tx.execute(
            "INSERT INTO project_checkouts (machine_id, project_id, root_path) VALUES ($1, $2, $3)",
            &[&machine, &project, &root],
        )
        .await?;
        Ok::<_, gobby_core::postgres_pool::TransactionError>(())
    })
    .await
    .expect("seed the authenticated checkout");

    let runtime_root = workspace_path.join("runtime");
    let signing_secret = b"isolated deployment signing secret";
    let runtime = Arc::new(ToolLeaseRuntime {
        pool: pool.clone(),
        credentials: ManagedCredentials::new(
            pool.clone(),
            database.url().into(),
            machine,
            runtime_root,
        ),
        machine_id: machine,
        deployment: admitted_caller().grant.deployment,
        signing_secret: signing_secret.to_vec(),
        capability_key: b"isolated managed capability signing key".to_vec(),
    });
    let mismatched_execution = Uuid::new_v4();
    assert!(matches!(
        runtime
            .credentials
            .issue_tool_chat_for_project(
                IssueRequest {
                    managed_execution_id: mismatched_execution,
                    owner_kind: OwnerKind::ToolChat,
                    session_id: session,
                    agent_run_id: None,
                    expires_at: std::time::SystemTime::now() + LEASE_TIME,
                    requested_project_path: Some(root),
                },
                Uuid::new_v4(),
            )
            .await,
        Err(CredentialError::Authorization)
    ));
    let document = serde_json::from_value(json!({
            "desired_values": {},
            "active_values": {
                "ai.generation.endpoints.fixture.api_base": "http://127.0.0.1:9/v1",
                "ai.generation.endpoints.fixture.model": "synthetic-chat",
                "ai.generation.endpoints.fixture.protocol": "openai-compatible",
                "ai.generation.endpoints.fixture.tool_chat": true,
            },
            "desired_overrides": {},
            "pending_restart_keys": [],
            "failed_live_keys": {},
            "desired_bindings": {},
            "active_bindings": {},
    }))
    .expect("tool chat configuration document");
    let snapshot = AiConfigSnapshot::from_active(
        ActiveState {
            revision: 1,
            document,
        },
        "synthetic-chat",
    )
    .expect("configured tool chat endpoint");
    let (_, config) = tokio::sync::watch::channel(Some(Arc::new(snapshot)));
    let host = Arc::new(EndpointFixture(Mutex::new(Vec::new())));
    let state = AiState::new(config, Arc::new(NoSecrets), host.clone());
    let observed = Arc::new(Mutex::new(Vec::new()));
    let service = ManagedChatService::new(runtime, bin, ToolLoopLimits::default(), {
        let observed = observed.clone();
        let pool = pool.clone();
        move |run: ManagedChatRun| {
            let observed = observed.clone();
            let pool = pool.clone();
            let state = state.clone();
            async move {
                if run.request.prompt == "Replace the checkout before launching." {
                    let path = &run.lease.project_path;
                    for args in [
                        vec![
                            "symbol".to_owned(),
                            "--project".to_owned(),
                            path.display().to_string(),
                        ],
                        vec!["symbol".to_owned(), format!("--project={}", path.display())],
                    ] {
                        let error = run
                            .executor
                            .execute(&ToolCall {
                                id: "project-override".into(),
                                name: "gcode_search".into(),
                                arguments: json!({"args": args}),
                            })
                            .expect_err("the managed child must reject explicit project selectors");
                        assert_eq!(
                            error.message,
                            "gcode project overrides are unavailable in managed tool chat"
                        );
                    }
                    std::fs::rename(path, path.with_file_name("original-checkout"))
                        .expect("move admitted checkout");
                    std::fs::create_dir(path).expect("replace admitted checkout");
                    return run
                        .executor
                        .execute(&ToolCall {
                            id: "replaced-checkout".into(),
                            name: "gcode_search".into(),
                            arguments: json!({"args": ["symbol"]}),
                        })
                        .map_err(|error| GenerationError::Rejected(error.message))
                        .map(|_| panic!("a tool launched in the replacement checkout"));
                }
                let grant_path = run.lease.launch.grant_path.clone();
                let mut payload: Value = serde_json::from_slice(
                    &std::fs::read(&grant_path).expect("read private child grant"),
                )
                .expect("decode child grant");
                let token = payload
                    .as_object_mut()
                    .expect("bare grant")
                    .remove("managed_api_token");
                assert!(token.is_some_and(|token| token.is_string()));
                let grant: GrantBundle =
                    serde_json::from_value(payload).expect("typed child grant");
                assert!(signature_matches(&grant, signing_secret));
                assert_eq!(grant.principal.kind, PrincipalKind::ToolChat);
                assert_eq!(grant.principal.session_id.as_deref(), Some(SESSION));
                assert_eq!(grant.principal.project_id, PROJECT);
                let PostgresCapability::Direct {
                    credential_generation: 1,
                    role_name,
                    ..
                } = grant.capabilities.postgres
                else {
                    panic!("expected the first scoped PostgreSQL credential");
                };
                let live_role = pool
                    .transaction(None, async |tx| {
                        tx.query_one(
                            "SELECT rolcanlogin FROM pg_catalog.pg_roles WHERE rolname = $1",
                            &[&role_name],
                        )
                        .await
                    })
                    .await
                    .expect("read the issued child role");
                assert!(live_role.get::<_, bool>(0), "the issued role permits login");
                let execution = run.lease.execution_id;
                observed
                    .lock()
                    .expect("tool launch receipts")
                    .push((execution, grant_path, role_name));
                dispatch_native_chat(state, run, |_, _| {
                    panic!("fixture uses the native endpoint")
                })
                .await
            }
        }
    });
    let request_for = |path| ChatRequest {
        prompt: "Inspect the fixture.".into(),
        system_prompt: None,
        project_path: path,
        tool_policy: ToolPolicy {
            cli: "gcode".into(),
            tools: vec!["search".into()],
            allow_mutation: false,
        },
        caller: "synthetic-tester".into(),
        request_id: Uuid::new_v4(),
        profile: None,
        provider: Some("endpoint:fixture".into()),
        model: Some("synthetic-chat".into()),
        candidates: Vec::new(),
        limits: None,
        tool_timeout: None,
        reasoning_effort: None,
    };
    for path in [checkout.clone(), foreign] {
        let request = request_for(path);
        if request.project_path == checkout {
            let result = service.complete(admitted_caller(), request).await;
            let result = result
                .unwrap_or_else(|error| panic!("native endpoint did not complete: {error:?}"));
            assert_eq!(result.text, "The fixture was inspected.");
            assert_eq!(result.tools.get("gcode_search"), Some(&1));
        } else {
            let Err(error) = service.complete(admitted_caller(), request).await else {
                panic!("the unregistered checkout was admitted");
            };
            assert!(
                matches!(&error, GenerationError::Rejected(message)
                    if message == "managed execution access is not authorized"),
                "expected checkout authorization refusal, got {error:?}"
            );
        }
    }
    let receipts = std::mem::take(&mut *observed.lock().expect("tool launch receipts"));
    let [(execution, path, role)] = receipts.as_slice() else {
        panic!("expected a single dispatch for the registered checkout");
    };
    assert!(
        !path.exists(),
        "the child grant is removed after successful chat"
    );
    let requests = std::mem::take(&mut *host.0.lock().expect("tool chat requests"));
    let [first, second] = requests.as_slice() else {
        panic!("expected the initial turn and its tool result");
    };
    assert_eq!(first["tool_choice"], "auto");
    let expected = format!("{}\n{execution}", checkout.display());
    assert_eq!(
        second["messages"][3]["content"].as_str().map(str::trim),
        Some(expected.as_str())
    );
    let refused_role = format!("gobby_agent_{}_1", mismatched_execution.simple());
    let retired_role = pool
        .transaction(None, async |tx| {
            let unexpected = tx
                .query_opt(
                    "SELECT 1 FROM pg_catalog.pg_roles WHERE rolname = $1",
                    &[&refused_role],
                )
                .await?;
            assert!(
                unexpected.is_none(),
                "the mismatched project must never mint a role"
            );
            tx.query_opt(
                "SELECT rolcanlogin FROM pg_catalog.pg_roles WHERE rolname = $1",
                &[role],
            )
            .await
        })
        .await
        .expect("read managed role state");
    assert!(
        retired_role.is_none_or(|row| !row.get::<_, bool>(0)),
        "the completed chat role must no longer allow login"
    );
    let mut replaced = request_for(checkout);
    replaced.prompt = "Replace the checkout before launching.".into();
    assert!(matches!(
        service.complete(admitted_caller(), replaced).await,
        Err(GenerationError::Rejected(message)) if message == "tool working directory changed"
    ));
}

#[tokio::test]
async fn cancelled_request_waits_for_running_tool_cleanup_before_revoke() {
    let session = SESSION.parse().expect("fixture session");
    let issuer = Arc::new(LeaseFixture::default());
    let entered = Arc::new(Notify::new());
    let stopped = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let task = tokio::spawn(with_tool_lease(
        issuer.clone(),
        session,
        PROJECT_PATH.into(),
        LEASE_TIME,
        {
            let (entered, stopped, release) = (entered.clone(), stopped.clone(), release.clone());
            move |_, mut cancel| async move {
                entered.notify_one();
                cancel
                    .wait_for(|cancelled| *cancelled)
                    .await
                    .expect("worker receives cancellation");
                stopped.notify_one();
                release.notified().await;
                Ok(())
            }
        },
    ));
    tokio::time::timeout(Duration::from_secs(1), entered.notified())
        .await
        .expect("executor started");
    task.abort();
    assert!(task.await.expect_err("caller disconnected").is_cancelled());
    tokio::time::timeout(Duration::from_secs(1), stopped.notified())
        .await
        .expect("executor signaled");
    assert_eq!(
        *issuer.events.lock().expect("lease event log"),
        [LeaseEvent::Issue(session, PROJECT_PATH.into(), LEASE_TIME),]
    );
    release.notify_one();
    tokio::time::timeout(Duration::from_secs(1), issuer.revoked.notified())
        .await
        .expect("drained worker revoked");
    assert_eq!(
        *issuer.events.lock().expect("lease event log"),
        [
            LeaseEvent::Issue(session, PROJECT_PATH.into(), LEASE_TIME),
            LeaseEvent::Revoke(EXECUTION),
        ]
    );
}
