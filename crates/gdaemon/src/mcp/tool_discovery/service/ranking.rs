use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use futures_util::future::try_join_all;
use gobby_ai::AiState;
use gobby_ai::decisions::NoulRanking;
use gobby_core::family::{ConfigEpoch, FamilyContext};
use serde_json::{Map, Value, json};
use tokio::time::{Instant, timeout_at};

use super::{Match, models};

mod shadow;

const MODE: &str = "ai.decisions.tool_rerank.mode";
const MODEL: &str = "ai.decisions.tool_rerank.evaluated_model";
const BACKEND: &str = "ai.decisions.tool_rerank.evaluated_backend";
const FLOOR: &str = "ai.decisions.tool_rerank.min_probability";
static MISMATCH_WARNED: AtomicBool = AtomicBool::new(false);

#[derive(Default)]
struct Outcome {
    reason: Option<&'static str>,
    probabilities: Vec<(usize, f64)>,
    response_model: Option<String>,
    backend_identity: Option<String>,
    estimated_tokens: usize,
    latency_ms: u128,
}

impl Outcome {
    fn unavailable(reason: &'static str) -> Self {
        Self {
            reason: Some(reason),
            ..Self::default()
        }
    }
}

pub(super) async fn recommend(
    context: &FamilyContext,
    epoch: &ConfigEpoch,
    query: &str,
    top_k: usize,
    rows: &[Match],
    incumbent: impl Future<Output = Value>,
) -> Value {
    let settings = &epoch.active_values;
    let mode = settings.get(MODE).and_then(Value::as_str);
    if !matches!(mode, Some("shadow" | "enforce")) {
        return incumbent.await;
    }

    let ai = context.extension::<Arc<AiState>>();
    let snapshot = ai
        .as_ref()
        .and_then(|ai| ai.config())
        .filter(|snapshot| snapshot.revision() == epoch.revision);
    let route = snapshot.as_deref().and_then(NoulRanking::new);
    let candidates: Vec<_> = rows
        .iter()
        .map(|row| format!("{}/{}", row.server, row.tool))
        .collect();
    let propositions: Vec<_> = rows
        .iter()
        .zip(&candidates)
        .enumerate()
        .map(|(index, (row, id))| {
            let description = models::semantic_reason(row);
            (
                format!("c{index}"),
                format!("Tool `{id}` (`{description}`) materially applies to the request."),
            )
        })
        .collect();
    let state = json!({"request": query});
    let classifier = async {
        match (ai.as_ref(), route.as_ref()) {
            (Some(ai), Some(route)) => classify(ai, route, &state, &propositions).await,
            _ => Outcome::unavailable("unconfigured"),
        }
    };

    let enforce = mode == Some("enforce");
    let model_matches = route
        .as_ref()
        .is_some_and(|route| settings.get(MODEL).and_then(Value::as_str) == Some(route.model()));
    let (outcome, incumbent) = if enforce && model_matches {
        let outcome = classifier.await;
        if outcome.reason.is_none() {
            let identity = outcome.backend_identity.as_deref();
            if identity.is_some()
                && identity == settings.get(BACKEND).and_then(Value::as_str)
                && context.config_epoch().revision == epoch.revision
            {
                let floor = settings.get(FLOOR).and_then(Value::as_f64).unwrap_or(0.5);
                return ranked(query, rows, outcome.probabilities, floor, top_k);
            }
            warn_mismatch();
        }
        (outcome, incumbent.await)
    } else {
        if enforce {
            warn_mismatch();
        }
        tokio::pin!(classifier, incumbent);
        tokio::select! {
            biased;
            outcome = &mut classifier => (outcome, incumbent.await),
            answer = &mut incumbent => (Outcome::unavailable("cancelled"), answer),
        }
    };

    let answers = outcome.reason.is_none().then(|| {
        outcome
            .probabilities
            .iter()
            .map(|&(index, probability)| (candidates[index].clone(), json!(probability)))
            .collect::<Map<String, Value>>()
    });
    let candidate_keys = candidates
        .iter()
        .zip(&propositions)
        .map(|(id, (key, _))| (id, key))
        .collect::<BTreeMap<_, _>>();
    let proposition_map = propositions
        .iter()
        .map(|(key, text)| (key, text))
        .collect::<BTreeMap<_, _>>();
    let verdict: Vec<_> = incumbent["recommendations"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| {
            Some(format!(
                "{}/{}",
                item["server"].as_str()?,
                item["tool"].as_str()?
            ))
        })
        .collect();
    shadow::record(
        context.home(),
        json!({
            "model": route.as_ref().map(NoulRanking::model),
            "state": state,
            "propositions": proposition_map,
            "candidate_keys": candidate_keys,
            "candidates": candidates,
            "k": top_k,
            "classifier": {
                "status": if answers.is_some() { "ok" } else { "unavailable" },
                "reason": outcome.reason, "answers": answers,
            },
            "incumbent": {
                "status": if incumbent["search_mode"] == "hybrid" { "ok" } else { "unavailable" },
                "verdict": verdict,
            },
            "backend_identity": outcome.backend_identity,
            "response_model": outcome.response_model,
            "wire_api": route.as_ref().map(NoulRanking::wire_api),
            "endpoint_host": route.as_ref().and_then(NoulRanking::endpoint_host),
            "latency_ms": outcome.latency_ms,
            "estimated_tokens": outcome.estimated_tokens,
        }),
    )
    .await;
    incumbent
}

async fn classify(
    ai: &AiState,
    route: &NoulRanking<'_>,
    state: &Value,
    propositions: &[(String, String)],
) -> Outcome {
    let started = Instant::now();
    let batches = match route.batches(state, propositions) {
        Ok(batches) => batches,
        Err(reason) => {
            return Outcome {
                latency_ms: started.elapsed().as_millis(),
                ..Outcome::unavailable(reason)
            };
        }
    };
    let estimated_tokens = batches.iter().map(|batch| batch.estimated_tokens).sum();
    let deadline = route.deadline(started);
    let joined = timeout_at(
        deadline,
        try_join_all(batches.into_iter().map(|batch| batch.run(ai, deadline))),
    )
    .await;
    let unavailable = |reason| Outcome {
        estimated_tokens,
        latency_ms: started.elapsed().as_millis(),
        ..Outcome::unavailable(reason)
    };
    let group = match joined {
        Ok(Ok(group)) => group,
        Ok(Err(reason)) => return unavailable(reason),
        Err(_) => return unavailable("timeout"),
    };
    let Some(first) = group.first() else {
        return unavailable("parse_error");
    };
    if group.iter().any(|batch| {
        batch.backend_identity != first.backend_identity
            || batch.response_model != first.response_model
    }) {
        return unavailable("identity_mismatch");
    }
    Outcome {
        backend_identity: first.backend_identity.clone(),
        response_model: first.response_model.clone(),
        probabilities: group
            .into_iter()
            .flat_map(|batch| batch.probabilities)
            .collect(),
        estimated_tokens,
        latency_ms: started.elapsed().as_millis(),
        ..Outcome::default()
    }
}

fn ranked(
    query: &str,
    rows: &[Match],
    mut probabilities: Vec<(usize, f64)>,
    floor: f64,
    top_k: usize,
) -> Value {
    probabilities.retain(|&(_, score)| score >= floor);
    probabilities.sort_by(|(a_index, a), (b_index, b)| {
        b.partial_cmp(a)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a_index.cmp(b_index))
    });
    let recommendations: Vec<_> = probabilities
        .into_iter()
        .take(top_k)
        .map(|(index, _)| models::semantic_row(&rows[index]))
        .collect();
    json!({
        "success": true, "task": query, "search_mode": "decide",
        "recommendation": recommendations, "recommendations": recommendations,
        "semantic_candidates": rows.len(),
    })
}

fn warn_mismatch() {
    if !MISMATCH_WARNED.swap(true, Ordering::Relaxed) {
        tracing::warn!("tool rerank enforce identity did not match");
    }
}
