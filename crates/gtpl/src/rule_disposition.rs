//! Classification shared by validation before publish and the legacy row sweep.

use fancy_regex::{Regex, escape};
use serde_json::{Map, Value};

use crate::rule_normalization::truthy;

pub(crate) fn apply(
    rule_name: &str,
    definition: &mut Map<String, Value>,
) -> Result<bool, Vec<String>> {
    let (key, changes) = pending(rule_name, definition)?;
    if changes.is_empty() {
        return Ok(false);
    }
    let Some(value) = definition.get_mut(key) else {
        return Ok(false);
    };
    let effects = match value {
        Value::Array(effects) => effects.as_mut_slice(),
        effect => std::slice::from_mut(effect),
    };
    for index in changes {
        if let Some(effect) = effects[index].as_object_mut() {
            effect.insert("delivery".to_owned(), Value::from("on_receipt"));
        }
    }
    Ok(true)
}

pub(crate) fn pending(
    rule_name: &str,
    definition: &Map<String, Value>,
) -> Result<(&'static str, Vec<usize>), Vec<String>> {
    let guard = definition.get("when").and_then(Value::as_str);
    let (key, effects) = match definition.get("effects").and_then(Value::as_array) {
        Some(effects) => ("effects", effects.as_slice()),
        None => match definition.get("effect").filter(|effect| effect.is_object()) {
            Some(effect) => ("effect", std::slice::from_ref(effect)),
            None => return Ok(("effects", Vec::new())),
        },
    };
    let mut payload = false;
    let mut unconditioned_payload = false;
    let mut grouped = false;
    let classifications: Vec<_> = effects
        .iter()
        .map(|effect| {
            let kind = effect.get("type").and_then(Value::as_str);
            let conditioned = truthy(effect.get("when"));
            let intrinsic = match kind {
                Some("block") => nonempty_string(effect.get("acknowledge_variable")),
                Some("mcp_call") => nonempty_string(effect.get("success_variable")),
                _ => false,
            };
            let is_payload = matches!(
                kind,
                Some("block" | "inject_context" | "load_skill" | "set_display_content")
            ) || (kind == Some("mcp_call") && truthy(effect.get("inject_result")));
            let guard_variable = effect
                .get("variable")
                .and_then(Value::as_str)
                .filter(|variable| kind == Some("set_variable") && one_shot(variable, guard));
            if is_payload {
                payload = true;
                unconditioned_payload |= !conditioned;
            }
            grouped |= intrinsic || (guard_variable.is_some() && !conditioned);
            (intrinsic, is_payload, guard_variable, conditioned)
        })
        .collect();

    let mut errors = Vec::new();
    let mut changes = Vec::new();
    for (index, (intrinsic, is_payload, variable, conditioned)) in
        classifications.into_iter().enumerate()
    {
        if let Some(variable) = variable
            && conditioned
            && unconditioned_payload
        {
            errors.push(format!(
                "delivery disposition: Rule '{rule_name}' effect {index} (set_variable '{variable}'): ambiguous delivery suppressor"
            ));
        }
        let on_receipt =
            intrinsic || (is_payload && grouped) || (variable.is_some() && payload && !conditioned);
        if on_receipt
            && effects[index].get("delivery").and_then(Value::as_str) != Some("on_receipt")
        {
            changes.push(index);
        }
    }
    if !errors.is_empty() {
        return Err(errors);
    }
    Ok((key, changes))
}

fn nonempty_string(value: Option<&Value>) -> bool {
    value
        .and_then(Value::as_str)
        .is_some_and(|value| !value.is_empty())
}

fn one_shot(variable: &str, guard: Option<&str>) -> bool {
    let Some(guard) = guard.filter(|value| !value.is_empty()) else {
        return false;
    };
    let variable = escape(variable);
    let lookup = format!(r#"variables\.get\([\s\x1c-\x1f]*['"]{variable}['"]"#);
    let pattern = format!(
        r"not[\s\x1c-\x1f]+{lookup}|{lookup}[^)]*\)[\s\x1c-\x1f]*!=|!=[\s\x1c-\x1f]*{lookup}"
    );
    Regex::new(&pattern).is_ok_and(|regex| regex.is_match(guard).unwrap_or(false))
}
