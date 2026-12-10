//! Validation of detection manifests at the publication boundary.

use std::collections::BTreeSet;

use serde_json::Value as Json;
use toml::{Table, Value};
use unicode_properties::{GeneralCategory, UnicodeGeneralCategory};

use crate::agent_model::python::{lax_int, repr, strip};

use super::detection_toml::check_python_dialect;

const SUPPORTED_ENGINE: i32 = 1;
const MAX_PRIORITY: i32 = 10_000;
const MAX_BOTTOM_LINES: u32 = 200;

pub(super) struct Manifest {
    pub(super) id: String,
    pub(super) version: String,
    pub(super) engine: i32,
}

impl Manifest {
    pub(super) fn parse(contents: &str) -> Result<Self, String> {
        let table: Table = contents.parse().map_err(|error| format!("TOML: {error}"))?;
        check_python_dialect(contents, &table)?;
        check_keys(&table, &["id", "version", "engine", "rules"])?;
        let id = text(&table, "id")?;
        if !is_identifier(id) {
            return Err("manifest id must be a lowercase provider identifier".to_owned());
        }
        let version = text(&table, "version")?;
        if !version
            .split('.')
            .all(|part| !part.is_empty() && part.chars().all(is_decimal))
        {
            return Err("manifest version must be dotted-numeric".to_owned());
        }
        let engine = integer(&table, "engine")?;
        if engine < 1 {
            return Err("engine must be greater than or equal to 1".to_owned());
        }
        if engine > i128::from(SUPPORTED_ENGINE) {
            return Err(format!(
                "manifest engine {engine} is newer than supported engine {SUPPORTED_ENGINE}"
            ));
        }
        validate_rules(array(&table, "rules")?)?;
        Ok(Self {
            id: id.to_owned(),
            version: version.to_owned(),
            engine: SUPPORTED_ENGINE,
        })
    }
}

fn validate_rules(rules: &[Value]) -> Result<(), String> {
    if rules.is_empty() {
        return Err("rules must contain at least one item".to_owned());
    }
    let mut ids = BTreeSet::new();
    for (index, rule) in rules.iter().enumerate() {
        let id = rule
            .as_table()
            .ok_or_else(|| "expected a rule table".to_owned())
            .and_then(validate_rule)
            .map_err(|error| format!("rules.{index}: {error}"))?;
        if !ids.insert(id) {
            return Err("manifest rule ids must be unique".to_owned());
        }
    }
    Ok(())
}

fn validate_rule(rule: &Table) -> Result<&str, String> {
    let negatives = if rule.contains_key("not") {
        "not"
    } else {
        "not_"
    };
    check_keys(
        rule,
        &[
            "id",
            "state",
            "reason",
            "priority",
            "region",
            "contains",
            "line_regex",
            negatives,
        ],
    )?;
    let id = text(rule, "id")?;
    if !is_identifier(id) {
        return Err("rule id must be a lowercase identifier".to_owned());
    }
    let state = text(rule, "state")?;
    if !matches!(state, "blocked" | "idle" | "working" | "stall") {
        return Err("state must be blocked, idle, working or stall".to_owned());
    }
    let reason = rule
        .get("reason")
        .map(|_| text(rule, "reason"))
        .transpose()?;
    if state == "blocked" && reason.is_none_or(|reason| strip(reason).is_empty()) {
        return Err("blocked rules require a reason".to_owned());
    }
    let priority = integer(rule, "priority")?;
    if priority < 0 {
        return Err("priority must be greater than or equal to 0".to_owned());
    }
    if priority > i128::from(MAX_PRIORITY) {
        return Err(format!(
            "priority must be less than or equal to {MAX_PRIORITY}"
        ));
    }
    if !valid_region(text(rule, "region")?) {
        return Err("unsupported detection region".to_owned());
    }
    validate_condition(rule)?;
    if rule.contains_key(negatives) {
        for (index, value) in array(rule, negatives)?.iter().enumerate() {
            let clause = value
                .as_table()
                .ok_or_else(|| format!("not.{index}: expected a match table"))?;
            check_keys(clause, &["contains", "line_regex"])
                .and_then(|()| validate_condition(clause))
                .map_err(|error| format!("not.{index}: {error}"))?;
        }
    }
    Ok(id)
}

fn validate_condition(condition: &Table) -> Result<(), String> {
    let mut present = false;
    for field in ["contains", "line_regex"] {
        if !condition.contains_key(field) {
            continue;
        }
        let values = array(condition, field)?;
        for value in values {
            let text = value
                .as_str()
                .ok_or_else(|| format!("{field}: expected string"))?;
            if strip(text).is_empty() {
                return Err(format!("{field}: match values must be non-empty strings"));
            }
        }
        present |= !values.is_empty();
    }
    if !present {
        return Err("a match clause requires contains or line_regex".to_owned());
    }
    Ok(())
}

fn is_identifier(value: &str) -> bool {
    let mut bytes = value.bytes();
    bytes.next().is_some_and(|first| first.is_ascii_lowercase())
        && bytes
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, b'_' | b'-'))
}

fn is_decimal(ch: char) -> bool {
    ch.general_category() == GeneralCategory::DecimalNumber
}

fn valid_region(region: &str) -> bool {
    if matches!(region, "whole_recent" | "prompt_box" | "composer") {
        return true;
    }
    let Some(count) = region
        .strip_prefix("bottom_non_empty_lines(")
        .and_then(|text| text.strip_suffix(')'))
    else {
        return false;
    };
    if !matches!(count.as_bytes().first(), Some(b'1'..=b'9')) {
        return false;
    }
    let mut lines = 0;
    for ch in count.chars() {
        let Some(digit) = decimal_value(ch) else {
            return false;
        };
        lines = lines * 10 + digit;
        if lines > MAX_BOTTOM_LINES {
            return false;
        }
    }
    true
}

fn decimal_value(ch: char) -> Option<u32> {
    if let Some(digit) = ch.to_digit(10) {
        return Some(digit);
    }
    if !is_decimal(ch) {
        return None;
    }
    // Unicode decimal digits are consecutive groups of ten, including
    // adjacent sets of mathematical digits. Python's int accepts each set.
    let start = (0..u32::from(ch))
        .rev()
        .take_while(|codepoint| char::from_u32(*codepoint).is_some_and(is_decimal))
        .count();
    Some((start % 10) as u32)
}

fn check_keys(table: &Table, allowed: &[&str]) -> Result<(), String> {
    if let Some(key) = table.keys().find(|key| !allowed.contains(&key.as_str())) {
        return Err(format!("unexpected field {}", repr(key)));
    }
    Ok(())
}

fn text<'a>(table: &'a Table, key: &str) -> Result<&'a str, String> {
    table
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("{key}: expected string"))
}

fn array<'a>(table: &'a Table, key: &str) -> Result<&'a [Value], String> {
    table
        .get(key)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .ok_or_else(|| format!("{key}: expected array"))
}

fn integer(table: &Table, key: &str) -> Result<i128, String> {
    let value = match table.get(key) {
        Some(Value::Integer(value)) => return Ok(i128::from(*value)),
        Some(Value::Boolean(value)) => Json::from(*value),
        Some(Value::Float(value)) if value.is_finite() => Json::from(*value),
        Some(Value::String(value)) => Json::from(value.as_str()),
        _ => return Err(format!("{key}: expected integer")),
    };
    lax_int(&value).map_err(|error| format!("{key}: {error}"))
}
