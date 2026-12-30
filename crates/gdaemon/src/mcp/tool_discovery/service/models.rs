use std::collections::BTreeSet;

use gobby_ai::llm::{TextGenerationRequest, TextGenerationService};
use gobby_core::family::{ConfigEpoch, FamilyContext};
use gobby_templates::prompt_loader::load_prompt;
use gobby_workflows::templates::{TemplateMode, Templates};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::{Match, Operation, SemanticQuery, failure, ranking, registry, round_score, semantic};

pub(super) async fn recommend(
    context: &FamilyContext,
    epoch: &ConfigEpoch,
    project: Uuid,
    query: &str,
    mode: &str,
    top_k: usize,
    min_similarity: f64,
) -> Value {
    if mode != "semantic" && mode != "hybrid" {
        return llm(context, epoch, project, query).await;
    }
    let limit = if mode == "hybrid" {
        top_k.saturating_mul(2)
    } else {
        top_k
    };
    let rows = semantic(
        context,
        epoch,
        project,
        SemanticQuery {
            text: query,
            top_k: limit,
            min_similarity,
            server: None,
            deadline: None,
        },
    )
    .await;
    if mode == "semantic" {
        return semantic_answer(query, mode, &rows);
    }
    if rows.is_empty() {
        return llm(context, epoch, project, query).await;
    }
    ranking::recommend(
        context,
        epoch,
        query,
        top_k,
        &rows,
        incumbent(context, epoch, project, query, top_k, &rows),
    )
    .await
}

async fn incumbent(
    context: &FamilyContext,
    epoch: &ConfigEpoch,
    project: Uuid,
    query: &str,
    top_k: usize,
    rows: &[Match],
) -> Value {
    let candidate_list = rows
        .iter()
        .map(|row| format!("- {}/{}: {}", row.server, row.tool, row.description))
        .collect::<Vec<_>>()
        .join("\n");
    let input = Map::from_iter([
        ("task_description".into(), json!(query)),
        ("candidate_list".into(), json!(candidate_list)),
        ("top_k".into(), json!(top_k)),
    ]);
    let setting = Prompt {
        key: "recommend_tools.hybrid_rerank_prompt_path",
        default: "features/recommend_hybrid",
        caller: "mcp_proxy.recommendation.hybrid_rerank",
    };
    if let Some(answer) = generate(context, epoch, project, setting, input).await
        && let Some(recommendations) = parse(&answer)
    {
        let mut emitted = BTreeSet::new();
        let recommendations: Vec<_> = recommendations
            .into_iter()
            .filter(|row| {
                pair(row).is_some_and(|(server, tool)| {
                    rows.iter()
                        .any(|candidate| candidate.server == server && candidate.tool == tool)
                        && emitted.insert((server.to_owned(), tool.to_owned()))
                })
            })
            .take(top_k)
            .collect();
        return json!({
            "success": true, "task": query, "search_mode": "hybrid",
            "recommendation": recommendations, "recommendations": recommendations,
            "semantic_candidates": rows.len(),
        });
    }
    semantic_answer(query, "hybrid_fallback", rows)
}

fn semantic_answer(query: &str, mode: &str, rows: &[Match]) -> Value {
    let recommendations: Vec<_> = rows.iter().map(semantic_row).collect();
    json!({
        "success": true, "task": query, "search_mode": mode,
        "recommendation": recommendations, "recommendations": recommendations,
        "total_results": recommendations.len(),
    })
}

pub(super) fn semantic_reason(item: &Match) -> &str {
    if item.description.is_empty() {
        "Semantically similar to query"
    } else {
        &item.description
    }
}

pub(super) fn semantic_row(item: &Match) -> Value {
    json!({"server": item.server, "tool": item.tool, "reason": semantic_reason(item),
           "similarity": round_score(item.similarity)})
}

async fn llm(context: &FamilyContext, epoch: &ConfigEpoch, project: Uuid, query: &str) -> Value {
    let Some(pool) = context.serve_pool() else {
        return failure(
            Operation::Recommend,
            query,
            "Tool recommendations are unavailable",
        );
    };
    let Ok(servers) = registry::list_runtime(&pool, project, true).await else {
        return failure(
            Operation::Recommend,
            query,
            "Tool recommendations are unavailable",
        );
    };
    let servers: Vec<_> = servers.into_iter().map(|server| server.name).collect();
    let input = Map::from_iter([
        ("task_description".into(), json!(query)),
        ("available_servers".into(), json!(servers.join(", "))),
    ]);
    let setting = Prompt {
        key: "recommend_tools.llm_prompt_path",
        default: "features/recommend_llm",
        caller: "mcp_proxy.recommendation.llm",
    };
    let Some(answer) = generate(context, epoch, project, setting, input).await else {
        return failure(Operation::Recommend, query, "LLM service is unavailable");
    };
    let mut emitted = BTreeSet::new();
    let recommendations: Vec<_> = parse(&answer)
        .unwrap_or_default()
        .into_iter()
        .filter(|row| {
            pair(row).is_some_and(|(server, tool)| {
                servers.iter().any(|visible| visible == server)
                    && emitted.insert((server.to_owned(), tool.to_owned()))
            })
        })
        .take(super::MAX_RESULTS)
        .collect();
    json!({
        "success": true, "task": query, "search_mode": "llm",
        "recommendation": recommendations, "recommendations": recommendations,
        "available_servers": servers,
    })
}

struct Prompt {
    key: &'static str,
    default: &'static str,
    caller: &'static str,
}

async fn generate(
    context: &FamilyContext,
    epoch: &ConfigEpoch,
    project: Uuid,
    setting: Prompt,
    input: Map<String, Value>,
) -> Option<String> {
    let service = context.extension::<TextGenerationService>()?;
    let pool = context.serve_pool()?;
    let key = epoch
        .active_values
        .get(setting.key)
        .and_then(Value::as_str)
        .filter(|key| !key.is_empty())
        .unwrap_or(setting.default);
    let project = project.to_string();
    let source = load_prompt(&pool, key, Some(&project)).await.ok()?;
    let templates = Templates::new();
    let prompt = source
        .render(
            &input,
            true,
            Some(&|source, values| {
                templates
                    .render(TemplateMode::Prompt, source, values)
                    .map_err(|error| error.to_string())
            }),
        )
        .ok()?;
    let active = &epoch.active_values;
    let request = TextGenerationRequest {
        prompt,
        profile: Some(
            active
                .get("recommend_tools.profile")
                .and_then(Value::as_str)
                .unwrap_or("feature_mid")
                .to_owned(),
        ),
        candidates: active
            .get("recommend_tools.candidates")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        caller: Some(setting.caller.to_owned()),
        ..TextGenerationRequest::default()
    };
    if context.config_epoch() != *epoch {
        return None;
    }
    let result = service.generate_result(request).await.ok()?;
    (context.config_epoch() == *epoch).then_some(result.text)
}

fn parse(reply: &str) -> Option<Vec<Value>> {
    let payload = reply
        .split_once("```json")
        .or_else(|| reply.split_once("```"))
        .and_then(|(_, block)| block.split_once("```"))
        .map_or(reply, |(payload, _)| payload)
        .trim();
    let mut result: Value = serde_json::from_str(payload).ok()?;
    match result.get_mut("recommendations")?.take() {
        Value::Array(rows) => Some(rows),
        _ => None,
    }
}

fn pair(row: &Value) -> Option<(&str, &str)> {
    let server = row.get("server")?.as_str()?;
    let tool = row.get("tool")?.as_str()?;
    (!server.is_empty() && !tool.is_empty()).then_some((server, tool))
}
