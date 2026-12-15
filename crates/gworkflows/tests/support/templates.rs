use std::ops::Range;

use gobby_assets::BUNDLED;
use gobby_templates::agent_model::check_yaml;
use gobby_workflows::definitions::{EffectType, RuleEffect};
use serde_json::{Map, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Rule,
    Prompt,
}

#[derive(Debug, PartialEq, Eq)]
pub enum RenderError {
    Undefined(String),
    Security(String),
}

impl std::fmt::Display for RenderError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Undefined(detail) => write!(formatter, "UndefinedError: {detail}"),
            Self::Security(detail) => write!(formatter, "SecurityError: {detail}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegexFilter {
    Search,
    Replace,
}

#[derive(Debug, PartialEq, Eq)]
pub struct LiteralPattern {
    pub filter: RegexFilter,
    pub pattern: String,
    pub literal_span: Range<usize>,
}

pub trait Templates {
    fn render(
        &self,
        mode: Mode,
        source: &str,
        context: &Map<String, Value>,
    ) -> Result<String, RenderError>;

    fn compile(&self, mode: Mode, source: &str) -> Result<(), String>;

    fn literal_patterns(&self, source: &str) -> Result<Vec<LiteralPattern>, String>;
}

pub fn subject() -> impl Templates {
    ProductionTemplates(gobby_workflows::templates::Templates::new())
}

struct ProductionTemplates(gobby_workflows::templates::Templates);

fn production_mode(mode: Mode) -> gobby_workflows::templates::TemplateMode {
    match mode {
        Mode::Rule => gobby_workflows::templates::TemplateMode::Rule,
        Mode::Prompt => gobby_workflows::templates::TemplateMode::Prompt,
    }
}

impl Templates for ProductionTemplates {
    fn render(
        &self,
        mode: Mode,
        source: &str,
        context: &Map<String, Value>,
    ) -> Result<String, RenderError> {
        use gobby_workflows::templates::RenderError as Production;
        self.0
            .render(production_mode(mode), source, context)
            .map_err(|error| match error {
                Production::Undefined(detail) => RenderError::Undefined(detail),
                Production::Security(detail) => RenderError::Security(detail),
                other => panic!("render error outside the tested classes: {other}"),
            })
    }

    fn compile(&self, mode: Mode, source: &str) -> Result<(), String> {
        self.0
            .compile(production_mode(mode), source)
            .map_err(|error| error.to_string())
    }

    fn literal_patterns(&self, source: &str) -> Result<Vec<LiteralPattern>, String> {
        use gobby_workflows::templates::RegexFilter as Production;
        gobby_workflows::templates::Templates::literal_patterns(source)
            .map(|literals| {
                literals
                    .into_iter()
                    .map(|literal| LiteralPattern {
                        filter: match literal.filter {
                            Production::Search => RegexFilter::Search,
                            Production::Replace => RegexFilter::Replace,
                        },
                        pattern: literal.pattern,
                        literal_span: literal.literal_span,
                    })
                    .collect()
            })
            .map_err(|error| error.to_string())
    }
}

fn is_template(text: &str) -> bool {
    text.contains("{{") || text.contains("{%")
}

/// The rule effect fields Python passes through the workflow renderer.
pub fn effect_templates(effect: &RuleEffect) -> Vec<&str> {
    let mut templates = Vec::new();
    match effect.effect_type {
        EffectType::Block => templates.extend(effect.reason.as_deref()),
        EffectType::InjectContext | EffectType::SetDisplayContent => {
            templates.extend(effect.template.as_deref());
        }
        EffectType::Observe => templates.extend(effect.message.as_deref()),
        EffectType::SetVariable => {
            templates.extend(effect.value.as_str().filter(|value| value.contains("{{")));
        }
        EffectType::McpCall => {
            if let Some(arguments) = &effect.arguments {
                templates.extend(arguments.values().filter_map(Value::as_str));
            }
        }
        EffectType::RewriteInput | EffectType::SetPermissionResponse => {
            if let Some(updates) = &effect.input_updates {
                for value in updates.values() {
                    nested_strings(value, &mut templates);
                }
            }
            if effect.effect_type == EffectType::SetPermissionResponse
                && let Some(permissions) = &effect.updated_permissions
            {
                for value in permissions.iter().flat_map(Map::values) {
                    nested_strings(value, &mut templates);
                }
            }
        }
        EffectType::SetWatchPaths => {
            if let Some(paths) = &effect.watch_paths {
                templates.extend(paths.iter().map(String::as_str));
            }
        }
        EffectType::SetWorktreePath => templates.extend(effect.worktree_path.as_deref()),
        EffectType::SetElicitation => {
            if let Some(content) = &effect.elicitation_content {
                for value in content.values() {
                    nested_strings(value, &mut templates);
                }
            }
            templates.extend(effect.elicitation_error.as_deref());
        }
        EffectType::SetRetry
        | EffectType::LoadSkill
        | EffectType::RunCommand
        | EffectType::ProxyHook
        | EffectType::SetToolScope => {}
    }
    templates.retain(|text| is_template(text));
    templates
}

fn nested_strings<'a>(value: &'a Value, output: &mut Vec<&'a str>) {
    match value {
        Value::String(text) => output.push(text),
        Value::Array(items) => {
            for item in items {
                nested_strings(item, output);
            }
        }
        Value::Object(fields) => {
            for value in fields.values() {
                nested_strings(value, output);
            }
        }
        _ => {}
    }
}

pub fn bundled_agent_templates() -> Vec<(&'static str, &'static str, String)> {
    let mut templates = Vec::new();
    for (path, bytes) in BUNDLED.under("workflows/agents") {
        if !path.ends_with(".yaml") {
            continue;
        }
        let text = std::str::from_utf8(bytes).expect("agent YAML is UTF-8");
        let agent = check_yaml(text).unwrap_or_else(|error| panic!("{path}: {error:?}"));
        for field in ["persona", "agent"] {
            if let Some(source) = agent.normalized()["prompts"][field]
                .as_str()
                .filter(|text| is_template(text))
            {
                templates.push((path, field, source.to_owned()));
            }
        }
    }
    templates
}
