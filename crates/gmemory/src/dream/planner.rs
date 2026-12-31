use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    future::Future,
    time::Duration,
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::time::timeout;
use uuid::Uuid;

use super::{
    DecisionDraft, DreamAction, DreamScope, DreamStore, DreamSweepConfig, DreamSweepError,
    PlannedAction, orchestrator::Candidate,
};
use crate::{
    graph::prompts::{Prompt, PromptError},
    write::policy::py_strip,
};

const DEADLINE: Duration = Duration::from_secs(1200);

/// Model routing selected when a dream run is admitted.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DreamPlannerSettings {
    pub profile: String,
    pub candidates: Vec<Value>,
}

impl Default for DreamPlannerSettings {
    fn default() -> Self {
        Self {
            profile: "feature_mid".into(),
            candidates: Vec::new(),
        }
    }
}

/// Input to the dream planning model. The activation owner binds the model.
pub struct DreamPlannerRequest {
    pub prompt: String,
    pub schema: Value,
    pub profile: &'static str,
    pub settings: DreamPlannerSettings,
    pub max_tokens: Option<u32>,
    pub deadline: Duration,
}

/// Dream's model boundary, supplied by the caller.
pub trait DreamPlanner: Sync {
    fn generate(
        &self,
        request: DreamPlannerRequest,
    ) -> impl Future<Output = Result<Value, String>> + Send;
}

pub(super) struct Decision {
    pub draft: DecisionDraft,
    pub action: Option<PlannedAction>,
}

pub(super) struct Plan {
    pub decisions: Vec<Decision>,
    pub narrative: String,
}

pub(super) async fn plan<P: DreamPlanner>(
    store: &DreamStore,
    planner: &P,
    candidates: &mut [Candidate],
    scope: DreamScope,
    config: &DreamSweepConfig,
    previous: &str,
) -> Result<Plan, DreamSweepError> {
    let mut narrative = previous.to_owned();
    let mut proposals = Vec::new();
    let mut errors = Vec::new();
    for candidate in candidates.iter_mut() {
        candidate.prompt.sort_all_objects();
    }
    let contexts: Vec<_> = candidates
        .iter()
        .map(|candidate| &candidate.prompt)
        .collect();
    let mut pages = Vec::new();
    split(&contexts, 0, config.batch_max_chars.max(1), &mut pages);
    for (start, end, candidates_json) in pages {
        let response =
            match call_page(store, planner, scope, config, &narrative, candidates_json).await {
                Ok(response) => response,
                Err(DreamSweepError::Planner(messages)) => {
                    errors.extend(messages);
                    continue;
                }
                Err(error) => return Err(error),
            };
        if let Some(summary) = response["summary"]
            .as_str()
            .map(py_strip)
            .filter(|s| !s.is_empty())
        {
            narrative = summary.chars().take(1000).collect();
        }
        for proposal in response["actions"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|item| item.is_object())
        {
            let id = reference(proposal);
            let selected = id.and_then(|id| {
                candidates[start..end]
                    .iter()
                    .find(|candidate| candidate.id == id)
            });
            proposals.push((selected, proposal.clone()));
        }
    }
    if !errors.is_empty() {
        return Err(DreamSweepError::Planner(errors));
    }
    Ok(Plan {
        decisions: normalize(candidates, proposals, config),
        narrative,
    })
}

fn split(page: &[&Value], start: usize, max_chars: usize, pages: &mut Vec<(usize, usize, String)>) {
    let rendered = render_candidates(page);
    if rendered.chars().count() <= max_chars || page.len() <= 1 {
        if let [candidate] = page
            && rendered.len() > max_chars
        {
            tracing::warn!(
                "Dream candidate {} exceeds the planner page size and will be sent intact",
                candidate["id"]
            );
        }
        pages.push((start, start + page.len(), rendered));
        return;
    }
    let middle = page.len() / 2;
    split(&page[..middle], start, max_chars, pages);
    split(&page[middle..], start + middle, max_chars, pages);
}

fn render_candidates(page: &[&Value]) -> String {
    // Python sorts object keys, indents by two and escapes non-ASCII code units.
    let rendered = serde_json::to_string_pretty(page).expect("JSON values can serialize");
    let mut ascii = String::with_capacity(rendered.len());
    for character in rendered.chars() {
        if character < '\u{7f}' {
            ascii.push(character);
        } else {
            for unit in character.encode_utf16(&mut [0; 2]) {
                let _ = write!(ascii, "\\u{unit:04x}");
            }
        }
    }
    ascii
}

async fn call_page<P: DreamPlanner>(
    store: &DreamStore,
    planner: &P,
    scope: DreamScope,
    config: &DreamSweepConfig,
    previous: &str,
    candidates: String,
) -> Result<Value, DreamSweepError> {
    let report = |class: &str| format!("{}: {class}", config.prompt_path);
    let prompt = Prompt::load_from_pool(&store.pool, &config.prompt_path, scope.project())
        .await
        .map_err(|error| match error {
            PromptError::Missing(_) => DreamSweepError::Planner(vec![report("template missing")]),
            PromptError::Store(_) => DreamSweepError::Planner(vec![report("template load failed")]),
            _ => DreamSweepError::Prompt(report("unsupported template syntax")),
        })?;
    let context = serde_json::Map::from_iter([
        ("candidates".into(), json!(candidates)),
        (
            "truth_digest".into(),
            json!(
                config
                    .truth_digest
                    .as_deref()
                    .filter(|text| !text.is_empty())
                    .unwrap_or("(no current-truth digest available)")
            ),
        ),
        (
            "previous_summary".into(),
            json!(if previous.is_empty() {
                "(first cohort)"
            } else {
                previous
            }),
        ),
        (
            "min_action_confidence".into(),
            json!(config.min_action_confidence),
        ),
        (
            "min_delete_confidence".into(),
            json!(config.min_delete_confidence),
        ),
        (
            "min_rescope_confidence".into(),
            json!(config.min_rescope_confidence),
        ),
    ]);
    let prompt = prompt.render(&context).map_err(|error| {
        DreamSweepError::Prompt(report(match error {
            PromptError::Undefined(_) => "undefined variable",
            _ => "template rendering failed",
        }))
    })?;
    let request = DreamPlannerRequest {
        prompt,
        schema: schema(),
        profile: "memory.dream",
        settings: config.planner.clone(),
        max_tokens: config.max_tokens,
        deadline: DEADLINE,
    };
    let response = timeout(DEADLINE, planner.generate(request))
        .await
        .map_err(|_| DreamSweepError::Planner(vec![report("generation timed out")]))?
        .map_err(|_| DreamSweepError::Planner(vec![report("generation failed")]))?;
    if !response.is_object() {
        return Err(DreamSweepError::Planner(vec![report(
            "generation returned a non-object",
        )]));
    }
    Ok(response)
}

fn schema() -> Value {
    json!({
        "type": "object", "required": ["actions"], "additionalProperties": false,
        "properties": {
            "summary": {"type": "string"},
            "actions": {
                "type": "array",
                "items": {
                    "type": "object",
                    "required": ["action", "memory_id", "reason", "confidence"],
                    "additionalProperties": false,
                    "properties": {
                        "action": {"type": "string", "enum": ["keep", "delete", "refresh", "review", "promote"]},
                        "memory_id": {"type": "string"},
                        "content": {"type": ["string", "null"]},
                        "memory_type": {"type": ["string", "null"]},
                        "tags": {"type": ["array", "null"], "items": {"type": "string"}},
                        "reason": {"type": "string"},
                        "confidence": {"type": "number", "minimum": 0, "maximum": 1}
                    }
                }
            }
        }
    })
}

fn reference(proposal: &Value) -> Option<Uuid> {
    Uuid::parse_str(
        proposal
            .get("memory_id")
            .or_else(|| proposal.get("id"))?
            .as_str()?,
    )
    .ok()
}

fn normalize(
    candidates: &[Candidate],
    proposals: Vec<(Option<&Candidate>, Value)>,
    config: &DreamSweepConfig,
) -> Vec<Decision> {
    let mut per_candidate = BTreeMap::<Uuid, Vec<Value>>::new();
    let mut decisions = Vec::new();
    let mut seen = BTreeSet::new();
    for (ordinal, (candidate, proposal)) in proposals.into_iter().enumerate() {
        let evidence = json!({"ordinal": ordinal, "proposal": proposal});
        let Some(candidate) = candidate else {
            decisions.push(decision(
                None,
                DreamAction::Keep,
                None,
                &proposal,
                if proposal
                    .get("memory_id")
                    .or_else(|| proposal.get("id"))
                    .is_some()
                {
                    "unknown candidate id"
                } else {
                    "missing candidate id"
                },
                vec![evidence],
            ));
            continue;
        };
        per_candidate
            .entry(candidate.id)
            .or_default()
            .push(evidence);
        if !seen.insert(candidate.id) {
            decisions.push(decision(
                Some(candidate),
                DreamAction::Keep,
                None,
                &proposal,
                "candidate had overlapping dream actions",
                Vec::new(),
            ));
            continue;
        }
        let (action, fallback) = normalize_action(&proposal, config);
        let reason = fallback.unwrap_or(proposal["reason"].as_str().unwrap_or_default());
        let application = Some(candidate.application(action.clone()));
        decisions.push(decision(
            Some(candidate),
            action,
            application,
            &proposal,
            reason,
            Vec::new(),
        ));
    }
    let mut omitted: Vec<_> = candidates
        .iter()
        .filter(|candidate| !seen.contains(&candidate.id))
        .collect();
    omitted.sort_unstable_by_key(|candidate| candidate.id);
    for candidate in omitted {
        decisions.push(decision(
            Some(candidate),
            DreamAction::Keep,
            Some(candidate.application(DreamAction::Keep)),
            &Value::Null,
            "candidate omitted from dream plan",
            Vec::new(),
        ));
    }
    for decision in &mut decisions {
        if let Some(id) = reference(&decision.draft.effective_action)
            && let Some(evidence) = per_candidate.get(&id)
        {
            decision.draft.proposals.clone_from(evidence);
        }
    }
    decisions
}

fn normalize_action(
    proposal: &Value,
    config: &DreamSweepConfig,
) -> (DreamAction, Option<&'static str>) {
    let name = proposal
        .get("action")
        .or_else(|| proposal.get("verdict"))
        .and_then(Value::as_str)
        .map(py_strip)
        .unwrap_or("keep")
        .to_ascii_lowercase();
    let floor = match name.as_str() {
        "keep" => return (DreamAction::Keep, None),
        "delete" => config.min_delete_confidence,
        "promote" => config.min_rescope_confidence,
        "review" | "refresh" => config.min_action_confidence,
        _ => return (DreamAction::Keep, Some("unknown action")),
    };
    if confidence(proposal) < floor {
        return (
            DreamAction::Keep,
            Some("confidence below mutation threshold"),
        );
    }
    let action = match name.as_str() {
        "delete" => DreamAction::Delete,
        "promote" => DreamAction::Promote,
        "review" => DreamAction::Review,
        _ => {
            let content = proposal
                .get("content")
                .or_else(|| proposal.get("new_content"))
                .or_else(|| proposal.get("canonical_content"))
                .and_then(Value::as_str)
                .map(py_strip)
                .filter(|text| !text.is_empty());
            let Some(content) = content else {
                return (
                    DreamAction::Keep,
                    Some("refresh requires replacement content"),
                );
            };
            let tags = proposal["tags"].as_array().map(|tags| {
                tags.iter()
                    .filter_map(Value::as_str)
                    .filter(|tag| !py_strip(tag).is_empty())
                    .map(str::to_owned)
                    .collect()
            });
            DreamAction::Refresh {
                content: content.to_owned(),
                tags,
            }
        }
    };
    (action, None)
}

fn confidence(proposal: &Value) -> f64 {
    let value = &proposal["confidence"];
    value
        .as_f64()
        .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
        .filter(|confidence| confidence.is_finite())
        .unwrap_or_default()
}

fn decision(
    candidate: Option<&Candidate>,
    action: DreamAction,
    application: Option<PlannedAction>,
    proposal: &Value,
    reason: &str,
    proposals: Vec<Value>,
) -> Decision {
    let (content, tags) = match &action {
        DreamAction::Refresh { content, tags } => (Some(content), tags.as_ref()),
        _ => (None, None),
    };
    Decision {
        draft: DecisionDraft {
            proposals,
            effective_action: json!({
                "action": action.as_str(), "memory_id": candidate.map(|row| row.id), "memory_ids": [],
                "target_id": null, "content": content, "tags": tags,
                "memory_type": proposal["memory_type"].as_str(), "reason": reason,
                "confidence": confidence(proposal),
            }),
            candidate: candidate.map(Candidate::evidence),
        },
        action: application,
    }
}
