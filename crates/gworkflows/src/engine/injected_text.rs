//! The text a rule's tool call injects: the discovery format (src/gobby/hooks/dispatchers/mcp.py:
//! 150-256), the memory index (src/gobby/memory/surface_format.py), the review lesson guidance
//! (src/gobby/review_learning/guidance.py) and the empty-payload test
//! (src/gobby/workflows/engine/delivery_formatting.py:20-29). Pure: no read, no write, no log.
//!
//! A shape Python raises on is [`Malformed`]. So is a list or an object where Python prints text:
//! Python would print its `repr`, and our own tools never return one there.

use std::fmt;

use gobby_core::json::{Json as CoreJson, indent::dumps2, python_float_repr};
use serde_json::{Map, Value as Json};

use crate::condition::helpers::instruction_requirements::{
    fetch_directive, parse_instruction_requirement,
};
use crate::condition::value::is_space;

/// How many characters of a memory's content or rationale the index shows.
const LEAD_CHARS: usize = 160;
const INDEX_INSTRUCTION: &str =
    "Fetch full text before acting on a match: gobby-memory:get_memory(memory_id=\"<id>\")";
/// The lesson fields that make a lesson worth showing.
const ACTIONABLE_FIELDS: [&str; 4] = ["do", "avoid", "principle", "prevention"];

/// A result of a shape Python's formatter raises on. It names the tool and never quotes the
/// payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Malformed {
    pub tool: String,
}

impl fmt::Display for Malformed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "the {} result has a shape the formatter cannot render",
            self.tool
        )
    }
}

impl std::error::Error for Malformed {}

type Text<T> = Result<T, Malformed>;

/// `format_discovery_result({"tool": tool, "result": result})`.
pub fn discovery_text(tool: &str, result: &Json) -> Text<String> {
    let blank = Json::Object(Map::new());
    let result = if truthy(result) { result } else { &blank };
    let fields = Fields { tool };
    match tool {
        "list_mcp_servers" => fields.servers(result),
        "list_tools" => fields.tools(result),
        "get_tool_schema" => fields.schema(result),
        "recall_review_lessons_for_files" => {
            let lessons = fields.get(result, "lessons")?.unwrap_or(&Json::Null);
            if !truthy(lessons) {
                return Ok(String::new());
            }
            let lessons = fields.objects(lessons)?;
            review_guidance(tool, &lessons, "matched file")
        }
        "search_skills" => fields.skills(result),
        "list_hubs" => fields.hubs(result),
        "get_skill_file" => fields.skill_file(result),
        "get_skill" => fields.skill(result),
        _ => Ok(format!(
            "**{tool} result:**\n```json\n{}\n```",
            dumps2(&CoreJson::from(result))
        )),
    }
}

/// `format_memory_index(trigger, memories)`; `tool` names the error.
pub fn memory_index(tool: &str, trigger: &str, memories: &[Map<String, Json>]) -> Text<String> {
    if memories.is_empty() {
        return Ok(String::new());
    }
    let fields = Fields { tool };
    let mut lines = vec![format!("<memory-index trigger=\"{trigger}\">")];
    for (rank, memory) in memories.iter().enumerate() {
        let id: String = fields
            .or_text(memory.get("id"), "")?
            .chars()
            .take(8)
            .collect();
        let kind = fields.or_text(memory.get("type"), "memory")?;
        let searches = fields
            .or_text(memory.get("search_via"), "unknown")?
            .replace('|', "+");
        let updated: String = fields
            .or_text(memory.get("updated_at"), "")?
            .chars()
            .take(10)
            .collect();
        let updated = if updated.is_empty() {
            "unknown".to_owned()
        } else {
            updated
        };
        let content = lead(&fields.or_text(memory.get("content"), "")?);
        let mut line = format!(
            "{}. {id} [{kind}; {searches}; updated {updated}] {content}",
            rank + 1
        );
        if let Some(rationale) = memory.get("rationale").filter(|value| truthy(value)) {
            line = format!("{line} | when: {}", lead(&fields.text(rationale)?));
        }
        lines.push(line);
    }
    lines.push(INDEX_INSTRUCTION.to_owned());
    lines.push("</memory-index>".to_owned());
    Ok(lines.join("\n"))
}

/// `format_review_lesson_guidance(lessons, scope_label=label)`; `tool` names the error.
pub fn review_guidance(tool: &str, lessons: &[Map<String, Json>], label: &str) -> Text<String> {
    let fields = Fields { tool };
    let mut lines = vec!["<review-guidance>".to_owned()];
    for lesson in lessons {
        if !fields.actionable(lesson)? {
            continue;
        }
        let path = ["matched_file_path", "evidence_path"]
            .iter()
            .find_map(|key| lesson.get(*key).filter(|value| truthy(value)))
            .map_or_else(|| Ok(label.to_owned()), |value| fields.text(value))?;
        let pattern = fields.or_text(lesson.get("pattern_id"), "review-lesson")?;
        lines.push(format!("- {path} [{pattern}]"));

        let principle = lesson.get("principle");
        let do_text = if lesson.contains_key("do") {
            lesson.get("do")
        } else {
            lesson
                .get("prevention")
                .filter(|value| truthy(value))
                .or(principle)
        };
        let avoid = lesson.get("avoid");
        for (name, value) in [("Do", do_text), ("Avoid", avoid)] {
            if let Some(value) = value.filter(|value| truthy(value)) {
                lines.push(format!("  {name}: {}", trim_terminal(&fields.text(value)?)));
            }
        }
        if let Some(value) = principle.filter(|value| truthy(value) && principle != do_text) {
            lines.push(format!(
                "  Principle: {}",
                trim_terminal(&fields.text(value)?)
            ));
        }
    }
    if lines.len() == 1 {
        return Ok(String::new());
    }
    lines.push("</review-guidance>".to_owned());
    Ok(lines.join("\n"))
}

/// `_is_empty_inject_payload(result)`.
pub fn empty_payload(result: &Json) -> bool {
    let Json::Object(result) = result else {
        return !truthy(result);
    };
    for key in ["messages", "memories", "lessons", "results", "items"] {
        if let Some(Json::Array(items)) = result.get(key) {
            return items.is_empty();
        }
    }
    match result.get("count") {
        Some(Json::Bool(count)) => !count,
        Some(Json::Number(count)) => count.as_i64() == Some(0) || count.as_u64() == Some(0),
        _ => false,
    }
}

/// `str(value or fallback)` as the formatters print it; `tool` names the error.
pub(crate) fn or_text(tool: &str, value: Option<&Json>, fallback: &str) -> Text<String> {
    Fields { tool }.or_text(value, fallback)
}

/// Python's truth value of a JSON value.
pub(crate) fn truthy(value: &Json) -> bool {
    match value {
        Json::Null => false,
        Json::Bool(value) => *value,
        Json::Number(number) => number.as_f64().is_some_and(|number| number != 0.0),
        Json::String(text) => !text.is_empty(),
        Json::Array(items) => !items.is_empty(),
        Json::Object(entries) => !entries.is_empty(),
    }
}

/// The formatters' field access, which reports a shape Python raises on for `tool`.
struct Fields<'t> {
    tool: &'t str,
}

impl Fields<'_> {
    fn malformed(&self) -> Malformed {
        Malformed {
            tool: self.tool.to_owned(),
        }
    }

    /// `value.get(key)`: `AttributeError` unless `value` is an object.
    fn get<'v>(&self, value: &'v Json, key: &str) -> Text<Option<&'v Json>> {
        value
            .as_object()
            .map(|entries| entries.get(key))
            .ok_or_else(|| self.malformed())
    }

    /// `entry.get(key, [])`: a missing key is an empty list.
    fn list(&self, value: &Json, key: &str) -> Text<Json> {
        Ok(self
            .get(value, key)?
            .cloned()
            .unwrap_or_else(|| Json::Array(Vec::new())))
    }

    /// The items `for item in value` visits: a list's items, a string's characters, an object's
    /// keys. Anything else is not iterable.
    fn items(&self, value: &Json) -> Text<Vec<Json>> {
        match value {
            Json::Array(items) => Ok(items.clone()),
            Json::String(text) => Ok(text.chars().map(|ch| Json::String(ch.into())).collect()),
            Json::Object(entries) => Ok(entries.keys().cloned().map(Json::String).collect()),
            _ => Err(self.malformed()),
        }
    }

    /// The items of `value`, each of which must be an object, as `item.get(...)` requires.
    fn objects(&self, value: &Json) -> Text<Vec<Map<String, Json>>> {
        self.items(value)?
            .into_iter()
            .map(|item| match item {
                Json::Object(entries) => Ok(entries),
                _ => Err(self.malformed()),
            })
            .collect()
    }

    /// `str(value)` for a scalar; a list or an object is malformed (decision 4).
    fn text(&self, value: &Json) -> Text<String> {
        match value {
            Json::Null => Ok("None".to_owned()),
            Json::Bool(true) => Ok("True".to_owned()),
            Json::Bool(false) => Ok("False".to_owned()),
            Json::Number(number) => Ok(number_text(number)),
            Json::String(text) => Ok(text.clone()),
            Json::Array(_) | Json::Object(_) => Err(self.malformed()),
        }
    }

    /// `str(entry.get(key, fallback))`: a missing key takes `fallback`; a present `null` is `None`.
    fn get_text(&self, value: Option<&Json>, fallback: &str) -> Text<String> {
        value.map_or_else(|| Ok(fallback.to_owned()), |value| self.text(value))
    }

    /// `str(entry.get(key) or fallback)`.
    fn or_text(&self, value: Option<&Json>, fallback: &str) -> Text<String> {
        self.get_text(value.filter(|value| truthy(value)), fallback)
    }

    fn actionable(&self, lesson: &Map<String, Json>) -> Text<bool> {
        for field in ACTIONABLE_FIELDS {
            if !self
                .or_text(lesson.get(field), "")?
                .trim_matches(is_space)
                .is_empty()
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn servers(&self, result: &Json) -> Text<String> {
        let servers = self.list(result, "servers")?;
        let mut lines = vec!["**Available MCP Servers:**".to_owned()];
        for server in self.items(&servers)? {
            match &server {
                Json::String(name) => lines.push(format!("- {name}")),
                Json::Object(entries) => lines.push(self.named_state(entries)?),
                _ => {}
            }
        }
        let issues = match self.get(result, "issues")?.filter(|value| truthy(value)) {
            Some(issues) => self.items(issues)?,
            None => Vec::new(),
        };
        if !issues.is_empty() {
            lines.push(String::new());
            lines.push("**MCP Server Issues:**".to_owned());
            for issue in issues {
                if let Json::Object(entries) = &issue {
                    lines.push(self.named_state(entries)?);
                }
            }
        }
        Ok(lines.join("\n"))
    }

    fn named_state(&self, entries: &Map<String, Json>) -> Text<String> {
        Ok(format!(
            "- {} ({})",
            self.text(entries.get("name").unwrap_or(&Json::Null))?,
            self.get_text(entries.get("state"), "unknown")?
        ))
    }

    fn tools(&self, result: &Json) -> Text<String> {
        let tools = self.list(result, "tools")?;
        let server = self.get_text(self.get(result, "server_name")?, "")?;
        let mut lines = vec![format!("**Tools on {server}:**")];
        for tool in self.objects(&tools)? {
            lines.push(format!(
                "- {}: {}",
                self.get_text(tool.get("name"), "unknown")?,
                self.get_text(tool.get("brief"), "")?
            ));
        }
        Ok(lines.join("\n"))
    }

    fn schema(&self, result: &Json) -> Text<String> {
        let blank = Json::Object(Map::new());
        let tool = self.get(result, "tool")?.unwrap_or(&blank);
        let schema = self.get(tool, "inputSchema")?.unwrap_or(&blank);
        let name = self.get_text(self.get(tool, "name")?, "")?;
        let description = self.get_text(self.get(tool, "description")?, "")?;
        Ok(format!(
            "**Schema for {name}:**\n{description}\n```json\n{}\n```",
            dumps2(&CoreJson::from(schema))
        ))
    }

    fn skills(&self, result: &Json) -> Text<String> {
        let results = self.get(result, "results")?.unwrap_or(&Json::Null);
        if !truthy(results) {
            return Ok(String::new());
        }
        let mut lines = vec!["<available-skills>".to_owned()];
        for skill in self.objects(results)? {
            let name = self.get_text(skill.get("skill_name"), "unknown")?;
            let score = self.score(skill.get("score"))?;
            match skill.get("description").filter(|value| truthy(value)) {
                Some(description) => lines.push(format!(
                    "- **{name}**: {} (relevance: {score})",
                    self.text(description)?
                )),
                None => lines.push(format!("- **{name}** (relevance: {score})")),
            }
        }
        lines.push(String::new());
        lines.push("Load a skill: get_skill(name=\"skill-name\") on gobby-skills".to_owned());
        lines.push(
            "Search skill hubs for more: search_hub(query=\"...\") on gobby-skills, \
             then install_skill(source=\"hub:slug\") to use"
                .to_owned(),
        );
        lines.push("</available-skills>".to_owned());
        Ok(lines.join("\n"))
    }

    /// `f"{score:.2f}"`: a number or a bool; anything else raises.
    fn score(&self, score: Option<&Json>) -> Text<String> {
        match score {
            None => Ok("0.00".to_owned()),
            Some(Json::Bool(value)) => Ok(format!("{:.2}", f64::from(u8::from(*value)))),
            Some(Json::Number(number)) => number
                .as_f64()
                .map(|number| format!("{number:.2}"))
                .ok_or_else(|| self.malformed()),
            Some(_) => Err(self.malformed()),
        }
    }

    fn hubs(&self, result: &Json) -> Text<String> {
        let hubs = self.list(result, "hubs")?;
        let mut lines = vec!["<available-skill-hubs>".to_owned()];
        for hub in self.objects(&hubs)? {
            lines.push(format!(
                "- {} ({}, auth: {})",
                self.get_text(hub.get("name"), "unknown")?,
                self.get_text(hub.get("type"), "unknown")?,
                self.hub_auth(&hub)?
            ));
        }
        if !truthy(&hubs) {
            lines.push("- none configured".to_owned());
        }
        lines.push(String::new());
        lines.push(
            "Search hubs: search_hub(query=\"...\", hub_name=\"optional\") on gobby-skills"
                .to_owned(),
        );
        lines.push("</available-skill-hubs>".to_owned());
        Ok(lines.join("\n"))
    }

    /// `_format_hub_auth_status(hub)`.
    fn hub_auth(&self, hub: &Map<String, Json>) -> Text<String> {
        Ok(match hub.get("auth_required") {
            Some(Json::Bool(true)) => {
                if hub.get("auth_configured") == Some(&Json::Bool(true)) {
                    "configured".to_owned()
                } else {
                    match hub.get("auth_key_name").filter(|value| truthy(value)) {
                        Some(key) => format!("missing {}", self.text(key)?),
                        None => "required".to_owned(),
                    }
                }
            }
            Some(Json::Bool(false)) => "not required".to_owned(),
            _ => "unknown".to_owned(),
        })
    }

    /// `result.get(key) or result.get("result", {}).get(key) or {}`.
    fn nested<'v>(&self, result: &'v Json, key: &str) -> Text<Option<&'v Json>> {
        if let Some(value) = self.get(result, key)?.filter(|value| truthy(value)) {
            return Ok(Some(value));
        }
        match self.get(result, "result")? {
            None => Ok(None),
            Some(inner) => Ok(self.get(inner, key)?.filter(|value| truthy(value))),
        }
    }

    fn skill_file(&self, result: &Json) -> Text<String> {
        let Some(file) = self.nested(result, "file")? else {
            return Ok(String::new());
        };
        let (Some(Json::String(name)), Some(Json::String(path))) =
            (self.get(file, "skill_name")?, self.get(file, "path")?)
        else {
            return Ok(String::new());
        };
        let identity = format!("{name}:{path}");
        Ok(match parse_instruction_requirement(&identity) {
            Ok(_) => fetch_directive(&identity),
            Err(_) => String::new(),
        })
    }

    fn skill(&self, result: &Json) -> Text<String> {
        let Some(skill) = self.nested(result, "skill")? else {
            return Ok(String::new());
        };
        match self.get(skill, "name")? {
            None => Ok(String::new()),
            Some(Json::String(name)) if name == "unknown" => Ok(String::new()),
            Some(Json::String(name)) => Ok(fetch_directive(name)),
            Some(_) => Err(self.malformed()),
        }
    }
}

/// `str(number)`: an integer's digits, a float as Python's `repr`.
fn number_text(number: &serde_json::Number) -> String {
    if number.is_f64() {
        number
            .as_f64()
            .map_or_else(|| number.to_string(), python_float_repr)
    } else {
        number.to_string()
    }
}

/// `_lead(value)`: one line, cut to [`LEAD_CHARS`] only between words.
fn lead(text: &str) -> String {
    let text = words(text);
    if text.chars().count() <= LEAD_CHARS {
        return text;
    }
    let prefix: Vec<char> = text.chars().take(LEAD_CHARS - 1).collect();
    match prefix.iter().rposition(|ch| *ch == ' ') {
        None | Some(0) => "…".to_owned(),
        Some(boundary) => format!("{}…", prefix[..boundary].iter().collect::<String>()),
    }
}

/// `" ".join(text.split())`.
fn words(text: &str) -> String {
    text.split(is_space)
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// `_trim_terminal(value)`.
fn trim_terminal(text: &str) -> String {
    words(text).trim_end_matches('.').to_owned()
}
