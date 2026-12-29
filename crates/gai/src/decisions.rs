use std::collections::HashSet;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use bytes::Bytes;
use gobby_runtime::json::{Json, dumps};
use serde_json::{Map, Value, json};
use tokio::time::Instant;

use crate::AiState;
use crate::config::{DecisionEndpoint, DecisionIdentity, DecisionKind, DecisionWire};
use crate::host::{HostRequest, HostTimeouts, TransportError};

mod openrouter;
mod ranking;
mod systemone;

pub use ranking::{NoulBatch, NoulBatchResult, NoulRanking};

const MAX_QUESTIONS: usize = 64;
const RETRY_DELAY_SECONDS: f64 = 0.1;

#[derive(Default)]
pub(crate) struct Cooldowns(Mutex<Vec<Cooldown>>);

struct Cooldown {
    base: String,
    model: String,
    settings: EndpointSettings,
    opened: Instant,
}

// Credential, identity and long-context settings are fixed by endpoint selection.
#[derive(PartialEq)]
struct EndpointSettings {
    wire: DecisionWire,
    long_context: bool,
    timeout: Duration,
    max_input_tokens: u32,
    max_request_bytes: Option<u32>,
    max_question_tokens: Option<u32>,
    max_state_tokens: u32,
    cooldown_seconds: f64,
}

impl From<&DecisionEndpoint<'_>> for EndpointSettings {
    fn from(endpoint: &DecisionEndpoint<'_>) -> Self {
        Self {
            wire: endpoint.wire,
            long_context: endpoint.long_context,
            timeout: endpoint.timeout,
            max_input_tokens: endpoint.max_input_tokens,
            max_request_bytes: endpoint.max_request_bytes,
            max_question_tokens: endpoint.max_question_tokens,
            max_state_tokens: endpoint.max_state_tokens,
            cooldown_seconds: endpoint.failure_cooldown_seconds,
        }
    }
}

impl Cooldown {
    fn matches(&self, endpoint: &DecisionEndpoint<'_>, settings: &EndpointSettings) -> bool {
        self.base == endpoint.base && self.model == endpoint.model && &self.settings == settings
    }
}

impl Cooldowns {
    fn active(&self, endpoint: &DecisionEndpoint<'_>) -> bool {
        let settings = EndpointSettings::from(endpoint);
        self.live()
            .iter()
            .any(|entry| entry.matches(endpoint, &settings))
    }

    fn open(&self, endpoint: &DecisionEndpoint<'_>) -> bool {
        let settings = EndpointSettings::from(endpoint);
        if settings.cooldown_seconds <= 0.0 {
            return false;
        }
        let mut entries = self.live();
        if entries
            .iter()
            .any(|entry| entry.matches(endpoint, &settings))
        {
            return false;
        }
        entries.push(Cooldown {
            base: endpoint.base.to_owned(),
            model: endpoint.model.to_owned(),
            settings,
            opened: Instant::now(),
        });
        true
    }

    fn live(&self) -> MutexGuard<'_, Vec<Cooldown>> {
        let mut entries = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        entries.retain(|entry| {
            now.duration_since(entry.opened).as_secs_f64() < entry.settings.cooldown_seconds
        });
        entries
    }
}

struct Question<'a> {
    index: usize,
    name: &'a str,
    payload: Value,
    image_path: Option<&'a str>,
}

struct Group<'a> {
    endpoint: DecisionEndpoint<'a>,
    questions: Vec<Question<'a>>,
}

struct Failure {
    reason: &'static str,
    detail: String,
}

impl Failure {
    fn new(reason: &'static str, detail: impl Into<String>) -> Self {
        Self {
            reason,
            detail: detail.into(),
        }
    }

    fn outcome(&self, kind: &Value) -> Value {
        json!({
            "type": kind,
            "success": false,
            "reason": self.reason,
            "detail": self.detail,
        })
    }
}

/// Evaluate ordinary SystemOne questions and return the answers in input order.
pub async fn evaluate(
    ai: &AiState,
    state: &Value,
    questions: &[(String, Value)],
) -> Vec<(String, Value)> {
    evaluate_with_timeout(ai, state, questions, None).await
}

async fn evaluate_with_timeout(
    ai: &AiState,
    state: &Value,
    questions: &[(String, Value)],
    caller_timeout: Option<Duration>,
) -> Vec<(String, Value)> {
    let mut names = HashSet::new();
    if !state.is_object()
        || !(1..=MAX_QUESTIONS).contains(&questions.len())
        || questions.iter().any(|(name, _)| !names.insert(name))
    {
        let failure = Failure::new(
            "invalid_request",
            "expected a state object and 1 to 64 uniquely named questions",
        );
        return questions
            .iter()
            .map(|(name, question)| (name.clone(), failure.outcome(&question["type"])))
            .collect();
    }
    let config = ai.config();
    let mut groups: Vec<Group<'_>> = Vec::new();
    let mut outcomes = vec![Value::Null; questions.len()];
    for (index, (name, input)) in questions.iter().enumerate() {
        let Some((kind, payload)) = prepare_question(name, input) else {
            outcomes[index] =
                Failure::new("invalid_request", "invalid question").outcome(&input["type"]);
            continue;
        };
        let Some(endpoint) = config
            .as_deref()
            .and_then(|config| config.decision_endpoint(kind))
        else {
            let question_type = input["type"].as_str().unwrap_or_default();
            outcomes[index] = Failure::new(
                "unconfigured",
                format!("no decisions endpoint serves {question_type}"),
            )
            .outcome(&input["type"]);
            continue;
        };
        let image_path = input["image_path"].as_str().filter(|path| !path.is_empty());
        if kind == DecisionKind::Box && image_path.is_none() {
            outcomes[index] = Failure::new("invalid_request", "Box requires an image path")
                .outcome(&input["type"]);
            continue;
        }
        let question = Question {
            index,
            name,
            payload,
            image_path: image_path.filter(|_| kind == DecisionKind::Box),
        };
        if let Some(group) = groups
            .iter_mut()
            .find(|group| group.endpoint.same_settings(&endpoint))
        {
            group.questions.push(question);
        } else {
            groups.push(Group {
                endpoint,
                questions: vec![question],
            });
        }
    }

    // Each decision kind selects one endpoint, shared by kinds with equal settings.
    let mut groups = groups.into_iter();
    let (first, second, third, fourth) = tokio::join!(
        settle(ai, state, groups.next(), caller_timeout),
        settle(ai, state, groups.next(), caller_timeout),
        settle(ai, state, groups.next(), caller_timeout),
        settle(ai, state, groups.next(), caller_timeout),
    );
    for (index, outcome) in first.into_iter().chain(second).chain(third).chain(fourth) {
        outcomes[index] = outcome;
    }

    questions
        .iter()
        .map(|(name, _)| name.clone())
        .zip(outcomes)
        .collect()
}

/// Assemble the tool result from the per-question outcomes.
pub async fn evaluate_tool(ai: &AiState, state: &Value, questions: &[(String, Value)]) -> Value {
    evaluate_tool_with_timeout(ai, state, questions, None).await
}

/// Apply a caller timeout independently to each configured endpoint's decision budget.
pub async fn evaluate_tool_with_timeout(
    ai: &AiState,
    state: &Value,
    questions: &[(String, Value)],
    caller_timeout: Option<Duration>,
) -> Value {
    let outcomes = evaluate_with_timeout(ai, state, questions, caller_timeout).await;
    let success = outcomes
        .iter()
        .any(|(_, outcome)| outcome["success"].as_bool() == Some(true));
    let mut result = if success {
        json!({"success": true})
    } else {
        let (reason, detail) = outcomes
            .first()
            .and_then(|(_, outcome)| {
                Some((outcome["reason"].as_str()?, outcome["detail"].as_str()?))
            })
            .unwrap_or(("invalid_request", "questions must hold 1 to 64 entries"));
        json!({
            "success": false,
            "reason": reason,
            "detail": detail,
            "error": format!("{reason}: {detail}"),
        })
    };
    result["answers"] = Value::Object(outcomes.into_iter().collect());
    result
}

fn prepare_question(name: &str, input: &Value) -> Option<(DecisionKind, Value)> {
    let (kind, fields) = question_fields(name, input).ok()?;
    validate_question_payload(kind, fields).ok()?;
    let instructions = question_instructions(fields).ok()?;
    let mut payload = json!({"type": fields.get("type")?, "instructions": instructions});
    match kind {
        DecisionKind::Choice => payload["criteria"] = fields.get("criteria")?.clone(),
        DecisionKind::Score => payload["criteria"] = fields.get("levels")?.clone(),
        DecisionKind::Noul | DecisionKind::Box => {}
    }
    Some((kind, payload))
}

/// Validate the MCP question shapes before reading decision endpoint configuration.
/// Box image contents are checked later by the serving endpoint's image preparation.
pub fn validate_tool_questions(questions: &Map<String, Value>) -> Result<(), &'static str> {
    for (name, input) in questions {
        let (kind, fields) = question_fields(name, input)?;
        let extra = match kind {
            DecisionKind::Choice => Some("criteria"),
            DecisionKind::Noul => None,
            DecisionKind::Score => Some("levels"),
            DecisionKind::Box => Some("image_path"),
        };
        if fields.keys().any(|key| {
            !matches!(key.as_str(), "type" | "instructions") && Some(key.as_str()) != extra
        }) {
            return Err("question carries a key its type does not allow");
        }
        if kind == DecisionKind::Box
            && !fields
                .get("image_path")
                .and_then(Value::as_str)
                .is_some_and(|path| std::path::Path::new(path).is_absolute())
        {
            return Err("image_path must be an absolute path");
        }
        validate_question_payload(kind, fields)?;
        if kind == DecisionKind::Choice
            && let Some(options) = fields.get("criteria").and_then(Value::as_object)
            && options.iter().any(|(key, value)| {
                gobby_runtime::pystr::strip(key).is_empty() || nonempty_text(Some(value)).is_none()
            })
        {
            return Err("choice options need non-empty keys and text");
        }
        question_instructions(fields)?;
    }
    Ok(())
}

fn question_fields<'a>(
    name: &str,
    input: &'a Value,
) -> Result<(DecisionKind, &'a Map<String, Value>), &'static str> {
    if !(1..=100).contains(&name.len())
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
    {
        return Err("question keys must match [A-Za-z0-9_.-]{1,100}");
    }
    let fields = input.as_object().ok_or("each question must be an object")?;
    let kind = match fields.get("type").and_then(Value::as_str) {
        Some("choice") => DecisionKind::Choice,
        Some("noul") => DecisionKind::Noul,
        Some("score") => DecisionKind::Score,
        Some("box") => DecisionKind::Box,
        _ => return Err("question type must be choice, noul, score, or box"),
    };
    Ok((kind, fields))
}

fn validate_question_payload(
    kind: DecisionKind,
    fields: &Map<String, Value>,
) -> Result<(), &'static str> {
    match kind {
        DecisionKind::Choice => {
            let options = fields
                .get("criteria")
                .and_then(Value::as_object)
                .filter(|options| (2..=255).contains(&options.len()))
                .ok_or("choice criteria must be an object of 2 to 255 options")?;
            if !options.values().all(Value::is_string) {
                return Err("choice options need non-empty keys and text");
            }
        }
        DecisionKind::Score => {
            fields
                .get("levels")
                .and_then(Value::as_array)
                .filter(|levels| {
                    (2..=10).contains(&levels.len())
                        && levels
                            .iter()
                            .all(|level| nonempty_text(Some(level)).is_some())
                })
                .ok_or("score levels must be 2 to 10 non-empty strings")?;
        }
        DecisionKind::Noul | DecisionKind::Box => {}
    }
    Ok(())
}

fn question_instructions(fields: &Map<String, Value>) -> Result<&str, &'static str> {
    nonempty_text(fields.get("instructions")).ok_or("instructions must be non-empty text")
}

fn nonempty_text(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .filter(|text| !gobby_runtime::pystr::strip(text).is_empty())
}

async fn settle(
    ai: &AiState,
    state: &Value,
    group: Option<Group<'_>>,
    caller_timeout: Option<Duration>,
) -> Vec<(usize, Value)> {
    let Some(group) = group else {
        return Vec::new();
    };
    match request(ai, state, &group, caller_timeout).await {
        Ok(answers) => answers,
        Err(failure) => group
            .questions
            .into_iter()
            .map(|question| (question.index, failure.outcome(&question.payload["type"])))
            .collect(),
    }
}

async fn request(
    ai: &AiState,
    state: &Value,
    group: &Group<'_>,
    caller_timeout: Option<Duration>,
) -> Result<Vec<(usize, Value)>, Failure> {
    let endpoint = &group.endpoint;
    let mut body = request_body(state, group);
    let images = if endpoint.wire == DecisionWire::OpenRouter {
        body["provider"] = json!({"zdr": true, "data_collection": "deny"});
        let images = openrouter::prepare_box_images(group).await?;
        for (name, image) in &images {
            image.attach_envelope(&mut body["questions"][*name]);
        }
        images
    } else {
        Vec::new()
    };
    check_token_limits(state, group, &body)?;
    for (name, image) in images {
        image.attach_data(&mut body["questions"][name]);
    }
    let body = encode_body(endpoint, &body)?;
    dispatch(ai, group, body, caller_timeout).await
}

fn request_body(state: &Value, group: &Group<'_>) -> Value {
    let questions: Map<String, Value> = group
        .questions
        .iter()
        .map(|question| (question.name.to_owned(), question.payload.clone()))
        .collect();
    json!({"model": group.endpoint.model, "state": state, "questions": questions})
}

fn check_token_limits(state: &Value, group: &Group<'_>, body: &Value) -> Result<usize, Failure> {
    let endpoint = &group.endpoint;
    let estimated = estimate_tokens(body);
    if estimated > endpoint.max_input_tokens as usize {
        return Err(Failure::new(
            "oversize",
            format!("~{estimated} tokens exceeds {}", endpoint.max_input_tokens),
        ));
    }
    if let Some(limit) = endpoint
        .max_question_tokens
        .filter(|&limit| estimated > limit as usize)
    {
        for question in &group.questions {
            let mut branch = json!({
                "model": endpoint.model,
                "state": state,
                "questions": {(question.name): body["questions"][question.name]},
            });
            if endpoint.wire == DecisionWire::OpenRouter {
                branch["provider"] = body["provider"].clone();
            }
            if estimate_tokens(&branch) > limit as usize {
                return Err(Failure::new(
                    "oversize",
                    format!("question {} exceeds {limit} tokens", question.name),
                ));
            }
        }
    }
    Ok(estimated)
}

fn encode_body(endpoint: &DecisionEndpoint<'_>, body: &Value) -> Result<Vec<u8>, Failure> {
    let body = serde_json::to_vec(body)
        .map_err(|_| Failure::new("invalid_request", "cannot serialize decision input"))?;
    if let Some(limit) = endpoint
        .max_request_bytes
        .filter(|&limit| body.len() > limit as usize)
    {
        return Err(Failure::new(
            "oversize",
            format!("{} bytes exceeds {limit}", body.len()),
        ));
    }
    Ok(body)
}

async fn dispatch(
    ai: &AiState,
    group: &Group<'_>,
    body: Vec<u8>,
    caller_timeout: Option<Duration>,
) -> Result<Vec<(usize, Value)>, Failure> {
    let endpoint = &group.endpoint;
    if ai.decision_cooldowns.active(endpoint) {
        return Err(Failure::new(
            "cooldown",
            "a recent decision failure is cooling down",
        ));
    }
    let budget = caller_timeout.map_or(endpoint.timeout, |timeout| timeout.min(endpoint.timeout));
    let local_timeout = budget < endpoint.timeout;
    let result = dial(ai, group, body, budget).await;
    if let Err(failure) = &result
        && failure.reason != "truncated"
        && !(local_timeout && failure.reason == "timeout")
        && ai.decision_cooldowns.open(endpoint)
    {
        tracing::warn!(
            reason = failure.reason,
            seconds = endpoint.failure_cooldown_seconds,
            "decision endpoint cooldown opened"
        );
    }
    result
}

async fn dial(
    ai: &AiState,
    group: &Group<'_>,
    body: Vec<u8>,
    budget: Duration,
) -> Result<Vec<(usize, Value)>, Failure> {
    let endpoint = &group.endpoint;
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    if endpoint.long_context {
        headers.insert(
            "typesafe-danger-zone-long-context",
            HeaderValue::from_static("true"),
        );
    }
    let base = endpoint.base.trim_end_matches('/');
    let url = match endpoint.wire {
        DecisionWire::SystemOne => format!("{base}/v1/systemone"),
        DecisionWire::OpenRouter => format!("{base}/alpha/decisions"),
        DecisionWire::Workers => format!("{base}/ai/run/@cf/cloudflare/{}", endpoint.model),
    };
    let body = Bytes::from(body);
    let request = || HostRequest {
        method: Method::POST,
        url: url.clone(),
        headers: headers.clone(),
        body: body.clone(),
        timeouts: HostTimeouts {
            connect: budget,
            read: budget,
        },
    };
    let timeout = || {
        Failure::new(
            "timeout",
            format!("no answer within {}s", budget.as_secs_f64()),
        )
    };
    let host = ai.host();
    let deadline = tokio::time::sleep(budget).deadline();
    let decide = async {
        let response = tokio::time::timeout_at(deadline, async {
            for backoff in [RETRY_DELAY_SECONDS, 2.0 * RETRY_DELAY_SECONDS] {
                let response = host.send(request()).await?;
                if response.status != StatusCode::TOO_MANY_REQUESTS
                    && response.status.as_u16() < 500
                {
                    return Ok(response);
                }
                let jitter = host.jitter(0.0, RETRY_DELAY_SECONDS * 0.5);
                tokio::time::sleep(Duration::from_secs_f64(backoff + jitter)).await;
            }
            host.send(request()).await
        })
        .await
        .map_err(|_| timeout())?
        .map_err(|error| match error {
            TransportError::Timeout => timeout(),
            _ => Failure::new("transport", "decision endpoint request failed"),
        })?;
        if !response.status.is_success() {
            return Err(Failure::new(
                "http_status",
                format!("HTTP {}", response.status.as_u16()),
            ));
        }
        systemone::decode(group, &response.body)
    };
    let card = async {
        if endpoint.identity != Some(DecisionIdentity::ModelCard) {
            return Ok(None);
        }
        // Card errors and timeouts leave the decision valid without a verified identity.
        Ok(tokio::time::timeout_at(
            deadline,
            systemone::fetch_card(host, endpoint, headers.clone(), budget),
        )
        .await
        .ok()
        .flatten()
        .filter(|_| Instant::now() < deadline))
    };
    let (mut outcomes, identity) = tokio::try_join!(decide, card)?;
    if let Some(identity) = identity {
        for (_, outcome) in &mut outcomes {
            outcome["backend_identity"] = json!(identity);
        }
    }
    Ok(outcomes)
}

fn estimate_tokens(body: &Value) -> usize {
    dumps(&Json::from(body)).len() / 4
}
