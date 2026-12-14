//! Resolve typed validation settings for stop analysis.

use gobby_runtime::classifier::shlex::{join, parse_shell_command};
use gobby_runtime::classifier::{
    ValidationCommandMatcher, ValidationDetectionConfig, classify_validation_command,
    default_validation_detection_config,
};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};

use crate::normalize::pyre::py_strip;

#[derive(Debug, PartialEq, Eq)]
pub(in crate::engine) struct StopValidationConfigError {
    pub(super) field: &'static str,
}

pub(in crate::engine) fn resolve_rule_validation_config(
    metadata: &Map<String, Value>,
) -> Result<ValidationDetectionConfig, StopValidationConfigError> {
    let mut config = default_validation_detection_config();
    if let Some(overrides) = metadata
        .get("validation_detection")
        .and_then(Value::as_object)
    {
        apply_detection_overrides(&mut config, overrides)?;
    }
    Ok(config)
}

pub(super) fn resolve_stop_validation_config(
    base: &ValidationDetectionConfig,
    metadata: Option<&Map<String, Value>>,
) -> Result<ValidationDetectionConfig, StopValidationConfigError> {
    let mut resolved = base.clone();
    let Some(metadata) = metadata else {
        return Ok(resolved);
    };
    if let Some(overrides) = metadata
        .get("validation_detection")
        .and_then(Value::as_object)
    {
        apply_detection_overrides(&mut resolved, overrides)?;
    }
    if let Some(verification) = metadata.get("verification").and_then(Value::as_object) {
        add_verification_matchers(&mut resolved, verification)?;
    }
    Ok(resolved)
}

fn apply_detection_overrides(
    config: &mut ValidationDetectionConfig,
    overrides: &Map<String, Value>,
) -> Result<(), StopValidationConfigError> {
    for (field, setting) in [
        ("enabled", &mut config.enabled),
        (
            "builtin_matchers_enabled",
            &mut config.builtin_matchers_enabled,
        ),
    ] {
        if let Some(override_value) = overrides.get(field) {
            *setting = override_value
                .as_bool()
                .ok_or(StopValidationConfigError { field })?;
        }
    }
    merge_strings(
        &mut config.recognized_wrappers,
        overrides,
        "recognized_wrappers",
    )?;
    append_models(&mut config.wrapper_rules, overrides, "wrapper_rules")?;
    merge_strings(
        &mut config.disabled_builtin_matcher_ids,
        overrides,
        "disabled_builtin_matcher_ids",
    )?;
    append_models(&mut config.custom_matchers, overrides, "custom_matchers")
}

fn merge_strings(
    base: &mut Vec<String>,
    overrides: &Map<String, Value>,
    field: &'static str,
) -> Result<(), StopValidationConfigError> {
    let Some(values) = overrides.get(field) else {
        return Ok(());
    };
    let values = values
        .as_array()
        .ok_or(StopValidationConfigError { field })?;
    let mut unique = Vec::new();
    for value in base
        .iter()
        .map(String::as_str)
        .chain(values.iter().filter_map(Value::as_str))
    {
        let value = py_strip(value);
        if !value.is_empty() && !unique.iter().any(|seen| seen == value) {
            unique.push(value.to_owned());
        }
    }
    *base = unique;
    Ok(())
}

fn append_models<T: DeserializeOwned>(
    base: &mut Vec<T>,
    overrides: &Map<String, Value>,
    field: &'static str,
) -> Result<(), StopValidationConfigError> {
    if let Some(values) = overrides.get(field) {
        let values: Vec<T> = serde_json::from_value(values.clone())
            .map_err(|_| StopValidationConfigError { field })?;
        base.extend(values);
    }
    Ok(())
}

fn add_verification_matchers(
    config: &mut ValidationDetectionConfig,
    verification: &Map<String, Value>,
) -> Result<(), StopValidationConfigError> {
    let mut commands = Map::new();
    let ordinary = verification
        .iter()
        .filter(|(name, _)| name.as_str() != "custom");
    let custom = verification.get("custom").and_then(Value::as_object);
    for (name, command) in ordinary.chain(custom.into_iter().flatten()) {
        if command
            .as_str()
            .is_some_and(|command| !py_strip(command).is_empty())
        {
            commands.insert(name.clone(), command.clone());
        }
    }
    for (name, command) in &commands {
        let Some(command) = command.as_str() else {
            continue;
        };
        if classify_validation_command(command, Some(config)).is_some() {
            continue;
        }
        let prefix = project_command_prefix(command);
        if prefix.is_empty() {
            continue;
        }
        let id = name
            .to_lowercase()
            .split(|character: char| !character.is_ascii_alphanumeric())
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("-");
        let category = match name.as_str() {
            "unit_tests" | "integration" | "doc_tests" => "test",
            "type_check" => "typecheck",
            "code_review" => "review",
            name => name,
        };
        let matcher: ValidationCommandMatcher = serde_json::from_value(json!({
            "id": format!("project-verification-{id}"),
            "label": format!("Project verification: {name}"),
            "categories": [category],
            "prefixes": [prefix],
        }))
        .map_err(|_| StopValidationConfigError {
            field: "verification",
        })?;
        config.custom_matchers.push(matcher);
    }
    Ok(())
}

fn project_command_prefix(command: &str) -> String {
    let parsed = parse_shell_command(command);
    let Some(tokens) = parsed.segments.last() else {
        return String::new();
    };
    let leading_assignments = tokens
        .iter()
        .take_while(|token| token.contains('=') && !token.starts_with('='))
        .count();
    let tokens = &tokens[leading_assignments..];
    let tokens = if matches!(tokens, [uv, run, ..] if uv == "uv" && run == "run") {
        &tokens[2..]
    } else {
        tokens
    };
    join(tokens.iter().take_while(|token| !token.contains('{')))
}

#[cfg(test)]
#[path = "stop_validation_config_tests.rs"]
mod tests;
