//! Dormant BeforeAgent skill hint handling.

use std::collections::HashSet;
use std::sync::LazyLock;

use gobby_core::json::{Json, quote};
use gobby_core::route_family::BoxFut;
use gobby_runtime::pystr::{lower, str_of, strip};
use gobby_workflows::event::HookResponse;
use regex::Regex;
use serde_json::Value;
use uuid::Uuid;

use crate::seams::HandlerError;

mod hub;
pub use hub::HubSkillHintSource;

const THRESHOLD: f64 = 0.7;
// Python's \w for strings consists of Unicode letters and numbers plus underscore.
static WORDS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\p{L}\p{N}_]+").expect("constant word pattern"));

/// Trigger fields from an installed, enabled skill.
pub struct InstalledSkillTriggers {
    pub name: String,
    pub triggers: Vec<String>,
    pub metadata: Option<Value>,
}

/// Installed skills and prompt rendering available to the BeforeAgent handler.
pub trait SkillHintSource: Send + Sync {
    fn installed_skills(
        &self,
        project: Option<Uuid>,
    ) -> BoxFut<'_, Result<Vec<InstalledSkillTriggers>, HandlerError>>;

    fn render_hint<'a>(
        &'a self,
        project: Option<Uuid>,
        skill_name: &'a str,
    ) -> BoxFut<'a, Result<String, HandlerError>>;
}

/// Add the strongest available skill hint to a BeforeAgent response.
pub async fn add_skill_prompt_hint(
    source: &dyn SkillHintSource,
    project: Option<Uuid>,
    prompt: &str,
    intercepted: bool,
    response: &mut HookResponse,
) {
    let prompt = strip(prompt);
    if intercepted || prompt.is_empty() || prompt.starts_with(['/', '$']) {
        return;
    }
    let installed = match source.installed_skills(project).await {
        Ok(skills) => skills,
        Err(error) => {
            tracing::debug!(%error, "Could not read installed skill triggers");
            return;
        }
    };
    let Some(name) = best_match(&installed, prompt) else {
        return;
    };
    let hint = match source.render_hint(project, name).await {
        Ok(text) => text,
        Err(error) => {
            tracing::debug!(%error, "Could not render the skill hint, using fallback");
            let name = quote(name, true);
            format!(
                "Relevant skill available. Load and fully read the skill in its own outer tool result: \
                 call_tool(\"gobby-skills\", \"get_skill\", {{\"name\":{name}}}). Then continue."
            )
        }
    };
    response.add_context([("skill_suggestions".into(), hint)], false);
}

fn best_match<'a>(installed: &'a [InstalledSkillTriggers], prompt: &str) -> Option<&'a str> {
    let prompt = lower(prompt);
    let prompt_words: HashSet<_> = WORDS.find_iter(&prompt).map(|word| word.as_str()).collect();
    let mut best = None;
    let mut best_score = 0.0;
    for skill in installed {
        let text = trigger_text(skill);
        let words: HashSet<_> = WORDS.find_iter(&text).map(|word| word.as_str()).collect();
        if words.is_empty() {
            continue;
        }
        let overlap = words.intersection(&prompt_words).count();
        let score = overlap as f64 / words.len() as f64;
        if score >= THRESHOLD && score > best_score {
            best = Some(skill.name.as_str());
            best_score = score;
        }
    }
    best
}

fn trigger_text(skill: &InstalledSkillTriggers) -> String {
    let mut text = skill.triggers.join(" ");
    match skill
        .metadata
        .as_ref()
        .and_then(|data| data.pointer("/gobby/triggers"))
    {
        Some(Value::String(triggers)) => {
            text.push(' ');
            text.push_str(triggers);
        }
        Some(Value::Array(triggers)) => {
            for trigger in triggers {
                text.push(' ');
                text.push_str(&str_of(&Json::from(trigger)));
            }
        }
        _ => {}
    }
    lower(&text)
}

#[cfg(test)]
mod tests;
