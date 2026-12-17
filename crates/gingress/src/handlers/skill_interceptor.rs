//! Metadata-only resolution for the native Skill hook.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fmt::{self, Write};

use gobby_core::route_family::BoxFut;
use gobby_workflows::event::{HookDecision, HookResponse};
use serde::de::{self, MapAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::seams::HandlerError;

mod catalog;
pub mod prompt;

pub use catalog::load_catalog;

/// The hook either falls back on source unavailability or propagates a handler fault.
#[derive(Debug, PartialEq, Eq)]
pub enum SkillInterceptionError {
    Unavailable,
    Handler(HandlerError),
}

impl fmt::Display for SkillInterceptionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable => formatter.write_str("Skill resolution unavailable"),
            Self::Handler(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for SkillInterceptionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Unavailable => None,
            Self::Handler(error) => Some(error),
        }
    }
}

/// Installed metadata needed for routing. Skill bodies are loaded visibly by the client.
pub struct InstalledSkill {
    pub name: String,
    pub description: String,
    pub internal: bool,
    pub metadata: Option<Value>,
}

/// Supplies project-visible skills and admitted-session menu exclusions.
pub trait SkillMetadataSource: Send + Sync {
    fn installed(
        &self,
        project: Option<Uuid>,
        require_complete: bool,
    ) -> BoxFut<'_, Result<Vec<InstalledSkill>, SkillInterceptionError>>;

    fn exclusions(
        &self,
        session: Uuid,
        project: Option<Uuid>,
    ) -> BoxFut<'_, Result<Vec<String>, HandlerError>>;
}

/// Resolve an admitted Skill request without fetching a skill body.
///
/// Composition supplies the installed catalog and a metadata-only read source.
/// Project and session coordinates come from admission, never the request payload.
pub async fn resolve_skill(
    tool_input: &Map<String, Value>,
    project: Option<&str>,
    session: Option<Uuid>,
    catalog_json: Option<&str>,
    source: Option<&dyn SkillMetadataSource>,
) -> Result<Option<HookResponse>, SkillInterceptionError> {
    let Some(raw) = tool_input.get("skill").filter(|value| truthy(value)) else {
        return Ok(None);
    };
    let raw = raw
        .as_str()
        .ok_or_else(|| handler_fault("Skill tool name must be a string"))?;
    let qualified = raw.strip_prefix("gobby:");
    let name = qualified.unwrap_or(raw);
    if name.contains(':') {
        return Ok(None);
    }
    let catalog = if name == ROUTER || qualified.is_some() {
        Some(Catalog::parse(catalog_json)?)
    } else {
        None
    };
    let project = project
        .map(Uuid::parse_str)
        .transpose()
        .map_err(|_| handler_fault("Admitted project ID is invalid"))?;
    let args = arguments(tool_input);

    if let Some(catalog) = &catalog {
        let is_router = name == ROUTER;
        if is_router || catalog.capabilities.iter().any(|item| item.name == name) {
            let request = if is_router {
                args
            } else {
                Cow::Owned(format!("{name} {args}"))
            };
            return route(catalog, &request, is_router, source, session, project)
                .await
                .map(Some);
        }
    }

    let installed = installed(source, project, false).await?;
    if let Some(skill) = lookup(&installed, name) {
        let context = with_arguments(skill_directive(skill, &args), &args);
        return Ok(Some(block(
            format!(
                "Gobby skill '{}' resolved locally — fetch it with gobby-skills",
                skill.name
            ),
            context,
        )));
    }
    let Some(catalog) = &catalog else {
        return Ok(None);
    };
    let menu = help_menu(catalog, source, session, project).await?;
    Ok(Some(block(
        "Unknown Gobby skill",
        format!(
            "Unknown Gobby skill {}.\n\n{menu}\n\nDiscover installed skills with list_skills on gobby-skills.",
            quoted(name)
        ),
    )))
}

const ROUTER: &str = "gobby";
const ROUTED: &str = "Gobby router resolved through its capability catalog";

async fn route(
    catalog: &Catalog,
    request: &str,
    operator_commands: bool,
    source: Option<&dyn SkillMetadataSource>,
    session: Option<Uuid>,
    project: Option<Uuid>,
) -> Result<HookResponse, SkillInterceptionError> {
    let (mut name, mut args) = split(request.trim());
    let explicit_skill = name.eq_ignore_ascii_case("skill");
    if explicit_skill {
        (name, args) = split(args);
    }
    if name.is_empty() || (!explicit_skill && name.eq_ignore_ascii_case("help")) {
        let menu = help_menu(catalog, source, session, project).await?;
        return Ok(block(ROUTED, menu_notice(menu)));
    }
    if !explicit_skill {
        if operator_commands && let Some(context) = operator_directive(name, args) {
            return Ok(block(ROUTED, context));
        }
        let capability_name = name.to_lowercase();
        if let Some(capability) = catalog
            .capabilities
            .iter()
            .find(|item| item.name == capability_name)
        {
            return Ok(block(ROUTED, capability_context(capability, args)));
        }
    }
    let installed = installed(source, project, false)
        .await
        .map_err(router_fault)?;
    if let Some(skill) = lookup(&installed, name) {
        return Ok(block(
            ROUTED,
            with_arguments(skill_directive(skill, args), args),
        ));
    }
    let menu = help_menu(catalog, source, session, project).await?;
    Ok(block(
        ROUTED,
        format!(
            "Unknown Gobby name {}.\n\n{}",
            quoted(name),
            menu_notice(menu)
        ),
    ))
}

fn capability_context(capability: &Capability, args: &str) -> String {
    let (command, topic_name) = split(args);
    if command.eq_ignore_ascii_case("references") {
        if let Some(topic) = capability
            .topics
            .iter()
            .find(|topic| topic.name == topic_name)
        {
            return reference_directive(&topic.path);
        }
        let menu = topic_menu(capability);
        return if topic_name.is_empty() {
            menu
        } else {
            format!(
                "Unknown {} reference {}.\n\n{menu}",
                capability.name,
                quoted(topic_name),
            )
        };
    }

    let mut context = reference_directive(&capability.overview);
    if !args.is_empty() {
        context.push_str(
            "\n\nBefore handling the original request, load every applicable topic below \
             in one get_skill(names=[\"gobby:<path>\", ...]) call. \
             Evaluate each loading condition against the request; follow every cursor to null. \
             Tool schemas remain authoritative for parameters.\n",
        );
        for (index, topic) in capability.topics.iter().enumerate() {
            if index != 0 {
                context.push('\n');
            }
            let _ = write!(context, "- {}: {}", topic.path, topic.when);
        }
    }
    with_arguments(context, args)
}

fn operator_directive(name: &str, args: &str) -> Option<String> {
    if args.is_empty()
        || args.contains(char::is_whitespace)
        || args.eq_ignore_ascii_case("references")
    {
        return None;
    }
    let tool = match name.to_ascii_lowercase().as_str() {
        "agents" => "apply_agent_definition",
        "persona" => "apply_persona",
        _ => return None,
    };
    let agent = json!(args);
    Some(format!(
        "Activate on the current session. If its schema is not leased in this context, first call \
         get_tool_schema(server_name=\"gobby-agents\", tool_name=\"{tool}\") \
         in a separate outer tool result. Then call \
         call_tool(\"gobby-agents\", \"{tool}\", {{\"agent\": {agent}}}) and report its result. \
         For an invalid name, show the eligible choices returned by the tool."
    ))
}

async fn installed(
    source: Option<&dyn SkillMetadataSource>,
    project: Option<Uuid>,
    require_complete: bool,
) -> Result<Vec<InstalledSkill>, SkillInterceptionError> {
    match source {
        Some(source) => source.installed(project, require_complete).await,
        None => Ok(Vec::new()),
    }
}

fn lookup<'a>(installed: &'a [InstalledSkill], name: &str) -> Option<&'a InstalledSkill> {
    let name = name.to_lowercase();
    installed
        .iter()
        .find(|skill| skill.name.to_lowercase() == name)
        .or_else(|| {
            let prefixed = format!("gobby-{name}");
            installed
                .iter()
                .find(|skill| skill.name.to_lowercase() == prefixed)
        })
        .or_else(|| {
            let mut matches = installed
                .iter()
                .filter(|skill| skill.name.to_lowercase().starts_with(&name));
            let first = matches.next()?;
            matches.next().is_none().then_some(first)
        })
}

async fn help_menu(
    catalog: &Catalog,
    source: Option<&dyn SkillMetadataSource>,
    session: Option<Uuid>,
    project: Option<Uuid>,
) -> Result<String, SkillInterceptionError> {
    let mut installed = installed(source, project, true)
        .await
        .map_err(router_fault)?;
    if let (Some(source), Some(session)) = (source, session) {
        let exclusions: HashSet<_> = source
            .exclusions(session, project)
            .await
            .map_err(SkillInterceptionError::Handler)?
            .into_iter()
            .collect();
        installed.retain(|skill| !exclusions.contains(&skill.name));
    }
    installed.sort_by(|left, right| left.name.cmp(&right.name));
    let capabilities = catalog
        .capabilities
        .iter()
        .map(|item| menu_entry(&item.name, &item.description));
    let names: HashSet<&str> = catalog
        .capabilities
        .iter()
        .map(|item| item.name.as_str())
        .collect();
    let standalone = installed
        .iter()
        .filter(|skill| skill.visible_in_menu())
        .map(|skill| {
            let description = if skill.description.contains("coding standards") {
                skill.description.split(':').next().unwrap_or_default()
            } else {
                &skill.description
            };
            if names.contains(skill.name.as_str()) {
                menu_entry(&format!("skill {}", skill.name), description)
            } else {
                menu_entry(&skill.name, description)
            }
        });
    Ok(format!(
        "{}\n\nInstalled standalone skills:\n{}",
        capabilities.collect::<Vec<_>>().join("\n"),
        standalone.collect::<Vec<_>>().join("\n"),
    ))
}

impl InstalledSkill {
    fn visible_in_menu(&self) -> bool {
        let flag = |key: &str, namespace: &str| {
            self.metadata.as_ref().is_some_and(|metadata| {
                metadata
                    .get(key)
                    .filter(|value| !value.is_null())
                    .or_else(|| metadata.get(namespace).and_then(|nested| nested.get(key)))
                    .is_some_and(truthy)
            })
        };
        self.name != ROUTER
            && !self.internal
            && !flag("internal", "gobby")
            && !flag("alwaysApply", "skillport")
    }
}

fn menu_entry(name: &str, description: &str) -> String {
    let mut entry = format!("- `/gobby {name}`");
    let summary = menu_description(description);
    if !summary.is_empty() {
        entry.push_str(" — ");
        entry.push_str(&summary);
    }
    entry
}

fn menu_description(description: &str) -> String {
    let description = description.replace("$gobby", "/gobby");
    let mut words = description.split_whitespace().peekable();
    let mut summary = String::new();
    let mut length = 0;
    while let Some(word) = words.next() {
        let separator = usize::from(!summary.is_empty());
        let word_len = word.chars().count();
        let final_word = word.ends_with(['.', '!', '?']) || words.peek().is_none();
        if length + separator + word_len + usize::from(!final_word) > 120 {
            summary.push('…');
            break;
        }
        if separator != 0 {
            summary.push(' ');
        }
        summary.push_str(word);
        length += separator + word_len;
        if final_word {
            break;
        }
    }
    summary
}

fn topic_menu(capability: &Capability) -> String {
    capability
        .topics
        .iter()
        .map(|topic| {
            format!(
                "- `/gobby {} references {}` — {}. Load when: {}.",
                capability.name, topic.name, topic.description, topic.when,
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn skill_directive(skill: &InstalledSkill, args: &str) -> String {
    let (level, _) = split(args.trim_start());
    let name = json!(skill.name);
    if !level.is_empty()
        && skill
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.pointer("/gobby/levels"))
            .and_then(Value::as_array)
            .is_some_and(|levels| levels.iter().any(|item| item.as_str() == Some(level)))
    {
        let level = json!(level);
        return format!(
            "Load and fully read the skill in its own outer tool result: \
             call_tool(\"gobby-skills\", \"get_skill\", {{\"name\": {name}, \"level\": {level}}}). \
             Follow page.next_cursor using only cursor until null. Then continue."
        );
    }
    format!(
        "Load and fully read the skill in its own outer tool result: \
         call_tool(\"gobby-skills\", \"get_skill\", {{\"name\":{name}}}). Then continue."
    )
}

fn reference_directive(path: &str) -> String {
    let params = json!({"names":[format!("gobby:{path}")]});
    format!(
        "Load and fully read the reference in its own outer tool result: \
         call_tool(\"gobby-skills\", \"get_skill\", {params}). \
         Follow page.next_cursor with only cursor until null; it is loaded once a \
         page.completed lists it. Then continue."
    )
}

fn arguments(tool_input: &Map<String, Value>) -> Cow<'_, str> {
    match tool_input.get("args").filter(|value| truthy(value)) {
        Some(Value::String(text)) => Cow::Borrowed(text),
        Some(Value::Bool(true)) => Cow::Borrowed("True"),
        Some(value) => Cow::Owned(value.to_string()),
        None => Cow::Borrowed(""),
    }
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|value| value != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
}

fn split(request: &str) -> (&str, &str) {
    request
        .split_once(char::is_whitespace)
        .map_or((request, ""), |(name, rest)| (name, rest.trim_start()))
}

fn quoted(value: &str) -> String {
    if value.contains('\'') {
        return json!(value).to_string();
    }
    format!("'{}'", value.escape_debug())
}

fn with_arguments(mut context: String, args: &str) -> String {
    if !args.is_empty() {
        context.push_str("\n\nUser arguments: ");
        if args.chars().any(char::is_control) {
            let _ = write!(context, "{}", json!(args));
        } else {
            context.push_str(args);
        }
    }
    context
}

fn menu_notice(mut context: String) -> String {
    context.push_str("\n\nMenus list choices only; do not execute listed operations.");
    context
}

fn block(reason: impl Into<String>, context: String) -> HookResponse {
    HookResponse {
        decision: HookDecision::Block,
        reason: Some(reason.into()),
        context: Some(context),
        ..HookResponse::default()
    }
}

fn handler_fault(message: &str) -> SkillInterceptionError {
    SkillInterceptionError::Handler(HandlerError::Handler {
        message: message.into(),
    })
}

fn router_fault(error: SkillInterceptionError) -> SkillInterceptionError {
    match error {
        SkillInterceptionError::Unavailable => {
            handler_fault("Could not read installed skill menu metadata")
        }
        other => other,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Catalog {
    version: u8,
    capabilities: Vec<Capability>,
    #[serde(default, deserialize_with = "unique_folded_skills")]
    folded_skills: HashMap<String, String>,
}

fn unique_folded_skills<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<HashMap<String, String>, D::Error> {
    struct FoldedSkillsVisitor;

    impl<'de> Visitor<'de> for FoldedSkillsVisitor {
        type Value = HashMap<String, String>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("an object with unique folded skill names")
        }

        fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
            let mut entries = HashMap::new();
            while let Some((name, destination)) = map.next_entry()? {
                if entries.insert(name, destination).is_some() {
                    return Err(de::Error::custom("duplicate folded skill name"));
                }
            }
            Ok(entries)
        }
    }

    deserializer.deserialize_map(FoldedSkillsVisitor)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Capability {
    name: String,
    description: String,
    #[serde(rename = "when")]
    condition: String,
    overview: String,
    topics: Vec<Topic>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Topic {
    name: String,
    description: String,
    when: String,
    path: String,
}

impl Catalog {
    fn parse(input: Option<&str>) -> Result<Self, SkillInterceptionError> {
        let catalog: Self = serde_json::from_str(input.ok_or(SkillInterceptionError::Unavailable)?)
            .map_err(|_| SkillInterceptionError::Unavailable)?;
        if !catalog.valid() {
            return Err(SkillInterceptionError::Unavailable);
        }
        Ok(catalog)
    }

    fn valid(&self) -> bool {
        let mut capabilities = HashSet::new();
        let mut paths = HashSet::new();
        self.version == 1
            && self.capabilities.iter().all(|item| {
                let mut topics = HashSet::new();
                valid_record(&item.name, &item.description, &item.condition)
                    && capabilities.insert(item.name.as_str())
                    && valid_path(&item.overview)
                    && paths.insert(item.overview.as_str())
                    && item.topics.iter().all(|topic| {
                        valid_record(&topic.name, &topic.description, &topic.when)
                            && topics.insert(topic.name.as_str())
                            && valid_path(&topic.path)
                            && paths.insert(topic.path.as_str())
                    })
            })
            && self.folded_skills.iter().all(|(name, destination)| {
                valid_name(name)
                    && destination
                        .strip_prefix("gobby:")
                        .is_some_and(|path| paths.contains(path))
            })
    }
}

fn valid_record(name: &str, description: &str, when: &str) -> bool {
    valid_name(name) && !description.trim().is_empty() && !when.trim().is_empty()
}

fn valid_name(name: &str) -> bool {
    name.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        && name.split('-').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        })
}

fn valid_path(path: &str) -> bool {
    path.starts_with("references/")
        && path.ends_with(".md")
        && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
        && !path.contains(|ch: char| ch.is_whitespace() || ch.is_control() || "\\:%?#".contains(ch))
}

#[cfg(test)]
#[path = "skill_interceptor/tests.rs"]
mod tests;
