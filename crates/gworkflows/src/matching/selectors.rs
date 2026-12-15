//! Agent definition selectors (`src/gobby/workflows/selectors.py`) for rules, skills and
//! variable defaults. Rules also consider explicit names and their own `agent_scope`
//! and `mandatory` declarations.
//!
//! An agent definition is read as its validated, normalized body (the template crate's
//! `AgentDefinitionBody::normalized`), where absent selector fields hold their defaults.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::{error::Error, fmt};

use gobby_core::tool_results::envelope::fnmatch::fnmatchcase;
use serde_json::{Map, Value};

use crate::normalize::segments::truthy;

/// The rule row facts a selector reads: `RuleDefinitionRow`'s name, source, tags and
/// definition JSON (an object, or the stored JSON text of one).
#[derive(Clone, Copy, Debug)]
pub struct RuleFacts<'a> {
    pub name: &'a str,
    pub source: &'a str,
    pub tags: &'a [String],
    pub definition: &'a Value,
}

/// The skill row facts read by definition selectors.
#[derive(Clone, Copy, Debug)]
pub struct SkillFacts<'a> {
    pub name: &'a str,
    pub source_type: &'a str,
    pub metadata: &'a Value,
}

/// A selector read malformed metadata from this skill.
#[derive(Debug, PartialEq, Eq)]
pub struct MalformedSkillMetadata {
    pub skill: String,
}

impl fmt::Display for MalformedSkillMetadata {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "Skill '{}' has malformed metadata", self.skill)
    }
}

impl Error for MalformedSkillMetadata {}

/// Return the active skill names, or `None` for an unfiltered definition.
pub fn resolve_skills_for_agent(
    agent: &Value,
    skills: &[SkillFacts<'_>],
) -> Result<Option<BTreeSet<String>>, MalformedSkillMetadata> {
    let selectors = &agent["workflows"]["skill_selectors"];
    if selectors.is_null() {
        return Ok(None);
    }
    let excluded = resolve_excluded_skills_for_agent(agent, skills)?;
    let mut included = select_skills(&strs(&selectors["include"]), skills)?;
    included.retain(|name| !excluded.contains(name));
    Ok(Some(included))
}

/// Return the skill names removed by explicit exclusions.
pub fn resolve_excluded_skills_for_agent(
    agent: &Value,
    skills: &[SkillFacts<'_>],
) -> Result<BTreeSet<String>, MalformedSkillMetadata> {
    let selectors = &agent["workflows"]["skill_selectors"];
    select_skills(&strs(&selectors["exclude"]), skills)
}

/// Return the active variable names, or `None` for an unfiltered definition.
pub fn resolve_variables_for_agent(
    agent: &Value,
    variables: &[RuleFacts<'_>],
) -> Option<BTreeSet<String>> {
    let selectors = &agent["workflows"]["variable_selectors"];
    if selectors.is_null() {
        return None;
    }
    let include = strs(&selectors["include"]);
    let exclude = strs(&selectors["exclude"]);
    let definition = Map::new();
    let mut included = BTreeSet::new();
    let mut excluded = BTreeSet::new();
    for variable in variables {
        if any_selects(&include, variable, &definition) {
            included.insert(variable.name.to_owned());
        }
        if any_selects(&exclude, variable, &definition) {
            excluded.insert(variable.name);
        }
    }
    included.retain(|name| !excluded.contains(name.as_str()));
    Some(included)
}

fn select_skills(
    selectors: &[&str],
    skills: &[SkillFacts<'_>],
) -> Result<BTreeSet<String>, MalformedSkillMetadata> {
    let mut selected = BTreeSet::new();
    for skill in skills {
        for selector in selectors {
            let (dimension, pattern) = parse_selector(selector);
            if selects_skill(dimension, pattern, skill)? {
                selected.insert(skill.name.to_owned());
                break;
            }
        }
    }
    Ok(selected)
}

fn selects_skill(
    dimension: &str,
    pattern: &str,
    skill: &SkillFacts<'_>,
) -> Result<bool, MalformedSkillMetadata> {
    match dimension {
        "name" => Ok(fnmatchcase(skill.name, pattern)),
        "source" => Ok(fnmatchcase(skill.source_type, pattern)),
        "category" => {
            let Some(metadata) = skill.metadata.as_object() else {
                return Ok(fnmatchcase("", pattern));
            };
            let category = match skill_metadata_field(skill, metadata, "skillport", "category")?
                .filter(|category| truthy(category))
            {
                Some(category) => Some(category),
                None => skill_metadata_field(skill, metadata, "gobby", "category")?,
            };
            let text = match category {
                None => "",
                Some(value) => value.as_str().ok_or_else(|| malformed_skill(skill))?,
            };
            Ok(fnmatchcase(text, pattern))
        }
        "tag" => {
            let Some(metadata) = skill.metadata.as_object() else {
                return Ok(false);
            };
            // Python extends the list from both namespaces before comparing any tag.
            let gobby = skill_tags(skill, metadata, "gobby")?;
            let skillport = skill_tags(skill, metadata, "skillport")?;
            Ok(gobby.matches(skill, pattern)? || skillport.matches(skill, pattern)?)
        }
        _ => Ok(false),
    }
}

fn malformed_skill(skill: &SkillFacts<'_>) -> MalformedSkillMetadata {
    MalformedSkillMetadata {
        skill: skill.name.to_owned(),
    }
}

fn skill_metadata_field<'a>(
    skill: &SkillFacts<'_>,
    metadata: &'a Map<String, Value>,
    namespace: &str,
    field: &str,
) -> Result<Option<&'a Value>, MalformedSkillMetadata> {
    match metadata.get(namespace) {
        None => Ok(None),
        Some(value) => {
            let fields = value.as_object().ok_or_else(|| malformed_skill(skill))?;
            Ok(fields.get(field))
        }
    }
}

enum SkillTags<'a> {
    Absent,
    Array(&'a [Value]),
    Object(&'a Map<String, Value>),
    Text(&'a str),
}

fn skill_tags<'a>(
    skill: &SkillFacts<'_>,
    metadata: &'a Map<String, Value>,
    namespace: &str,
) -> Result<SkillTags<'a>, MalformedSkillMetadata> {
    match skill_metadata_field(skill, metadata, namespace, "tags")? {
        None => Ok(SkillTags::Absent),
        Some(Value::Array(tags)) => Ok(SkillTags::Array(tags)),
        Some(Value::Object(tags)) => Ok(SkillTags::Object(tags)),
        Some(Value::String(tags)) => Ok(SkillTags::Text(tags)),
        Some(_) => Err(malformed_skill(skill)),
    }
}

impl SkillTags<'_> {
    fn matches(
        self,
        skill: &SkillFacts<'_>,
        pattern: &str,
    ) -> Result<bool, MalformedSkillMetadata> {
        match self {
            Self::Absent => Ok(false),
            Self::Array(tags) => {
                for tag in tags {
                    let text = tag.as_str().ok_or_else(|| malformed_skill(skill))?;
                    if fnmatchcase(text, pattern) {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            Self::Object(tags) => Ok(tags.keys().any(|tag| fnmatchcase(tag, pattern))),
            Self::Text(tags) => {
                let mut buffer = [0; 4];
                Ok(tags
                    .chars()
                    .any(|tag| fnmatchcase(tag.encode_utf8(&mut buffer), pattern)))
            }
        }
    }
}

/// A selector's dimension and value: `tag:X`, `group:X`, `name:X`, `source:X` or
/// `category:X`. Any other string, `*` included, is a name pattern.
pub fn parse_selector(selector: &str) -> (&str, &str) {
    match selector.split_once(':') {
        Some((prefix @ ("tag" | "group" | "name" | "source" | "category"), value)) => {
            (prefix, value)
        }
        _ => ("name", selector),
    }
}

/// Declared agent applicability: no scope applies to every agent; an exclusion wins over a
/// wildcard inclusion.
pub fn agent_scope_matches(scope: Option<&[String]>, agent_type: Option<&str>) -> bool {
    let Some(scope) = scope else {
        return true;
    };
    let Some(agent_type) = agent_type else {
        return false;
    };
    let names = |name: &str| scope.iter().any(|entry| entry == name);
    !names(&format!("!{agent_type}")) && (names("*") || names(agent_type))
}

/// Whether `agent_type` names a definition the session must resolve. Absent, empty and
/// `default` agent types are unbound and get the baseline; any other name fails closed
/// when its definition is missing or disabled.
pub fn binds_named_definition(agent_type: Option<&str>) -> bool {
    agent_type.is_some_and(|name| !matches!(name, "" | "default"))
}

/// A mandatory rule is active for every definition; no selector or exclusion removes it.
pub fn is_mandatory_rule(rule: &RuleFacts<'_>) -> bool {
    mandatory(&definition_json(rule.definition))
}

/// Whether `rule` is active for `agent`.
pub fn rule_matches_agent(agent: &Value, rule: &RuleFacts<'_>) -> bool {
    Selection::of(agent).matches_rule(rule)
}

/// The rules active for `agent`: its explicit rules and selector includes, less every
/// rule an exclusion or an `agent_scope` removes. Mandatory rules are kept.
pub fn resolve_rules_for_agent(agent: &Value, rules: &[RuleFacts<'_>]) -> BTreeSet<String> {
    let selection = Selection::of(agent);
    let mut active: BTreeSet<String> = selection
        .explicit
        .iter()
        .map(|&name| name.to_owned())
        .collect();
    for rule in rules {
        let definition = definition_json(rule.definition);
        let excluded = selection.excluded(rule, &definition);
        if excluded {
            active.remove(rule.name);
        } else if selection.matches(rule, &definition, excluded) {
            active.insert(rule.name.to_owned());
        }
    }
    active
}

/// An agent definition's rule selection: its name, explicit rule names and selector lists.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Selection<'a> {
    pub name: &'a str,
    pub explicit: Vec<&'a str>,
    pub include: Vec<&'a str>,
    pub exclude: Vec<&'a str>,
}

impl<'a> Selection<'a> {
    /// `rule_matches_agent` for this selection.
    pub fn matches_rule(&self, rule: &RuleFacts<'_>) -> bool {
        let definition = definition_json(rule.definition);
        self.matches(rule, &definition, self.excluded(rule, &definition))
    }

    /// The selection a normalized agent definition body declares.
    pub fn of(body: &'a Value) -> Self {
        let workflows = &body["workflows"];
        let selectors = &workflows["rule_selectors"];
        Self {
            name: body["name"].as_str().unwrap_or_default(),
            explicit: strs(&workflows["rules"]),
            include: strs(&selectors["include"]),
            exclude: strs(&selectors["exclude"]),
        }
    }

    fn in_scope(&self, definition: &Map<String, Value>) -> bool {
        let scope: Option<Vec<String>> = definition
            .get("agent_scope")
            .and_then(Value::as_array)
            .map(|scope| {
                scope
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            });
        agent_scope_matches(scope.as_deref(), Some(self.name))
    }

    /// `_rule_excluded_by_agent`.
    fn excluded(&self, rule: &RuleFacts<'_>, definition: &Map<String, Value>) -> bool {
        if !self.in_scope(definition) {
            return true;
        }
        !mandatory(definition) && any_selects(&self.exclude, rule, definition)
    }

    /// `rule_matches_agent` with the exclusion already decided.
    fn matches(
        &self,
        rule: &RuleFacts<'_>,
        definition: &Map<String, Value>,
        excluded: bool,
    ) -> bool {
        if !self.in_scope(definition) {
            return false;
        }
        if mandatory(definition) {
            return true;
        }
        !excluded
            && (self.explicit.contains(&rule.name) || any_selects(&self.include, rule, definition))
    }
}

fn strs(value: &Value) -> Vec<&str> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect()
}

fn any_selects(selectors: &[&str], rule: &RuleFacts<'_>, definition: &Map<String, Value>) -> bool {
    selectors.iter().any(|selector| {
        let (dimension, value) = parse_selector(selector);
        selects(dimension, value, rule, definition)
    })
}

/// `_match_rule`: whether one selector dimension and pattern selects `rule`.
fn selects(
    dimension: &str,
    value: &str,
    rule: &RuleFacts<'_>,
    definition: &Map<String, Value>,
) -> bool {
    let field = |key: &str| {
        definition
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
    };
    match dimension {
        "name" => fnmatchcase(rule.name, value),
        "source" => fnmatchcase(rule.source, value),
        "tag" => rule.tags.iter().any(|tag| fnmatchcase(tag, value)),
        "group" => fnmatchcase(field("group"), value),
        "category" => fnmatchcase(field("category"), value),
        _ => false,
    }
}

/// `_rule_definition_json`: the definition object, parsed from stored JSON text when
/// needed; anything that is not an object reads as empty.
fn definition_json(definition: &Value) -> Cow<'_, Map<String, Value>> {
    match definition {
        Value::Object(object) => Cow::Borrowed(object),
        Value::String(text) => match serde_json::from_str(text) {
            Ok(Value::Object(object)) => Cow::Owned(object),
            _ => Cow::Owned(Map::new()),
        },
        _ => Cow::Owned(Map::new()),
    }
}

fn mandatory(definition: &Map<String, Value>) -> bool {
    definition.get("mandatory") == Some(&Value::Bool(true))
}

#[cfg(test)]
mod tests {
    use super::{agent_scope_matches, binds_named_definition, parse_selector};

    #[test]
    fn selectors_parse_known_dimensions_and_default_to_name() {
        assert_eq!(parse_selector("tag:x:y"), ("tag", "x:y"));
        assert_eq!(parse_selector("other:x"), ("name", "other:x"));
        assert_eq!(parse_selector("*"), ("name", "*"));
    }

    #[test]
    fn scope_exclusion_wins_over_wildcard() {
        let scope = ["*".to_owned(), "!synthetic-a".to_owned()];
        assert!(!agent_scope_matches(Some(&scope), Some("synthetic-a")));
        assert!(agent_scope_matches(Some(&scope), Some("synthetic-b")));
        assert!(!agent_scope_matches(Some(&scope), None));
        assert!(agent_scope_matches(None, None));
    }

    #[test]
    fn only_a_named_agent_type_binds() {
        assert!(!binds_named_definition(None));
        assert!(!binds_named_definition(Some("")));
        assert!(!binds_named_definition(Some("default")));
        assert!(binds_named_definition(Some("synthetic-agent")));
    }
}
