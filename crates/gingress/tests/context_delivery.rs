use gobby_ingress::adapters::{
    context_delivery::minimum_additional_context_limit,
    context_limits::{additional_context_limit, inline_context_budget},
    degradation::{ContextEffect, ContextError, ContextPiece, carried_context, page_context},
};
use serde_json::{Value, json};

mod support;

fn piece(value: &Value) -> ContextPiece {
    ContextPiece {
        part: value[0].as_str().unwrap().into(),
        body: value[1].as_str().unwrap().into(),
        number: value[2].as_u64().unwrap_or(0) as usize,
        total: value[3].as_u64().unwrap_or(0) as usize,
    }
}

fn row(piece: ContextPiece) -> Value {
    if piece.number == 0 {
        json!([piece.part, piece.body])
    } else {
        json!([piece.part, piece.body, piece.number, piece.total])
    }
}

#[test]
fn context_delivery_matches_python() {
    let fixture = support::fixture();
    let mut mismatches = Vec::new();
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
                if matches!(effect, ContextEffect::Stage(_)) && case["fail_stage"] == true {
                    return Err("synthetic staging failure".to_owned());
                }
                effects.push(match effect {
                    ContextEffect::Report(report) => json!({"report": report}),
                    ContextEffect::Stage(pieces) => {
                        json!({"stage": pieces.into_iter().map(row).collect::<Vec<_>>() })
                    }
                });
                Ok(())
            },
        );
        let actual = match result {
            Ok(text) => json!({"text": text}),
            Err(ContextError::QueueUnavailable(labels)) => json!({"unavailable": labels}),
            Err(ContextError::Unpageable(message)) => json!({"unpageable": message}),
            Err(ContextError::InsufficientPageRoom(message)) => {
                json!({"insufficient_room": message})
            }
            Err(ContextError::Stage(message)) => json!({"stage_error": message}),
        };
        let expected = json!([case["expect"], case["effects"]]);
        let actual = json!([actual, effects]);
        if actual != expected {
            mismatches.push((&case["id"], expected, actual));
        }
    }
    assert!(mismatches.is_empty(), "{mismatches:#?}");
}

#[test]
fn carried_context_matches_python() {
    let fixture = support::fixture();
    for case in fixture["carried"].as_array().expect("carry vectors") {
        let actual = carried_context(case["db"].as_str(), |db| {
            assert_eq!(db, "db");
            if let Some(error) = case["read"]["error"].as_str() {
                Err(error)
            } else {
                Ok(case["read"]["value"].clone())
            }
        });
        let actual = actual.map(|pieces| pieces.into_iter().map(row).collect::<Vec<_>>());
        assert_eq!(json!(actual), case["expect"], "{}", case["id"]);
    }
}

#[test]
fn context_limits_match_python() {
    let fixture = support::fixture();
    let mut mismatches = Vec::new();
    for case in fixture["limits"].as_array().expect("limit vectors") {
        let limit = additional_context_limit(
            case["provider"].as_str(),
            &case["overrides"],
            &case["global"],
        );
        let actual = json!([limit, inline_context_budget(limit)]);
        let expected = json!([case["expect"], case["inline"]]);
        if actual != expected {
            mismatches.push((&case["id"], expected, actual));
        }
    }
    assert!(mismatches.is_empty(), "{mismatches:#?}");
    assert_eq!(
        json!(minimum_additional_context_limit()),
        fixture["minimum"]
    );
    assert_eq!(inline_context_budget(449), 0);
}
