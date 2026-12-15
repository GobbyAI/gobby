use super::{
    AiHost, Arc, BoxFut, Bytes, CONTENT_TYPE, CommandError, CommandOutput, Duration, HeaderMap,
    HostRequest, HostResponse, Map, PathBuf, StatusCode, TransportError, Value, decision_state,
    json, mpsc,
};
use axum::http::Method;

const BASE: &str = "http://decisions.test";
const MODEL: &str = "synthetic-decision-model";
const HEADER: &str = "typesafe-danger-zone-long-context";
const REQUEST_BYTES: usize = 1027;

struct DecisionFixture {
    reply: Bytes,
    requests: mpsc::UnboundedSender<HostRequest>,
}

impl AiHost for DecisionFixture {
    fn send(&self, request: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        Box::pin(async move {
            self.requests.send(request).expect("capture decision POST");
            Ok(HostResponse {
                status: StatusCode::OK,
                headers: HeaderMap::new(),
                body: self.reply.clone(),
            })
        })
    }

    fn run(&self, _: &[&str], _: Duration) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
        Box::pin(async { panic!("decision routing must not start a process") })
    }

    fn which(&self, _: &str) -> Option<PathBuf> {
        None
    }

    fn jitter(&self, low: f64, _: f64) -> f64 {
        low
    }
}

fn question() -> Value {
    json!({"type": "noul", "instructions": "Check readiness."})
}

async fn evaluate(
    opt_in: bool,
    explicit_ceiling: Option<u32>,
    input_tokens: u32,
) -> (Value, mpsc::UnboundedReceiver<HostRequest>) {
    evaluate_decision(
        "systemone",
        opt_in,
        explicit_ceiling,
        input_tokens,
        question(),
        json!({"type": "noul", "noul": 0.75}),
    )
    .await
}

async fn evaluate_decision(
    wire: &str,
    opt_in: bool,
    explicit_ceiling: Option<u32>,
    input_tokens: u32,
    question: Value,
    answer: Value,
) -> (Value, mpsc::UnboundedReceiver<HostRequest>) {
    let mut settings: Map<String, Value> = serde_json::from_value(json!({
        "ai.decisions.api_base": BASE,
        "ai.decisions.wire_api": wire,
        "ai.decisions.model": MODEL,
        "ai.decisions.max_input_tokens": 256,

        "ai.decisions.max_request_bytes": REQUEST_BYTES,
        "ai.decisions.timeout_seconds": 2,
    }))
    .expect("synthetic decision settings");
    if opt_in {
        settings.insert("ai.decisions.long_context".into(), json!(true));
    }
    if let Some(ceiling) = explicit_ceiling {
        settings.insert(
            "ai.decisions.backend_max_state_tokens".into(),
            json!(ceiling),
        );
    }
    let (sender, requests) = mpsc::unbounded_channel();
    let ai = decision_state(
        settings,
        Arc::new(DecisionFixture {
            reply: Bytes::from(
                json!({"model": MODEL, "answers": {"ready": answer}, "usage": {"input_tokens": input_tokens}})
                    .to_string(),
            ),
            requests: sender,
        }),
    );
    let result = gobby_ai::decisions::evaluate_tool(
        &ai,
        &json!({"fixture": "synthetic"}),
        &[("ready".into(), question)],
    )
    .await;
    (result, requests)
}

fn assert_post(requests: mpsc::UnboundedReceiver<HostRequest>, expected_header: Option<&str>) {
    assert_request(
        requests,
        "/v1/systemone",
        expected_header,
        json!({"model": MODEL, "state": {"fixture": "synthetic"}, "questions": {"ready": question()}}),
    );
}

fn assert_request(
    mut requests: mpsc::UnboundedReceiver<HostRequest>,
    path: &str,
    expected_header: Option<&str>,
    expected_body: Value,
) {
    let request = requests.try_recv().expect("one in-memory decision POST");
    assert_eq!(request.method, Method::POST);
    assert_eq!(request.url, format!("{BASE}{path}"));
    assert_eq!(request.headers[CONTENT_TYPE], "application/json");
    assert_eq!(
        request
            .headers
            .get(HEADER)
            .map(|value| value.to_str().unwrap()),
        expected_header
    );
    assert!(request.body.len() <= REQUEST_BYTES);
    assert_eq!(
        serde_json::from_slice::<Value>(&request.body).expect("decision JSON request"),
        expected_body
    );
    assert_eq!(request.timeouts.connect, Duration::from_secs(2));
    assert_eq!(request.timeouts.read, Duration::from_secs(2));
    assert!(requests.try_recv().is_err(), "one POST for one decision");
}

#[tokio::test]
async fn systemone_long_context_sends_header_and_accepts_normal_limit() {
    let (result, requests) = evaluate(true, None, 65_535).await;
    assert_eq!(result["success"], true);
    assert_eq!(result["answers"]["ready"]["answer"]["probability"], 0.75);
    assert_post(requests, Some("true"));
}

#[tokio::test]
async fn systemone_without_opt_in_truncates_at_normal_limit_without_header() {
    let (result, requests) = evaluate(false, None, 65_535).await;
    assert_eq!(result["reason"], "truncated");
    assert_post(requests, None);
}

#[tokio::test]
async fn systemone_long_context_truncates_at_opted_in_limit() {
    let (result, requests) = evaluate(true, None, 262_143).await;
    assert_eq!(result["reason"], "truncated");
    assert_post(requests, Some("true"));
}

#[tokio::test]
async fn systemone_long_context_explicit_lower_limit_takes_precedence() {
    let (result, requests) = evaluate(true, Some(32_768), 32_767).await;
    assert_eq!(result["reason"], "truncated");
    assert_post(requests, Some("true"));
}

fn openrouter_question() -> Value {
    json!({"type": "choice", "instructions": "Check readiness.", "criteria": {
        "ready": "Continue.", "blocked": "Wait."
    }})
}

async fn evaluate_openrouter(
    opt_in: bool,
    explicit_ceiling: Option<u32>,
    input_tokens: u32,
) -> (Value, mpsc::UnboundedReceiver<HostRequest>) {
    evaluate_decision(
        "openrouter-decisions",
        opt_in,
        explicit_ceiling,
        input_tokens,
        openrouter_question(),
        json!({"type": "choice", "choice": "ready", "probabilities": {"ready": 0.75, "blocked": 0.25}, "confidence": 0.75}),
    )
    .await
}

fn assert_openrouter_post(
    requests: mpsc::UnboundedReceiver<HostRequest>,
    expected_header: Option<&str>,
) {
    assert_request(
        requests,
        "/alpha/decisions",
        expected_header,
        json!({
            "model": MODEL,
            "state": {"fixture": "synthetic"},
            "questions": {"ready": openrouter_question()},
            "provider": {"zdr": true, "data_collection": "deny"}
        }),
    );
}

#[tokio::test]
async fn openrouter_long_context_sends_header_and_accepts_below_opted_in_limit() {
    let (result, requests) = evaluate_openrouter(true, None, 262_142).await;
    assert_eq!(result["success"], true);
    assert_eq!(result["answers"]["ready"]["answer"]["choice"], "ready");
    assert_openrouter_post(requests, Some("true"));
}

#[tokio::test]
async fn openrouter_without_opt_in_truncates_at_normal_limit_without_header() {
    let (result, requests) = evaluate_openrouter(false, None, 63_999).await;
    assert_eq!(result["reason"], "truncated");
    assert_openrouter_post(requests, None);
}

#[tokio::test]
async fn openrouter_long_context_truncates_at_opted_in_limit() {
    let (result, requests) = evaluate_openrouter(true, None, 262_143).await;
    assert_eq!(result["reason"], "truncated");
    assert_openrouter_post(requests, Some("true"));
}

#[tokio::test]
async fn openrouter_long_context_explicit_lower_limit_takes_precedence() {
    let (result, requests) = evaluate_openrouter(true, Some(32_768), 32_767).await;
    assert_eq!(result["reason"], "truncated");
    assert_openrouter_post(requests, Some("true"));
}
