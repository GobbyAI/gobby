use super::{
    AiHost, BoxFut, Bytes, CONTENT_TYPE, CommandError, CommandOutput, Duration, HeaderMap,
    HostRequest, HostResponse, PathBuf, StatusCode, TransportError, Value, decision_state, json,
    mpsc,
};
use axum::http::Method;
use std::sync::Arc;

const BASE: &str = "http://127.0.0.1:19700/client/v4/accounts/synthetic";
const CHOICE: &str = include_str!("../../../../tests/ai/fixtures/workers_ai_choice_response.json");
const NOUL: &str = include_str!("../../../../tests/ai/fixtures/workers_ai_noul_response.json");
const SCORE: &str = include_str!("../../../../tests/ai/fixtures/workers_ai_score_response.json");

struct WorkersFixture {
    response: Bytes,
    requests: mpsc::UnboundedSender<HostRequest>,
}

impl AiHost for WorkersFixture {
    fn send(&self, request: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        Box::pin(async move {
            self.requests.send(request).expect("capture synthetic POST");
            Ok(HostResponse {
                status: StatusCode::OK,
                headers: HeaderMap::new(),
                body: self.response.clone(),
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

fn recording(raw: &str) -> Value {
    serde_json::from_str(raw).expect("synthetic Workers recording")
}

fn choice_question() -> (String, Value) {
    (
        "triage".into(),
        json!({"type": "choice", "instructions": "Triage the item.", "criteria": {
            "keep": "Keep the item.", "drop": "Drop the item."
        }}),
    )
}

async fn evaluate(
    model: &str,
    reply: Value,
    questions: &[(String, Value)],
) -> (Value, mpsc::UnboundedReceiver<HostRequest>) {
    let (sender, requests) = mpsc::unbounded_channel();
    let host = WorkersFixture {
        response: Bytes::from(serde_json::to_vec(&reply).expect("encode synthetic response")),
        requests: sender,
    };
    let config = serde_json::from_value(json!({
        "ai.decisions.api_base": BASE,
        "ai.decisions.wire_api": "workers-ai",
        "ai.decisions.model": model,
        "ai.decisions.timeout_seconds": 2,
    }))
    .expect("ordinary Workers settings");
    let ai = decision_state(config, Arc::new(host));
    let result =
        gobby_ai::decisions::evaluate_tool(&ai, &json!({"fixture": "synthetic"}), questions).await;
    (result, requests)
}

fn assert_post(mut requests: mpsc::UnboundedReceiver<HostRequest>, model: &str, questions: Value) {
    let request = requests.try_recv().expect("one synthetic Workers POST");
    assert_eq!(request.method, Method::POST);
    assert_eq!(request.url, format!("{BASE}/ai/run/@cf/cloudflare/{model}"));
    assert_eq!(request.headers[CONTENT_TYPE], "application/json");
    let body: Value = serde_json::from_slice(&request.body).expect("JSON request body");
    assert_eq!(
        body,
        json!({"model": model, "state": {"fixture": "synthetic"}, "questions": questions})
    );
    assert!(
        requests.try_recv().is_err(),
        "one POST serves the endpoint group"
    );
}

#[tokio::test]
async fn workers_posts_choice_noul_and_score_in_one_request() {
    let mut reply = recording(CHOICE);
    reply["result"]["answers"]["carry"] = recording(NOUL)["result"]["answers"]["carry"].clone();
    reply["result"]["answers"]["naming"] = recording(SCORE)["result"]["answers"]["naming"].clone();
    let levels = json!(["misleading", "vague", "clear", "clear and specific"]);
    let inputs = [
        choice_question(),
        (
            "carry".into(),
            json!({"type": "noul", "instructions": "Assess carry."}),
        ),
        (
            "naming".into(),
            json!({"type": "score", "instructions": "Assess naming.", "levels": levels}),
        ),
    ];
    let (result, requests) = evaluate("clef", reply, &inputs).await;
    assert_eq!(result["success"].as_bool(), Some(true));
    assert_eq!(result["answers"]["triage"]["answer"]["choice"], "keep");
    assert_eq!(
        result["answers"]["carry"]["answer"]["probability"],
        json!(0.91)
    );
    assert_eq!(result["answers"]["naming"]["answer"]["score"], json!(1.95));
    for (name, _) in &inputs {
        assert_eq!(result["answers"][name]["response_model"], "clef");
        assert!(result["answers"][name]["backend_identity"].is_null());
    }
    assert_post(
        requests,
        "clef",
        json!({
            "triage": inputs[0].1,
            "carry": inputs[1].1,
            "naming": {"type": "score", "instructions": "Assess naming.", "criteria": levels},
        }),
    );
}

#[tokio::test]
async fn workers_clef_flash_uses_its_configured_path() {
    let mut reply = recording(CHOICE);
    reply["result"]["model"] = json!("clef-flash");
    let inputs = [choice_question()];
    let (result, requests) = evaluate("clef-flash", reply, &inputs).await;
    assert_eq!(result["answers"]["triage"]["response_model"], "clef-flash");
    assert_post(requests, "clef-flash", json!({"triage": inputs[0].1}));
}

#[tokio::test]
async fn workers_refuses_an_unsuccessful_envelope_with_a_valid_result() {
    let mut reply = recording(CHOICE);
    reply["success"] = json!(false);
    let inputs = [choice_question()];
    let (result, requests) = evaluate("clef", reply, &inputs).await;
    assert_eq!(result["reason"], "parse_error");
    assert_post(requests, "clef", json!({"triage": inputs[0].1}));
}

#[tokio::test]
async fn workers_refuses_a_successful_envelope_without_an_object_result() {
    let inputs = [choice_question()];
    let reply = json!({"success": true, "result": [], "errors": [], "messages": []});
    let (result, requests) = evaluate("clef", reply, &inputs).await;
    assert_eq!(result["reason"], "parse_error");
    assert_post(requests, "clef", json!({"triage": inputs[0].1}));
}

#[tokio::test]
async fn workers_default_endpoint_refuses_box_before_transport() {
    let inputs = [(
        "logo".into(),
        json!({"type": "box", "instructions": "Find the logo."}),
    )];
    let (result, mut requests) = evaluate("clef", recording(CHOICE), &inputs).await;
    assert_eq!(result["reason"], "unconfigured");
    assert_eq!(result["detail"], "no decisions endpoint serves box");
    assert!(requests.try_recv().is_err());
}
