use std::fmt::Write;
use std::time::Duration;

use axum::http::{HeaderMap, Method, StatusCode};
use bytes::Bytes;
use gobby_core::json::{CANONICAL, Json, dumps};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::config::{DecisionEndpoint, DecisionIdentity, DecisionWire};
use crate::host::{AiHost, HostRequest, HostTimeouts};

use super::{Failure, Group};

const SUM_TOLERANCE: f64 = 1e-3;
const TIE_TOLERANCE: f64 = 1e-6;
const CARD_FIELDS: [&str; 5] = [
    "run_path",
    "base_model",
    "lora_config",
    "dtype",
    "temperature",
];

pub(super) async fn fetch_card(
    host: &dyn AiHost,
    endpoint: &DecisionEndpoint<'_>,
    headers: HeaderMap,
    budget: Duration,
) -> Option<String> {
    let response = host
        .send(HostRequest {
            method: Method::GET,
            url: format!("{}/v1/models", endpoint.base.trim_end_matches('/')),
            headers,
            body: Bytes::new(),
            timeouts: HostTimeouts {
                connect: budget,
                read: budget,
            },
        })
        .await
        .ok()?;
    if response.status != StatusCode::OK {
        return None;
    }
    card_identity(&response.body, endpoint.model, endpoint.max_state_tokens)
}

fn card_identity(body: &[u8], model: &str, max_state_tokens: u32) -> Option<String> {
    let Json::Object(payload) = Json::parse(std::str::from_utf8(body).ok()?).ok()? else {
        return None;
    };
    let Json::Array(entries) = payload.into_iter().find(|(key, _)| key == "data")?.1 else {
        return None;
    };
    let mut fields = entries.into_iter().find_map(|entry| {
        let Json::Object(fields) = entry else {
            return None;
        };
        fields
            .iter()
            .any(|(key, value)| key == "id" && matches!(value, Json::Str(id) if id == model))
            .then_some(fields)
    })?;
    fields.retain(|(key, _)| CARD_FIELDS.contains(&key.as_str()));
    if fields.len() != CARD_FIELDS.len() {
        return None;
    }
    fields.push((
        "backend_max_state_tokens".to_owned(),
        Json::Int(max_state_tokens.to_string()),
    ));
    let encoded = dumps(&Json::Object(fields), CANONICAL).ok()?;
    let digest = Sha256::digest(encoded.as_bytes());
    let mut identity = String::with_capacity("sha256:".len() + digest.len() * 2);
    identity.push_str("sha256:");
    for byte in digest {
        write!(identity, "{byte:02x}").ok()?;
    }
    Some(identity)
}

pub(super) fn decode(group: &Group<'_>, body: &[u8]) -> Result<Vec<(usize, Value)>, Failure> {
    let reply: Value = serde_json::from_slice(body)
        .map_err(|_| Failure::new("parse_error", "response is not JSON"))?;
    let reply = if group.endpoint.wire == DecisionWire::Workers {
        if reply["success"].as_bool() != Some(true) || !reply["result"].is_object() {
            return Err(Failure::new(
                "parse_error",
                "Workers AI response must indicate success and include a result object",
            ));
        }
        &reply["result"]
    } else {
        &reply
    };
    let model = reply["model"]
        .as_str()
        .filter(|model| !model.is_empty())
        .ok_or_else(|| Failure::new("parse_error", "response model is missing"))?;
    let answers = reply["answers"]
        .as_object()
        .filter(|answers| answers.len() == group.questions.len())
        .ok_or_else(|| Failure::new("parse_error", "answers do not match the questions"))?;
    let identity = (group.endpoint.identity == Some(DecisionIdentity::ResponseVersion))
        .then(|| format!("response:{model}"));
    let outcomes = group
        .questions
        .iter()
        .map(|question| {
            let raw = answers
                .get(question.name)
                .ok_or_else(|| Failure::new("parse_error", "answers do not match the questions"))?;
            let answer = normalize(&question.payload, raw)?;
            Ok((
                question.index,
                json!({
                    "type": question.payload["type"],
                    "success": true,
                    "answer": answer,
                    "response_model": model,
                    "backend_identity": identity,
                }),
            ))
        })
        .collect::<Result<Vec<_>, Failure>>()?;
    let ceiling = u64::from(group.endpoint.max_state_tokens.saturating_sub(1));
    if reply["usage"]["input_tokens"]
        .as_u64()
        .is_none_or(|tokens| tokens >= ceiling)
    {
        return Err(Failure::new(
            "truncated",
            "input_tokens is missing or at the backend state-token ceiling",
        ));
    }
    Ok(outcomes)
}

fn normalize(question: &Value, raw: &Value) -> Result<Value, Failure> {
    let kind = question["type"].as_str().ok_or_else(invalid_answer)?;
    if raw["type"].as_str() != Some(kind) {
        return Err(invalid_answer());
    }
    match kind {
        "choice" => choice(
            question["criteria"]
                .as_object()
                .ok_or_else(invalid_answer)?,
            raw,
        ),
        "noul" => unit(&raw["noul"])
            .map(|probability| json!({"probability": probability}))
            .ok_or_else(invalid_answer),
        "score" => question["criteria"]
            .as_array()
            .and_then(|levels| score(levels, raw))
            .ok_or_else(invalid_answer),
        "box" => box_answer(raw).ok_or_else(invalid_answer),
        _ => Err(invalid_answer()),
    }
}

fn box_answer(raw: &Value) -> Option<Value> {
    let bounds = &raw["box"];
    let (top, bottom) = (unit(&bounds["top"])?, unit(&bounds["bottom"])?);
    let (left, right) = (unit(&bounds["left"])?, unit(&bounds["right"])?);
    let confidence = unit(&raw["confidence"])?;
    (top < bottom && left < right).then(|| {
        json!({
            "box": {"top": top, "bottom": bottom, "left": left, "right": right},
            "confidence": confidence,
        })
    })
}

fn invalid_answer() -> Failure {
    Failure::new("parse_error", "decision answer is invalid")
}

fn unit(value: &Value) -> Option<f64> {
    value.as_f64().filter(|value| (0.0..=1.0).contains(value))
}

fn probabilities(raw: &Value, count: usize) -> Option<&Map<String, Value>> {
    let values = raw["probabilities"].as_object()?;
    let sum = values
        .values()
        .try_fold(0.0, |sum, value| Some(sum + unit(value)?))?;
    (values.len() == count && (sum - 1.0).abs() <= SUM_TOLERANCE).then_some(values)
}

fn choice(options: &Map<String, Value>, raw: &Value) -> Result<Value, Failure> {
    let choice = raw["choice"].as_str().ok_or_else(invalid_answer)?;
    let probabilities = probabilities(raw, options.len()).ok_or_else(invalid_answer)?;
    let confidence = unit(&raw["confidence"]).ok_or_else(invalid_answer)?;
    let selected = probabilities
        .get(choice)
        .and_then(unit)
        .ok_or_else(invalid_answer)?;
    if !options.keys().all(|key| probabilities.contains_key(key)) {
        return Err(invalid_answer());
    }
    if probabilities
        .values()
        .filter_map(unit)
        .any(|value| value > selected + TIE_TOLERANCE)
    {
        return Err(Failure::new(
            "parse",
            "choice is not the most probable option",
        ));
    }
    Ok(json!({"choice": choice, "probabilities": probabilities, "confidence": confidence}))
}

fn score(levels: &[Value], raw: &Value) -> Option<Value> {
    let probabilities = probabilities(raw, levels.len())?;
    let confidence = unit(&raw["confidence"])?;
    let score = raw["score"].as_f64()?;
    let legend = raw["legend"].as_object()?;
    if legend.len() != levels.len() || !(0.0..=(levels.len() - 1) as f64).contains(&score) {
        return None;
    }
    let mut weighted = 0.0;
    let mut hundredth_grid = is_hundredth(score);
    for (index, expected) in levels.iter().enumerate() {
        let key = index.to_string();
        if legend.get(&key)? != expected {
            return None;
        }
        let probability = unit(probabilities.get(&key)?)?;
        weighted += index as f64 * probability;
        hundredth_grid &= is_hundredth(probability);
    }
    let tolerance = if hundredth_grid {
        0.005 * (levels.len() * levels.len() / 4 + 1) as f64 + 1e-12
    } else {
        (levels.len() - 1) as f64 * SUM_TOLERANCE
    };
    ((score - weighted).abs() <= tolerance)
        .then(|| json!({"score": score, "probabilities": probabilities, "confidence": confidence}))
}

fn is_hundredth(value: f64) -> bool {
    (value - (value * 100.0).round() / 100.0).abs() <= 1e-12
}
