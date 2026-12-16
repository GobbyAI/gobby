use std::sync::{Arc, Mutex};

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header::CONTENT_TYPE};
use chrono::{DateTime, Utc};
use gobby_chat::session_create::{
    CreateError, PATH, Registration, RegistrationContext, SessionCreateHost, SessionCreateRoute,
};
use gobby_core::admission::{Admission, AgentClaims, Caller, Confinement, Refusal};
use gobby_core::route_family::BoxFut;
use gobby_sessions::model::SessionRow;
use serde_json::{Value, json};
use uuid::{Uuid, uuid};

const PROJECT: Uuid = uuid!("031db608-bdcd-5066-b1e0-af6e22e9a875");
const MACHINE: Uuid = uuid!("21000000-0000-4000-8000-000000000002");
const SESSION: Uuid = uuid!("21000000-0000-4000-8000-000000000003");
const POLICY: &str = "test-policy-hash";
const ROOT: &str = "/fixture/project";

#[derive(Default)]
struct Calls {
    cwd: Vec<Option<String>>,
    registrations: Vec<Registration>,
}

#[derive(Clone, Default)]
struct FixtureHost {
    calls: Arc<Mutex<Calls>>,
    register_error: Option<CreateError>,
}

impl SessionCreateHost for FixtureHost {
    fn resolve_project<'a>(
        &'a self,
        cwd: Option<&'a str>,
    ) -> BoxFut<'a, Result<String, CreateError>> {
        Box::pin(async move {
            self.calls.lock().unwrap().cwd.push(cwd.map(str::to_owned));
            match cwd {
                None | Some("" | ROOT) => Ok(PROJECT.to_string()),
                Some(path) => Err(CreateError::InvalidValue(format!(
                    "No .gobby/project.json found in {path} or parents. Run 'gobby init' to initialize a project."
                ))),
            }
        })
    }

    fn registration_context(
        &self,
        source: &str,
        model: Option<&str>,
    ) -> Result<RegistrationContext, CreateError> {
        Ok(RegistrationContext {
            machine_id: MACHINE,
            is_local: source == "codex" && model == Some("local-endpoint"),
            sandbox_policy_hash: POLICY.into(),
        })
    }

    fn register(&self, input: Registration) -> BoxFut<'_, Result<SessionRow, CreateError>> {
        Box::pin(async move {
            let mut calls = self.calls.lock().unwrap();
            calls.registrations.push(input);
            if let Some(error) = &self.register_error {
                return Err(error.clone());
            }
            Ok(row(calls.registrations.last().unwrap()))
        })
    }
}

#[tokio::test]
async fn recorded_creation_returns_the_durable_row() {
    let case: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/v3/sessions_http_web_chat.json"
    ))
    .unwrap();
    let host = FixtureHost::default();
    let route = SessionCreateRoute::new(Some(host.clone()));
    let (status, mut body) =
        request(&route, operator(), &case["request"]["body"].to_string()).await;
    assert_eq!(
        status.as_u16(),
        case["response"]["status"].as_u64().unwrap() as u16
    );
    assert_eq!(body["session"]["id"], json!(SESSION));
    assert_eq!(body["session"]["sandbox_policy_hash"], POLICY);
    body["session"]["id"] = json!("@uuid:1@");
    for pointer in case["mask"].as_array().unwrap() {
        *body
            .pointer_mut(
                pointer
                    .as_str()
                    .unwrap()
                    .strip_prefix("/response/body")
                    .unwrap(),
            )
            .unwrap() = json!("@mask@");
    }
    assert_eq!(body, case["response"]["body"]);
    let calls = host.calls.lock().unwrap();
    assert!(calls.cwd.is_empty());
    assert_eq!(calls.registrations, [registration("claude")]);
}

#[tokio::test]
async fn recorded_invalid_provider_creates_no_row() {
    let case: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/v3/sessions_http_web_chat_invalid_provider.json"
    ))
    .unwrap();
    let host = FixtureHost::default();
    let route = SessionCreateRoute::new(Some(host.clone()));
    let (status, body) = request(&route, operator(), &case["request"]["body"].to_string()).await;
    assert_eq!(
        status.as_u16(),
        case["response"]["status"].as_u64().unwrap() as u16
    );
    assert_eq!(body, case["response"]["body"]);
    assert_no_calls(&host);
}

#[tokio::test]
async fn defaults_and_canonical_registration_inputs_match_python() {
    let host = FixtureHost::default();
    let route = SessionCreateRoute::new(Some(host.clone()));
    let cases = [
        (json!({}), registration("claude")),
        (
            json!({"provider": null, "project_id": "", "cwd": ""}),
            registration("claude"),
        ),
        (
            json!({"provider": "", "cwd": ROOT, "model": "", "chat_mode": ""}),
            registration("claude"),
        ),
        (
            json!({"provider": "grok", "project_id": PROJECT}),
            registration("grok"),
        ),
        (
            json!({"provider": "droid", "project_id": PROJECT}),
            registration("droid"),
        ),
        (
            json!({"provider": "agy", "project_id": PROJECT}),
            registration("agy"),
        ),
        (
            json!({"provider": "codex", "project_id": PROJECT, "cwd": "/ignored", "model": "local-endpoint", "chat_mode": "bypass", "reasoning_effort": "high"}),
            Registration {
                model: Some("local-endpoint".into()),
                is_local: true,
                chat_mode: Some("bypass".into()),
                ..registration("codex")
            },
        ),
    ];
    for (input, expected) in cases {
        let (status, body) = request(&route, operator(), &input.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{input}");
        assert_eq!(body["session"]["source"], expected.source);
        assert_eq!(body["session"]["project_id"], json!(PROJECT));
        assert_eq!(body["session"]["reasoning_effort"], Value::Null);
        assert_eq!(
            host.calls.lock().unwrap().registrations.pop(),
            Some(expected)
        );
    }
    assert_eq!(
        host.calls.lock().unwrap().cwd,
        [None, Some(String::new()), Some(ROOT.into())]
    );
}

#[tokio::test]
async fn invalid_request_model_returns_422_without_registration() {
    let host = FixtureHost::default();
    let route = SessionCreateRoute::new(Some(host.clone()));
    for body in ["", "null", "[]", "42", "{"] {
        let (status, response) = request(&route, operator(), body).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body:?}");
        assert_eq!(response["detail"][0]["loc"][0], "body");
    }
    for field in [
        "provider",
        "project_id",
        "cwd",
        "model",
        "reasoning_effort",
        "chat_mode",
    ] {
        let body = json!({(field): 42}).to_string();
        let (status, response) = request(&route, operator(), &body).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{field}");
        assert_eq!(response["detail"][0]["loc"], json!(["body", field]));
        assert_eq!(response["detail"][0]["type"], "string_type");
    }
    assert_no_calls(&host);
}

#[tokio::test]
async fn recorded_caller_admission_controls_registration() {
    let scoped = Caller::BrowserConfined(Confinement {
        user_id: "fixture-user".into(),
        project_id: PROJECT.to_string(),
        session_id: None,
        run_id: Some("fixture-run".into()),
        expires_at: 100,
    });
    let selector = Admission::Rejected(Refusal {
        message: "Session selection requires a credential bound to that session".into(),
        ..Refusal::new(
            StatusCode::FORBIDDEN,
            Some("session_requires_bound_credential"),
        )
    });
    let cases = [
        (
            "local_operator",
            operator(),
            include_str!(
                "../../../tests/contracts/v3/sessions_http_admission_post_sessions_web_chat_local_operator.json"
            ),
        ),
        (
            "api_key",
            api_key(),
            include_str!(
                "../../../tests/contracts/v3/sessions_http_admission_post_sessions_web_chat_api_key.json"
            ),
        ),
        (
            "cookie",
            Admission::Admitted(Caller::Browser {
                user_id: "fixture-user".into(),
            }),
            include_str!(
                "../../../tests/contracts/v3/sessions_http_admission_post_sessions_web_chat_cookie.json"
            ),
        ),
        (
            "managed_cookie",
            Admission::Admitted(scoped),
            include_str!(
                "../../../tests/contracts/v3/sessions_http_admission_post_sessions_web_chat_managed_cookie.json"
            ),
        ),
        (
            "api_key_selector",
            selector.clone(),
            include_str!(
                "../../../tests/contracts/v3/sessions_http_admission_post_sessions_web_chat_api_key_selector.json"
            ),
        ),
        (
            "break_glass_selector",
            selector.clone(),
            include_str!(
                "../../../tests/contracts/v3/sessions_http_admission_post_sessions_web_chat_break_glass_selector.json"
            ),
        ),
        (
            "machine_key_selector",
            selector,
            include_str!(
                "../../../tests/contracts/v3/sessions_http_admission_post_sessions_web_chat_machine_key_selector.json"
            ),
        ),
        (
            "agent_token",
            agent("runner"),
            include_str!(
                "../../../tests/contracts/v3/sessions_http_admission_post_sessions_web_chat_agent_token.json"
            ),
        ),
        (
            "own_session_token",
            agent("session"),
            include_str!(
                "../../../tests/contracts/v3/sessions_http_admission_post_sessions_web_chat_own_session_token.json"
            ),
        ),
        (
            "none",
            Admission::Unauthenticated,
            include_str!(
                "../../../tests/contracts/v3/sessions_http_admission_post_sessions_web_chat_none.json"
            ),
        ),
    ];
    for (label, admission, capture) in cases {
        let case: Value = serde_json::from_str(capture).unwrap();
        let host = FixtureHost::default();
        let route = SessionCreateRoute::new(Some(host.clone()));
        let (status, body) = request(&route, admission, &case["request"]["body"].to_string()).await;
        assert_eq!(
            status.as_u16(),
            case["response"]["status"].as_u64().unwrap() as u16,
            "{label}"
        );
        if status == StatusCode::OK {
            assert_eq!(
                body["session"]["project_id"],
                case["request"]["body"]["project_id"]
            );
            assert_eq!(host.calls.lock().unwrap().registrations.len(), 1, "{label}");
        } else {
            assert_eq!(body, case["response"]["body"], "{label}");
            assert_no_calls(&host);
        }
    }
}

#[tokio::test]
async fn host_errors_keep_the_python_status_and_detail() {
    let unavailable = SessionCreateRoute::<FixtureHost>::new(None);
    let (status, body) = request(&unavailable, operator(), r#"{"provider":"synthetic"}"#).await;
    assert_eq!(
        (status, body),
        (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"detail":"Session manager not available"})
        )
    );

    let host = FixtureHost::default();
    let route = SessionCreateRoute::new(Some(host.clone()));
    let (status, body) = request(&route, operator(), r#"{"cwd":"/unknown"}"#).await;
    assert_eq!(
        (status, body),
        (
            StatusCode::BAD_REQUEST,
            json!({"detail":"No .gobby/project.json found in /unknown or parents. Run 'gobby init' to initialize a project."})
        )
    );
    assert_eq!(host.calls.lock().unwrap().cwd, [Some("/unknown".into())]);
    assert!(host.calls.lock().unwrap().registrations.is_empty());

    for (failure, status, detail) in [
        (
            CreateError::InvalidValue("Invalid registration value".into()),
            StatusCode::BAD_REQUEST,
            "Invalid registration value",
        ),
        (
            CreateError::MachineNotRegistered("Enroll the local machine".into()),
            StatusCode::CONFLICT,
            "Enroll the local machine",
        ),
        (
            CreateError::Internal,
            StatusCode::INTERNAL_SERVER_ERROR,
            "Internal server error",
        ),
    ] {
        let host = FixtureHost {
            register_error: Some(failure),
            ..FixtureHost::default()
        };
        let route = SessionCreateRoute::new(Some(host.clone()));
        let (actual, body) = request(&route, operator(), "{}").await;
        assert_eq!((actual, body), (status, json!({"detail": detail})));
        assert_eq!(
            host.calls.lock().unwrap().registrations,
            [registration("claude")]
        );
    }
}

async fn request(
    route: &SessionCreateRoute<FixtureHost>,
    admission: Admission,
    body: &str,
) -> (StatusCode, Value) {
    let request = Request::post(PATH)
        .header(CONTENT_TYPE, "application/json")
        .extension(admission)
        .body(Body::from(body.to_owned()))
        .unwrap();
    let response = route.serve(request).await;
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 65_536).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

fn operator() -> Admission {
    Admission::Admitted(Caller::BreakGlass)
}

fn api_key() -> Admission {
    Admission::Admitted(Caller::ApiKey {
        user_id: "fixture-user".into(),
        machine_id: Uuid::from_u128(4).to_string(),
        key_id: "fixture-key".into(),
    })
}

fn agent(kind: &str) -> Admission {
    Admission::Admitted(Caller::Agent(AgentClaims {
        kind: kind.into(),
        session_id: SESSION.to_string(),
        project_id: PROJECT.to_string(),
        machine_id: MACHINE.to_string(),
        agent_run_id: None,
        managed_execution_id: None,
        iat: 0,
        exp: 100,
    }))
}

fn assert_no_calls(host: &FixtureHost) {
    let calls = host.calls.lock().unwrap();
    assert!(calls.cwd.is_empty());
    assert!(calls.registrations.is_empty());
}

fn registration(source: &'static str) -> Registration {
    Registration {
        project_id: PROJECT.to_string(),
        machine_id: MACHINE,
        source,
        model: None,
        is_local: false,
        chat_mode: None,
        sandbox_enabled: false,
        sandbox_policy_hash: POLICY.into(),
    }
}

fn row(input: &Registration) -> SessionRow {
    let now = DateTime::<Utc>::UNIX_EPOCH;
    SessionRow {
        id: SESSION,
        external_id: "web-chat-fixture-external-id".into(),
        machine_id: input.machine_id,
        source: input.source.into(),
        project_id: Uuid::parse_str(&input.project_id).unwrap(),
        status: Some("active".into()),
        transcript_path: None,
        summary_path: None,
        summary_markdown: None,
        handoff_markdown: None,
        summary_source_context_hash: None,
        summary_generation_mode: None,
        summary_generated_at: None,
        git_branch: None,
        parent_session_id: None,
        transcript_processed: None,
        transcript_processing_failure_count: 0,
        transcript_processing_last_error_code: None,
        transcript_processing_last_error: None,
        transcript_processing_last_failed_at: None,
        reasoning_effort: None,
        agent_depth: None,
        spawned_by_agent_id: None,
        workflow_name: None,
        agent_run_id: None,
        context_injected: None,
        original_prompt: None,
        usage_input_tokens: None,
        usage_output_tokens: None,
        usage_cache_creation_tokens: None,
        usage_cache_read_tokens: None,
        context_window: None,
        context_used_tokens: None,
        context_usage_ratio: None,
        context_usage_source: None,
        context_usage_confidence: None,
        context_usage_updated_at: None,
        last_prompt_input_tokens: None,
        last_prompt_uncached_input_tokens: None,
        last_prompt_cache_read_tokens: None,
        last_prompt_cache_creation_tokens: None,
        last_completion_output_tokens: None,
        terminal_context: None,
        seq_num: Some(1),
        model: input.model.clone(),
        is_local: input.is_local,
        had_edits: None,
        chat_mode: Some(input.chat_mode.clone().unwrap_or_else(|| "plan".into())),
        message_count: Some(0),
        turn_count: Some(0),
        tool_call_count: Some(0),
        last_assistant_content: None,
        approved_tools_json: None,
        session_type: "web_chat".into(),
        sandbox_enabled: Some(input.sandbox_enabled),
        sandbox_policy_hash: Some(input.sandbox_policy_hash.clone()),
        created_at: now,
        updated_at: now,
        last_activity: now,
        workspace_path: None,
        workspace_generation: 0,
        startup_claim_generation: 0,
        startup_claim_owner: None,
        startup_claim_state: "idle".into(),
        status_line: None,
        project_name: Some("sessions_http_web_chat".into()),
    }
}
