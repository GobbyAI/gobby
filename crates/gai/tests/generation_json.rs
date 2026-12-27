use std::future::{pending, poll_fn};
use std::path::PathBuf;
use std::pin::pin;
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

use axum::http::{HeaderMap, Method, StatusCode};
use gobby_ai::AiState;
use gobby_ai::config::{AiConfigSnapshot, SecretSource};
use gobby_ai::host::{
    AiHost, CommandError, CommandOutput, HostRequest, HostResponse, TransportError,
};
use gobby_ai::llm::generation::{JsonExhaustionKind, JsonGenerationOutcome, JsonReplyKind};
use gobby_ai::llm::{GenerationError, TextGenerationRequest, TextGenerationService};
use gobby_core::route_family::BoxFut;
use gobby_runtime::config::ActiveState;
use gobby_runtime::secrets::SecretError;
use serde_json::{Map, Value, json};
use tokio::sync::watch;
use tokio::time::Instant;

#[derive(Clone, Copy)]
enum Reply {
    Content(&'static str),
    Delayed(Duration, &'static str),
    TransportFailure,
    Pending,
}

struct JsonHost {
    replies: Vec<Reply>,
    requests: Mutex<Vec<HostRequest>>,
}

impl AiHost for JsonHost {
    fn send(&self, request: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        let reply = {
            let mut requests = self.requests.lock().expect("requests");
            let reply = self.replies[requests.len()];
            requests.push(request);
            reply
        };
        Box::pin(async move {
            let content = match reply {
                Reply::Content(content) => content,
                Reply::Delayed(delay, content) => {
                    tokio::time::sleep(delay).await;
                    content
                }
                Reply::TransportFailure => {
                    return Err(TransportError::Connect("synthetic connect failure".into()));
                }
                Reply::Pending => return pending().await,
            };
            Ok(HostResponse {
                status: StatusCode::OK,
                headers: HeaderMap::new(),
                body: json!({"choices": [{"message": {"content": content}}]})
                    .to_string()
                    .into(),
            })
        })
    }

    fn run(&self, _: &[&str], _: Duration) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
        panic!("the fixture must never run a subprocess")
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
    ) -> BoxFut<'a, Result<Vec<u8>, SecretError>> {
        panic!("the keyless fixture has no sealed value")
    }

    fn secret<'a>(&'a self, _: &'a str) -> BoxFut<'a, Result<Option<String>, SecretError>> {
        Box::pin(async { Ok(None) })
    }
}

fn fixture(reply: Reply) -> (TextGenerationService, Arc<JsonHost>) {
    fixture_with_replies(vec![reply])
}

fn fixture_with_replies(replies: Vec<Reply>) -> (TextGenerationService, Arc<JsonHost>) {
    let document = serde_json::from_value(json!({
        "active_values": {
            "ai.generation.endpoints.synthetic-json.api_base": "http://127.0.0.1:9000/v1",
            "ai.generation.endpoints.synthetic-json.model": "synthetic-json-model",
            "ai.generation.endpoints.synthetic-json.protocol": "openai-compatible",
            "ai.generation.endpoints.synthetic-fallback.api_base": "http://127.0.0.1:9001/v1",
            "ai.generation.endpoints.synthetic-fallback.model": "synthetic-fallback-model",
            "ai.generation.endpoints.synthetic-fallback.protocol": "openai-compatible",
        },
        "active_bindings": {},
        "desired_values": {},
        "desired_bindings": {},
        "desired_overrides": {},
        "pending_restart_keys": [],
        "failed_live_keys": {},
    }))
    .expect("active state document");
    let config = AiConfigSnapshot::from_active(
        ActiveState {
            revision: 1,
            document,
        },
        "structured-generation-fixture",
    )
    .expect("keyless endpoint configuration");
    let (_, config) = watch::channel(Some(Arc::new(config)));
    let host = Arc::new(JsonHost {
        replies,
        requests: Mutex::new(Vec::new()),
    });
    let state = AiState::new(config, Arc::new(NoSecrets), host.clone());
    (TextGenerationService::new(state), host)
}

fn request() -> TextGenerationRequest {
    TextGenerationRequest {
        prompt: "Return the synthetic record.".into(),
        provider: Some("endpoint:synthetic-json".into()),
        model: Some("synthetic-json-model".into()),
        max_tokens: Some(80),
        total_timeout_seconds: Some(1.0),
        ..TextGenerationRequest::default()
    }
}

fn fallback_request() -> TextGenerationRequest {
    TextGenerationRequest {
        provider: None,
        model: None,
        candidates: vec![
            json!("endpoint:synthetic-json/synthetic-json-model"),
            json!("endpoint:synthetic-fallback/synthetic-fallback-model"),
        ],
        ..request()
    }
}

#[tokio::test]
async fn json_outcome_returns_the_first_valid_non_object_kind_without_fallback() {
    for (reply, kind) in [
        (r#"["synthetic item"]"#, JsonReplyKind::Array),
        (r#""synthetic string""#, JsonReplyKind::String),
        ("false", JsonReplyKind::Boolean),
        ("18446744073709551616", JsonReplyKind::Integer),
        ("1e2", JsonReplyKind::Float),
        ("null", JsonReplyKind::Null),
    ] {
        let (service, host) = fixture_with_replies(vec![
            Reply::Content(reply),
            Reply::Content(r#"{"fallback":true}"#),
        ]);
        let result = service
            .generate_json_outcome(fallback_request())
            .await
            .expect("valid JSON outcome");
        assert_eq!(result, JsonGenerationOutcome::NonObject(kind));
        let requests = host.requests.lock().expect("requests");
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].url, "http://127.0.0.1:9000/v1/chat/completions");
    }
}

#[tokio::test]
async fn json_outcome_falls_back_after_malformed_json() {
    let (service, host) = fixture_with_replies(vec![
        Reply::Content("{invalid"),
        Reply::Content(r#"{"fallback":true}"#),
    ]);
    let result = service
        .generate_json_outcome(fallback_request())
        .await
        .expect("valid fallback object");
    assert_eq!(
        result,
        JsonGenerationOutcome::Object(Map::from_iter([("fallback".into(), json!(true))]))
    );
    let requests = host.requests.lock().expect("requests");
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].url, "http://127.0.0.1:9001/v1/chat/completions");
}

#[tokio::test]
async fn json_outcome_classifies_a_direct_malformed_reply() {
    let (service, _) = fixture(Reply::Content("{invalid"));
    let result = service.generate_json_outcome(request()).await;
    assert_eq!(
        result,
        Ok(JsonGenerationOutcome::Exhausted(
            JsonExhaustionKind::Malformed
        ))
    );
}

#[tokio::test]
async fn json_outcome_classifies_a_direct_non_actionable_reply() {
    for text in [
        "I’m ready to extract named entities from content you provide.",
        "The content section contains only instructions about choosing an approach.",
    ] {
        let (service, _) = fixture(Reply::Content(text));
        let result = service.generate_json_outcome(request()).await;
        assert_eq!(
            result,
            Ok(JsonGenerationOutcome::Exhausted(
                JsonExhaustionKind::NonActionable
            )),
        );
    }
}

#[tokio::test]
async fn json_outcome_classifies_a_direct_transport_failure() {
    let (service, _) = fixture(Reply::TransportFailure);
    let result = service.generate_json_outcome(request()).await;
    assert_eq!(
        result,
        Ok(JsonGenerationOutcome::Exhausted(
            JsonExhaustionKind::Retryable
        ))
    );
}

#[tokio::test]
async fn json_outcome_preserves_aggregate_semantics_for_exhausted_candidates() {
    let non_actionable = Reply::Content("I understand. There are only technical instructions.");
    let malformed = Reply::Content("{invalid");
    for replies in [
        [non_actionable, malformed],
        [malformed, non_actionable],
        [Reply::TransportFailure, non_actionable],
        [non_actionable, Reply::TransportFailure],
        [malformed, malformed],
    ] {
        let (service, host) = fixture_with_replies(replies.to_vec());
        let result = service.generate_json_outcome(fallback_request()).await;
        assert_eq!(
            result,
            Ok(JsonGenerationOutcome::Exhausted(
                JsonExhaustionKind::Aggregate
            ))
        );
        assert_eq!(host.requests.lock().expect("requests").len(), 2);
    }
}

#[tokio::test]
async fn json_outcome_preserves_all_unavailable_and_all_reasoning_rejected() {
    let (service, host) = fixture_with_replies(Vec::new());
    let unavailable = TextGenerationRequest {
        candidates: vec![
            json!("endpoint:absent-one/a"),
            json!("endpoint:absent-two/b"),
        ],
        ..fallback_request()
    };
    let rejected = TextGenerationRequest {
        reasoning_effort: Some("-invalid".into()),
        ..fallback_request()
    };
    let unavailable = service.generate_json_outcome(unavailable).await;
    let rejected = service.generate_json_outcome(rejected).await;
    assert!(
        matches!(unavailable, Err(GenerationError::Unavailable(_))),
        "{unavailable:?}"
    );
    assert!(
        matches!(rejected, Err(GenerationError::ReasoningRejected(_))),
        "{rejected:?}"
    );
    assert!(host.requests.lock().expect("requests").is_empty());
}

#[tokio::test]
async fn configured_json_generation_preserves_the_legacy_aggregate_error() {
    let (service, _) =
        fixture_with_replies(vec![Reply::Content("{invalid"), Reply::TransportFailure]);
    let result = service.generate_json(fallback_request()).await;
    assert_eq!(
        result,
        Err(GenerationError::Failed(
            "No text generation candidate succeeded".into()
        ))
    );
}

#[tokio::test]
async fn configured_json_generation_still_falls_back_after_a_non_object() {
    let (service, host) = fixture_with_replies(vec![
        Reply::Content("[]"),
        Reply::Content(r#"{"fallback":true}"#),
    ]);
    let result = service
        .generate_json(fallback_request())
        .await
        .expect("object fallback still succeeds");
    assert_eq!(result["fallback"], true);
    assert_eq!(host.requests.lock().expect("requests").len(), 2);
}

#[tokio::test(start_paused = true)]
async fn configured_json_generation_returns_typed_object() {
    let (service, host) = fixture(Reply::Content(r#"{"ready":true,"count":2}"#));
    let result = service.generate_json(request()).await.expect("JSON object");
    assert_eq!(Value::Object(result), json!({"ready": true, "count": 2}));
    let requests = host.requests.lock().expect("requests");
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, Method::POST);
    assert_eq!(requests[0].url, "http://127.0.0.1:9000/v1/chat/completions");
    let payload: Map<String, Value> =
        serde_json::from_slice(&requests[0].body).expect("JSON request");
    assert_eq!(payload["model"], "synthetic-json-model");
    assert_eq!(payload["response_format"], json!({"type": "json_object"}));
    assert_eq!(payload["max_tokens"], 80);
}

#[tokio::test(start_paused = true)]
async fn configured_json_generation_rejects_non_object() {
    let (service, host) = fixture(Reply::Content("[true, 2]"));
    let result = service.generate_json(request()).await;
    assert!(
        matches!(result, Err(GenerationError::Failed(_))),
        "{result:?}"
    );
    assert_eq!(host.requests.lock().expect("requests").len(), 1);
}

#[tokio::test(start_paused = true)]
async fn configured_json_generation_obeys_total_deadline() {
    let (service, host) = fixture(Reply::Pending);
    let start = Instant::now();
    let result = tokio::time::timeout(Duration::from_secs(2), service.generate_json(request()))
        .await
        .expect("total deadline must beat the outer test watchdog");
    assert!(
        matches!(&result, Err(GenerationError::Failed(reason)) if reason.contains("exceeded total timeout")),
        "{result:?}"
    );
    assert!(start.elapsed() >= Duration::from_secs(1));
    assert_eq!(host.requests.lock().expect("requests").len(), 1);
}

#[tokio::test(start_paused = true)]
async fn result_ready_after_the_candidate_limit_is_refused_and_charged() {
    let reply = Reply::Delayed(Duration::from_secs(2), r#"{"block":true}"#);
    let (service, host) = fixture_with_replies(vec![reply; 8]);
    let request = TextGenerationRequest {
        candidate_timeout_seconds: Some(1.0),
        total_timeout_seconds: None,
        ..request()
    };
    for _ in 0..8 {
        let mut call = pin!(service.generate_json_before(
            request.clone(),
            Instant::now() + Duration::from_secs(20),
            Duration::from_secs(8),
        ));
        assert!(
            poll_fn(|cx| Poll::Ready(call.as_mut().poll(cx)))
                .await
                .is_pending()
        );
        tokio::time::advance(Duration::from_secs(3)).await;
        let result = call.await;
        assert!(
            matches!(result, Err(GenerationError::Failed(reason)) if reason.contains("timed out after 1s"))
        );
    }
    let result = service.generate_json(request).await;
    assert!(
        matches!(result, Err(GenerationError::Failed(reason)) if reason.contains("circuit open"))
    );
    assert_eq!(host.requests.lock().expect("requests").len(), 8);
}

#[tokio::test]
async fn http_json_can_answer_with_less_than_a_cli_cleanup_budget_remaining() {
    let (service, host) = fixture(Reply::Content(r#"{"block":true}"#));
    let result = service
        .generate_json_before(
            request(),
            Instant::now() + Duration::from_secs(1),
            Duration::from_secs(8),
        )
        .await
        .expect("HTTP generation can use the remaining deadline");
    assert_eq!(result.get("block"), Some(&Value::Bool(true)));
    assert_eq!(host.requests.lock().unwrap().len(), 1);
}

fn needs_actions(object: &Map<String, Value>) -> Result<(), String> {
    if object.contains_key("actions") {
        Ok(())
    } else {
        Err("'actions' is a required property".into())
    }
}

#[tokio::test]
async fn checked_json_falls_back_after_a_refused_object() {
    let (service, host) = fixture_with_replies(vec![
        Reply::Content(r#"{"summary":"no actions"}"#),
        Reply::Content(r#"{"actions":[]}"#),
    ]);
    let result = service
        .generate_json_checked(fallback_request(), needs_actions)
        .await
        .expect("a candidate answers");
    assert_eq!(result.get("actions"), Some(&json!([])));
    assert_eq!(host.requests.lock().expect("requests").len(), 2);
}

#[tokio::test]
async fn checked_json_fails_when_every_object_is_refused() {
    let (service, host) = fixture_with_replies(vec![Reply::Content("{}"), Reply::Content("{}")]);
    let error = service
        .generate_json_checked(fallback_request(), needs_actions)
        .await
        .expect_err("no candidate passes the check");
    assert_eq!(
        error,
        GenerationError::Failed("No text generation candidate succeeded".into())
    );
    assert_eq!(host.requests.lock().expect("requests").len(), 2);
}

#[tokio::test]
async fn checked_json_names_the_reason_when_the_only_candidate_is_refused() {
    let (service, _) = fixture(Reply::Content("{}"));
    let error = service
        .generate_json_checked(request(), needs_actions)
        .await
        .expect_err("the object is refused");
    assert_eq!(
        error,
        GenerationError::Failed(
            "JSON generation output failed schema validation: 'actions' is a required property"
                .into()
        )
    );
}

#[tokio::test]
async fn checked_json_cuts_a_long_refusal_reason_at_500_characters() {
    let (service, _) = fixture(Reply::Content("{}"));
    let error = service
        .generate_json_checked(request(), |_| Err("é".repeat(501)))
        .await
        .expect_err("the object is refused");
    let expected = format!(
        "JSON generation output failed schema validation: {}",
        "é".repeat(500)
    );
    assert_eq!(error, GenerationError::Failed(expected));
}

#[tokio::test]
async fn checked_json_accepts_the_first_passing_object() {
    let (service, host) = fixture_with_replies(vec![Reply::Content(r#"{"actions":[]}"#)]);
    let result = service
        .generate_json_checked(fallback_request(), needs_actions)
        .await
        .expect("the first candidate passes the check");
    assert_eq!(result.get("actions"), Some(&json!([])));
    assert_eq!(host.requests.lock().expect("requests").len(), 1);
}

#[tokio::test]
async fn checked_json_cancels_admitted_model_without_trying_a_fallback() {
    let (generation, host) = fixture_with_replies(vec![
        Reply::Pending,
        Reply::Content(r#"{"actions":[{"type":"keep"}]}"#),
    ]);
    let (cancel, cancelled) = watch::channel(false);
    let result = generation.generate_json_checked_with_cancellation(
        fallback_request(),
        cancelled,
        needs_actions,
    );
    tokio::pin!(result);

    let admit = async {
        while host.requests.lock().expect("requests").is_empty() {
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(Duration::from_secs(2), async {
        tokio::select! {
            _ = admit => {},
            outcome = &mut result => panic!("generation finished before admission: {outcome:?}"),
        }
    })
    .await
    .expect("fake model should be admitted");
    cancel.send_replace(true);
    let error = tokio::time::timeout(Duration::from_secs(2), result)
        .await
        .expect("cancellation should finish the fake model attempt")
        .expect_err("cancelled generation should refuse");
    assert_eq!(
        error,
        GenerationError::Failed("Text generation cancelled".into())
    );
    assert_eq!(host.requests.lock().expect("requests").len(), 1);
}

#[tokio::test(start_paused = true)]
async fn json_outcome_preserves_the_total_deadline_error() {
    let (service, host) = fixture(Reply::Pending);
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        service.generate_json_outcome(request()),
    )
    .await
    .expect("total deadline must beat the outer test watchdog");
    assert_eq!(
        result,
        Err(GenerationError::Failed(
            "Text generation exceeded total timeout (1s)".into()
        ))
    );
    assert_eq!(host.requests.lock().expect("requests").len(), 1);
}
