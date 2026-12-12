//! The identities of skills and their references, and what a skill-loading step's refusal says
//! about the ones still to load (`src/gobby/workflows/engine/skill_load_guidance.py`).

use std::sync::LazyLock;

use gobby_core::json::quote;
use gobby_runtime::pystr;
use regex::Regex;
use serde_json::{Map, Value};

use crate::normalize::pyre::py_isspace;

use super::step_tools::{ActiveStep, StepRules, ToolList};

const SKILLS_SERVER: &str = "gobby-skills";
const REQUIRED_SKILLS: &str = "required_skills";
const LIST_VARIABLES: [&str; 2] = [REQUIRED_SKILLS, "additional_skills"];

// Python's `\s` also matches the separators U+001C to U+001F.
static TARGET_NAME: LazyLock<Regex> =
    LazyLock::new(|| pattern(r#"tool_input\.name[\s\x1c-\x1f]*==[\s\x1c-\x1f]*['"]([^'"]+)['"]"#));
static TARGET_PATH: LazyLock<Regex> =
    LazyLock::new(|| pattern(r#"tool_input\.path[\s\x1c-\x1f]*==[\s\x1c-\x1f]*['"]([^'"]+)['"]"#));
static OR_CLAUSE: LazyLock<Regex> = LazyLock::new(|| pattern(r"[\s\x1c-\x1f]+or[\s\x1c-\x1f]+"));
static LOADED_LITERAL: LazyLock<Regex> =
    LazyLock::new(|| pattern(r#"skill_loaded\([\s\x1c-\x1f]*['"]([^'"]+)['"][\s\x1c-\x1f]*\)"#));
/// Python's second alternative, `.get('name')`, never matches: its first one takes `get`.
static LIST_VARIABLE: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"vars\.([A-Za-z_][A-Za-z0-9_]*)"));

fn pattern(text: &str) -> Regex {
    Regex::new(text).expect("the pattern is a valid literal")
}

/// `parse_instruction_requirement(value).identity` (skills/instruction_requirements.py:22-41):
/// the identity, which equals `value` when valid, and whether it names a reference.
pub(super) fn instruction_identity(value: &str) -> Option<(String, bool)> {
    let (skill, path) = match value.split_once(':') {
        Some((skill, path)) => (skill, Some(path)),
        None => (value, None),
    };
    if !valid_skill_name(skill) {
        return None;
    }
    let Some(path) = path else {
        return Some((skill.to_owned(), false));
    };
    let parts: Vec<&str> = path.split('/').collect();
    if parts.len() < 2
        || parts[0] != "references"
        || !path.ends_with(".md")
        || parts.iter().any(|part| matches!(*part, "" | "." | ".."))
        || path.contains(['\\', ':', '%', '?', '#'])
        || path.chars().any(|ch| py_isspace(ch) || (ch as u32) < 32)
    {
        return None;
    }
    Some((format!("{skill}:{path}"), true))
}

/// `NAME_PATTERN.fullmatch(name)` for `^[a-z][a-z0-9]*(-[a-z0-9]+)*$`
/// (skills/validator.py:25).
fn valid_skill_name(name: &str) -> bool {
    name.starts_with(|ch: char| ch.is_ascii_lowercase())
        && !name.ends_with('-')
        && !name.contains("--")
        && name
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
}

/// What a skill-loading step adds to an allowlist refusal: the bare call that opens it, and the
/// guidance after the detail. Both are empty in any other step.
pub(super) fn refusal_text(step: &ActiveStep, session: &Map<String, Value>) -> (String, String) {
    if !loads_skills(&step.rules) {
        return (String::new(), String::new());
    }
    let variables = Variables {
        session,
        instance: &step.variables,
    };
    let (targets, declared) = unloaded_targets(&step.rules, &variables);
    let directive = if !targets.is_empty() {
        directive(&targets)
    } else if declared {
        "All skills declared for this step are loaded. Continue after it advances.".to_owned()
    } else {
        single_directive("<skill-name>")
    };
    (
        lead(&targets),
        format!("\nDuring this skill-loading step:\n{directive}"),
    )
}

fn loads_skills(rules: &StepRules) -> bool {
    let named = rules.name.starts_with("load_") && rules.name.contains("skill");
    named
        && match &rules.allowed_mcp_tools {
            ToolList::All => true,
            ToolList::Only(allowed) => allowed.iter().any(|tool| {
                tool == "gobby-skills:get_skill" || tool == "gobby-skills:get_skill_file"
            }),
        }
}

/// The session's variables under the step instance's.
struct Variables<'a> {
    session: &'a Map<String, Value>,
    instance: &'a Map<String, Value>,
}

impl<'a> Variables<'a> {
    /// The list held under `name`, or an empty one when it holds anything else.
    fn list(&self, name: &str) -> &'a [Value] {
        self.instance
            .get(name)
            .or_else(|| self.session.get(name))
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    fn texts(&self, name: &str) -> impl Iterator<Item = &'a str> {
        self.list(name).iter().filter_map(Value::as_str)
    }

    /// `instruction_is_loaded` (skills/instruction_requirements.py:44-52).
    fn loaded(&self, target: &str) -> bool {
        instruction_identity(target).is_some_and(|(identity, reference)| {
            let ledger = if reference {
                "loaded_skill_references"
            } else {
                "loaded_skills"
            };
            self.texts(ledger).any(|loaded| loaded == identity)
        })
    }
}

/// The targets the step still waits for, and whether it declares any
/// (`skill_load_guidance.py:84-138`).
fn unloaded_targets(rules: &StepRules, variables: &Variables<'_>) -> (Vec<String>, bool) {
    let mut targets = Vec::new();
    let mut expressions = Vec::new();
    let mut declared = false;
    for handler in &rules.on_mcp_success {
        let text = |key: &str| handler.get(key).and_then(Value::as_str);
        let reference = match (text("server"), text("tool")) {
            (Some(SKILLS_SERVER), Some("get_skill")) => false,
            (Some(SKILLS_SERVER), Some("get_skill_file")) => true,
            _ => continue,
        };
        if let Some(condition) = text("when") {
            let before = targets.len();
            if reference {
                // A name belongs with the paths of its own clause.
                for clause in OR_CLAUSE.split(condition) {
                    for name in first_groups(&TARGET_NAME, clause) {
                        let paths = first_groups(&TARGET_PATH, clause);
                        targets.extend(paths.map(|path| format!("{name}:{path}")));
                    }
                }
            } else {
                targets.extend(first_groups(&TARGET_NAME, condition).map(str::to_owned));
            }
            declared |= targets.len() > before;
            expressions.push(condition);
        }
        expressions.extend(text("value"));
    }
    // The step advances on its transitions, so what they require is still owed.
    expressions.extend(rules.transitions.iter().map(String::as_str));
    for expression in expressions {
        let before = targets.len();
        targets.extend(first_groups(&LOADED_LITERAL, expression).map(str::to_owned));
        declared |= targets.len() > before;
        for name in first_groups(&LIST_VARIABLE, expression) {
            if LIST_VARIABLES.contains(&name) {
                declared = true;
                targets.extend(variables.texts(name).map(str::to_owned));
            }
        }
    }

    let required = variables
        .texts(REQUIRED_SKILLS)
        .filter(|name| targets.iter().any(|target| target == name));
    let mut unloaded: Vec<String> = Vec::new();
    for target in required.chain(targets.iter().map(String::as_str)) {
        if !unloaded.iter().any(|held| held == target) && !variables.loaded(target) {
            unloaded.push(target.to_owned());
        }
    }
    (unloaded, declared)
}

/// The first group of each match.
fn first_groups<'t>(pattern: &'static Regex, text: &'t str) -> impl Iterator<Item = &'t str> {
    pattern
        .captures_iter(text)
        .filter_map(|found| found.get(1))
        .map(|group| group.as_str())
}

/// `skill_load_call_lead` (`skill_load_guidance.py:43-67`). A lone plain name is quoted unchecked.
/// Where Python raises on a malformed plain name beside another target, the name is left out.
fn lead(targets: &[String]) -> String {
    let valid = |target: &&str| instruction_identity(target).is_some();
    let mut named: Vec<&str> = targets
        .iter()
        .map(String::as_str)
        .filter(|target| !target.contains(':') || valid(target))
        .collect();
    if named.len() > 1 {
        named.retain(valid);
    }
    match named.as_slice() {
        [] => String::new(),
        [name] if !name.contains(':') => format!("get_skill(name={})\n", quote(name, true)),
        names => format!("get_skill(names={})\n", quoted_list(names, ", ")),
    }
}

/// `skill_fetch_batch_directive` (skills/formatting.py:64-71). An empty name asks for nothing.
fn directive(targets: &[String]) -> String {
    let names: Vec<&str> = targets
        .iter()
        .map(String::as_str)
        .filter(|name| !name.is_empty())
        .collect();
    match names.as_slice() {
        [] => String::new(),
        [name] => single_directive(name),
        names => batch_directive(names),
    }
}

/// `instruction_fetch_directive` (skills/instruction_requirements.py:68-80).
fn single_directive(name: &str) -> String {
    if !name.contains(':') {
        return format!(
            "Load and fully read the skill in its own outer tool result: \
             call_tool(\"gobby-skills\", \"get_skill\", {{\"name\":{}}}). Then continue.",
            quote(name, true)
        );
    }
    if instruction_identity(name).is_none() {
        return invalid(name);
    }
    format!(
        "Load and fully read the reference in its own outer tool result: {}. Follow \
         page.next_cursor with only cursor until null; it is loaded once a page.completed lists \
         it. Then continue.",
        batch_call(&[name])
    )
}

/// `instruction_batch_directive` (skills/instruction_requirements.py:83-103).
fn batch_directive(names: &[&str]) -> String {
    let (valid, malformed): (Vec<&str>, Vec<&str>) = names
        .iter()
        .copied()
        .partition(|name| instruction_identity(name).is_some());
    let mut lines = Vec::new();
    if !valid.is_empty() {
        lines.push(format!(
            "Load and fully read these instructions with one call, in its own outer tool result: \
             {}. Follow page.next_cursor with only cursor until null; each is loaded once a \
             page.completed lists it. Then continue.",
            batch_call(&valid)
        ));
    }
    lines.extend(malformed.into_iter().map(invalid));
    lines.join("\n")
}

fn batch_call(names: &[&str]) -> String {
    format!(
        "call_tool(\"gobby-skills\", \"get_skill\", {{\"names\":{}}})",
        quoted_list(names, ",")
    )
}

fn quoted_list(names: &[&str], separator: &str) -> String {
    let quoted: Vec<String> = names.iter().map(|name| quote(name, true)).collect();
    format!("[{}]", quoted.join(separator))
}

/// Why `parse_instruction_requirement` refuses `value`.
fn invalid(value: &str) -> String {
    let skill = value.split_once(':').map_or(value, |(skill, _)| skill);
    let part = if valid_skill_name(skill) {
        "reference path"
    } else {
        "skill name"
    };
    format!(
        "Invalid instruction requirement: Invalid {part} in instruction requirement: {}. Correct \
         the requirement before continuing.",
        pystr::repr(value)
    )
}
