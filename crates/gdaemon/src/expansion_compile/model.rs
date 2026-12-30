use anyhow::{Context, Result, ensure};
use gobby_ai::llm::{GenerationError, TextGenerationRequest, TextGenerationService};
use gobby_core::family::ConfigEpoch;
use gobby_core::postgres_pool::Pool;
use gobby_plans::expansion::{normalize_model_spec, validate_compiled_spec};
use gobby_plans::expansion_runs::ExpansionRun;
use gobby_templates::prompt_loader::load_prompt;
use gobby_workflows::templates::Templates;
use serde_json::{Value, json};
use tokio::sync::watch;

use super::inputs::{Agents, ParentTask};
use super::prompt::render_compile_prompt;

const FEATURE: &str = "gobby-tasks.expansion.";

pub(super) fn check_enabled(epoch: &ConfigEpoch) -> Result<()> {
    ensure!(
        epoch
            .active_values
            .get("gobby-tasks.expansion.enabled")
            .and_then(Value::as_bool)
            != Some(false),
        "task expansion is disabled"
    );
    Ok(())
}

pub(super) struct ModelContext<'a> {
    pub epoch: &'a ConfigEpoch,
    pub repository: &'a str,
}

pub(super) async fn compile_model(
    pool: &Pool,
    generation: &TextGenerationService,
    context: ModelContext<'_>,
    run: &ExpansionRun,
    parent: &ParentTask,
    agents: &Agents,
    cancelled: watch::Receiver<bool>,
) -> Result<Value> {
    let setting = |key: &str| context.epoch.active_values.get(&format!("{FEATURE}{key}"));
    let user_key = setting("prompt_path")
        .and_then(Value::as_str)
        .filter(|key| !key.is_empty())
        .unwrap_or("expansion/user");
    let system_key = setting("system_prompt_path")
        .and_then(Value::as_str)
        .filter(|key| !key.is_empty())
        .unwrap_or("expansion/system");
    let project = run.project_id.to_string();
    let user_prompt = load_prompt(pool, user_key, Some(&project)).await?;
    let system_prompt = load_prompt(pool, system_key, Some(&project)).await?;
    let values = json!({
        "task_id": parent.id,
        "title": parent.title,
        "description": parent.description,
        "tdd_mode": true,
        "context_str": context.repository,
        "research_str": "",
    });
    let context = values
        .as_object()
        .context("missing expansion prompt context")?;
    let templates = Templates::new();
    let candidates = setting("candidates")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut request = TextGenerationRequest {
        prompt: render_compile_prompt(&templates, &user_prompt, context)?,
        system_prompt: Some(render_compile_prompt(&templates, &system_prompt, context)?),
        profile: Some(
            setting("profile")
                .and_then(Value::as_str)
                .unwrap_or("feature_high")
                .to_owned(),
        ),
        total_timeout_seconds: Some(setting("timeout").and_then(Value::as_f64).unwrap_or(300.0)),
        caller: Some("tasks.expansion.compile".to_owned()),
        candidates,
        ..TextGenerationRequest::default()
    };
    apply_override(&mut request, run.provider.as_deref(), run.model.as_deref())?;
    let parent_id = parent.id.to_string();
    let normalize = |raw: &Value| {
        normalize_model_spec(
            raw,
            &parent_id,
            &parent.title,
            &parent.description,
            None,
            |task| {
                agents.select(
                    task["category"].as_str().unwrap_or("code"),
                    task["implementation_domain"].as_str(),
                    task["assigned_agent"].as_str(),
                )
            },
        )
    };
    let output = generation
        .generate_json_checked_with_cancellation(request, cancelled, |raw| {
            let compiled = normalize(&Value::Object(raw.clone()))?;
            let check = validate_compiled_spec(&compiled);
            if check["valid"] == true {
                Ok(())
            } else {
                Err("compiled expansion spec failed validation".to_owned())
            }
        })
        .await
        .map_err(|error| match error {
            GenerationError::Unavailable(reason) => anyhow::anyhow!("{}", reason.message()),
            GenerationError::Rejected(message) | GenerationError::ReasoningRejected(message) => {
                anyhow::anyhow!("{message}")
            }
            GenerationError::Failed(_) => anyhow::anyhow!("expansion model generation failed"),
        })?;
    normalize(&Value::Object(output)).map_err(anyhow::Error::msg)
}

fn apply_override(
    request: &mut TextGenerationRequest,
    provider: Option<&str>,
    model: Option<&str>,
) -> Result<()> {
    let provider = provider.filter(|value| !value.is_empty());
    let model = model.filter(|value| !value.is_empty());
    if provider.is_none() && model.is_none() {
        return Ok(());
    }
    let pairs = || {
        request.candidates.iter().filter_map(|entry| {
            entry
                .as_str()
                .or_else(|| entry["candidate"].as_str())?
                .split_once('/')
        })
    };
    let (first, _) = pairs()
        .next()
        .context("no expansion candidates configured")?;
    let provider = provider.unwrap_or(first);
    let model = match model {
        Some(model) => model,
        None => pairs()
            .find_map(|(name, model)| (name == provider).then_some(model))
            .with_context(|| {
                format!("no expansion candidate configured for provider {provider:?}")
            })?,
    };
    request.provider = Some(provider.to_owned());
    request.model = Some(model.to_owned());
    request.candidates.clear();
    Ok(())
}
