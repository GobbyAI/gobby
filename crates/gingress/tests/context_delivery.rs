use gobby_ingress::adapters::{
    context_delivery::minimum_additional_context_limit,
    context_limits::{additional_context_limit, inline_context_budget},
    degradation::{ContextEffect, ContextError, ContextPiece, page_context},
};
use serde_json::{Value, json};

mod support;

fn piece(value: &Value) -> ContextPiece {
    ContextPiece {
        part: value[0].as_str().unwrap().into(),
        body: value[1].as_str().unwrap().into(),
        number: value[2].as_u64().unwrap() as usize,
        total: value[3].as_u64().unwrap() as usize,
    }
}

#[test]
fn context_delivery_matches_python() {
    let fixture = support::fixture();
    for case in fixture["context"].as_array().expect("context vectors") {
        let fresh: Vec<(String, String)> = serde_json::from_value(case["fresh"].clone()).unwrap();
        let pending = case["pending"]
            .as_array()
            .map(|rows| rows.iter().map(piece).collect());
        let mut effects = Vec::new();
        let result = page_context(
            &fresh,
            pending,
            case["limit"].as_u64().unwrap() as usize,
            |effect| {
                effects.push(match effect {
                    ContextEffect::Report(report) => json!({"report": report}),
                    ContextEffect::Stage(pieces) => json!({"stage": pieces.into_iter()
                    .map(|piece| json!([piece.part, piece.body, piece.number, piece.total]))
                    .collect::<Vec<_>>() }),
                });
            },
        );
        let actual = match result {
            Ok(text) => json!({"text": text}),
            Err(ContextError::QueueUnavailable(labels)) => json!({"unavailable": labels}),
            Err(error) => panic!("{}: {error:?}", case["id"]),
        };
        assert_eq!(actual, case["expect"], "{}", case["id"]);
        assert_eq!(json!(effects), case["effects"], "{}", case["id"]);
    }
}

#[test]
fn context_limits_match_python() {
    let fixture = support::fixture();
    assert_eq!(
        json!(minimum_additional_context_limit()),
        fixture["minimum"]
    );
    for case in fixture["limits"].as_array().expect("limit vectors") {
        let limit = additional_context_limit(
            case["provider"].as_str(),
            &case["overrides"],
            &case["global"],
        );
        assert_eq!(json!(limit), case["expect"], "{}", case["id"]);
        assert_eq!(
            json!(inline_context_budget(limit)),
            case["inline"],
            "{}",
            case["id"]
        );
    }
    assert_eq!(inline_context_budget(449), 0);
}
