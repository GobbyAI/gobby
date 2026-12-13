use axum::Router;
use axum::http::StatusCode;
use serde_json::Value;

mod fixture;
pub use fixture::*;
pub mod projection;

pub fn recorded_case(raw: &str) -> (String, StatusCode, Value) {
    let case: Value = serde_json::from_str(raw).expect("recorded graph case");
    let request = &case["request"];
    let query: String = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(
            request["query"]
                .as_object()
                .expect("recorded query")
                .iter()
                .map(|(key, value)| (key, value.as_str().expect("query string"))),
        )
        .finish();
    let path = request["path"].as_str().expect("recorded path");
    let status = case["response"]["status"]
        .as_u64()
        .expect("recorded status");
    (
        format!("{path}?{query}"),
        StatusCode::from_u16(u16::try_from(status).expect("HTTP status width"))
            .expect("recorded HTTP status"),
        case["response"]["body"].clone(),
    )
}

pub async fn answer(router: &mut Router, uri: &str) -> (StatusCode, Value) {
    answer_request(router, admitted_get(uri)).await
}
