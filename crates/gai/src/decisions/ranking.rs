use crate::config::AiConfigSnapshot;

use super::{
    AiState, DecisionEndpoint, DecisionKind, DecisionWire, Failure, Group, Instant, MAX_QUESTIONS,
    Question, Value, check_token_limits, dispatch, encode_body, json, prepare_question,
    request_body,
};

/// The Noul route admitted by one AI configuration snapshot.
pub struct NoulRanking<'a>(DecisionEndpoint<'a>);

/// An admitted request with its serialized payload and original question positions.
pub struct NoulBatch<'a> {
    group: Group<'a>,
    body: Vec<u8>,
    pub estimated_tokens: usize,
}

pub struct NoulBatchResult {
    pub probabilities: Vec<(usize, f64)>,
    pub response_model: Option<String>,
    pub backend_identity: Option<String>,
}

impl<'a> NoulRanking<'a> {
    pub fn new(config: &'a AiConfigSnapshot) -> Option<Self> {
        config.decision_endpoint(DecisionKind::Noul).map(Self)
    }

    pub fn model(&self) -> &str {
        self.0.model
    }

    pub fn wire_api(&self) -> &str {
        match self.0.wire {
            DecisionWire::SystemOne => "systemone",
            DecisionWire::Workers => "workers-ai",
            DecisionWire::OpenRouter => "openrouter-decisions",
        }
    }

    pub fn endpoint_host(&self) -> Option<String> {
        url::Url::parse(self.0.base)
            .ok()?
            .host_str()
            .map(str::to_owned)
    }

    pub fn deadline(&self, start: Instant) -> Instant {
        start + self.0.timeout
    }

    pub fn failure_cooldown_seconds(&self) -> f64 {
        self.0.failure_cooldown_seconds
    }

    /// Pack propositions in order using the same admission checks as ordinary decisions.
    pub fn batches<'batch>(
        &'batch self,
        state: &Value,
        propositions: &'batch [(String, String)],
    ) -> Result<Vec<NoulBatch<'batch>>, &'static str> {
        if !state.is_object() || propositions.is_empty() {
            return Err("invalid_request");
        }
        let mut names = std::collections::HashSet::new();
        let mut batch = Group {
            endpoint: self.0,
            questions: Vec::new(),
        };
        let mut batches = Vec::new();
        let mut admitted = None;
        for (index, (name, instructions)) in propositions.iter().enumerate() {
            if !names.insert(name) {
                return Err("invalid_request");
            }
            let (_, payload) = prepare_question(
                name,
                &json!({
                    "type": "noul", "instructions": instructions,
                }),
            )
            .ok_or("invalid_request")?;
            batch.questions.push(Question {
                index,
                name,
                payload,
                image_path: None,
            });
            let packed = pack(state, &batch);
            admitted = match packed {
                Ok(packed) => Some(packed),
                Err(error) if error.reason == "oversize" && admitted.is_some() => {
                    let last = batch.questions.pop().ok_or("invalid_request")?;
                    let group = std::mem::replace(
                        &mut batch,
                        Group {
                            endpoint: self.0,
                            questions: vec![last],
                        },
                    );
                    let (body, estimated_tokens) = admitted.ok_or("oversize")?;
                    batches.push(NoulBatch {
                        group,
                        body,
                        estimated_tokens,
                    });
                    Some(pack(state, &batch).map_err(|error| error.reason)?)
                }
                Err(error) => return Err(error.reason),
            };
        }
        if let Some((body, estimated_tokens)) = admitted {
            batches.push(NoulBatch {
                group: batch,
                body,
                estimated_tokens,
            });
        }
        Ok(batches)
    }
}

fn pack(state: &Value, group: &Group<'_>) -> Result<(Vec<u8>, usize), Failure> {
    if group.questions.len() > MAX_QUESTIONS {
        return Err(Failure::new("oversize", "too many questions"));
    }
    let body = request_body(state, group);
    let estimated_tokens = check_token_limits(state, group, &body)?;
    Ok((encode_body(&group.endpoint, &body)?, estimated_tokens))
}

impl NoulBatch<'_> {
    pub async fn run(
        self,
        ai: &AiState,
        deadline: Instant,
    ) -> Result<NoulBatchResult, &'static str> {
        let budget = deadline.saturating_duration_since(Instant::now());
        if budget.is_zero() {
            return Err("timeout");
        }
        let outcomes = dispatch(ai, &self.group, self.body, Some(budget))
            .await
            .map_err(|error| error.reason)?;
        let (_, first) = outcomes.first().ok_or("parse_error")?;
        let response_model = first["response_model"].as_str().map(str::to_owned);
        let backend_identity = first["backend_identity"].as_str().map(str::to_owned);
        let probabilities = outcomes
            .into_iter()
            .map(|(index, outcome)| {
                outcome["answer"]["probability"]
                    .as_f64()
                    .map(|probability| (index, probability))
                    .ok_or("parse_error")
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(NoulBatchResult {
            probabilities,
            response_model,
            backend_identity,
        })
    }
}
