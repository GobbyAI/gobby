use super::{
    AiHost, Arc, BoxFut, Bytes, CONTENT_TYPE, CommandError, CommandOutput, Duration, HeaderMap,
    HostRequest, HostResponse, Map, PathBuf, StatusCode, TransportError, Value, decision_state,
    json, mpsc,
};
use axum::http::Method;

const BASE: &str = "http://systemone.test";
const MODEL: &str = "synthetic-decision-model";
const HEADER: &str = "typesafe-danger-zone-long-context";
const REQUEST_BYTES: usize = 1027;

struct SystemOneFixture {
    input_tokens: u32,
    requests: mpsc::UnboundedSender<HostRequest>,
}

impl AiHost for SystemOneFixture {
    fn send(&self, request: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        Box::pin(async move {
            self.requests.send(request).expect("capture SystemOne POST");
            let reply = json!({
                "model": MODEL,
                "answers": {"ready": {"type": "noul", "noul": 0.75}},
                "usage": {"input_tokens": self.input_tokens},
            });
            Ok(HostResponse {
                status: StatusCode::OK,
                headers: HeaderMap::new(),
                body: Bytes::from(reply.to_string()),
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
    let mut settings: Map<String, Value> = serde_json::from_value(json!({
        "ai.decisions.api_base": BASE,
        "ai.decisions.wire_api": "systemone",
        "ai.decisions.model": MODEL,
        "ai.decisions.max_input_tokens": 256,

        "ai.decisions.max_request_bytes": REQUEST_BYTES,
        "ai.decisions.timeout_seconds": 2,
    }))
    .expect("synthetic SystemOne settings");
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
        Arc::new(SystemOneFixture {
            input_tokens,
            requests: sender,
        }),
    );
    let result = gobby_ai::decisions::evaluate_tool(
        &ai,
        &json!({"fixture": "synthetic"}),
        &[("ready".into(), question())],
    )
    .await;
    (result, requests)
}

fn assert_post(mut requests: mpsc::UnboundedReceiver<HostRequest>, expected_header: Option<&str>) {
    let request = requests.try_recv().expect("one in-memory SystemOne POST");
    assert_eq!(request.method, Method::POST);
    assert_eq!(request.url, format!("{BASE}/v1/systemone"));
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
        serde_json::from_slice::<Value>(&request.body).expect("SystemOne JSON request"),
        json!({"model": MODEL, "state": {"fixture": "synthetic"}, "questions": {"ready": question()}})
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
