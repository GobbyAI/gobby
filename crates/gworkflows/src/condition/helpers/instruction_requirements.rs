use gobby_core::json::{Json, PYTHON, dumps, quote};

use super::bind;
use crate::condition::value::{Value, contains, contains_equal, is_space, repr, str_value, truthy};
use crate::condition::{Args, HelperError};

const GET_SKILL_CALL: &str = "call_tool(\"gobby-skills\", \"get_skill\", ";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InstructionRequirementError {
    SkillName,
    ReferencePath,
}

/// Return the unchanged identity and whether it names a reference.
pub(crate) fn parse_instruction_requirement(
    identity: &str,
) -> Result<(&str, bool), InstructionRequirementError> {
    let (skill, path) = identity
        .split_once(':')
        .map_or((identity, None), |(skill, path)| (skill, Some(path)));
    if !skill.starts_with(|ch: char| ch.is_ascii_lowercase())
        || !skill.split('-').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        })
    {
        return Err(InstructionRequirementError::SkillName);
    }
    if let Some(path) = path {
        let valid = path.starts_with("references/")
            && path.ends_with(".md")
            && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
            && !path
                .chars()
                .any(|ch| "\\:%?#".contains(ch) || is_space(ch) || ch < ' ');
        if !valid {
            return Err(InstructionRequirementError::ReferencePath);
        }
    }
    Ok((identity, path.is_some()))
}

/// `skill_fetch_directive(identity)`: the directive that loads one skill or reference.
pub(crate) fn fetch_directive(identity: &str) -> String {
    single(&Value::Str(identity.into())).unwrap_or_default()
}

pub(super) fn single_directive(args: &Args) -> Result<Value, HelperError> {
    let [name] = bind(args, &["name"])?;
    single(&name).map(|directive| Value::Str(directive.into()))
}

pub(super) fn batch_directive(args: &Args) -> Result<Value, HelperError> {
    let [names] = bind(args, &["names"])?;
    let values = names
        .into_iter_values()
        .map_err(|_| HelperError::Exception)?;
    let mut unique = Vec::new();
    for value in values.into_iter().filter(truthy) {
        if !contains_equal(unique.iter(), &value).map_err(|_| HelperError::Exception)? {
            unique.push(value);
        }
    }
    let directive = match unique.as_slice() {
        [] => String::new(),
        [value] => single(value)?,
        values => batch(values)?,
    };
    Ok(Value::Str(directive.into()))
}

fn single(value: &Value) -> Result<String, HelperError> {
    if !contains(&Value::Str(":".into()), value).map_err(|_| HelperError::Exception)? {
        let name = dumps(&json_value(value)?, PYTHON).map_err(|_| HelperError::Exception)?;
        return Ok(format!(
            "Load and fully read the skill in its own outer tool result: \
             {GET_SKILL_CALL}{{\"name\":{name}}}). Then continue."
        ));
    }
    let reference = match parsed(value)? {
        Ok(identity) => names_call(&[identity]),
        Err(directive) => return Ok(directive),
    };
    Ok(format!(
        "Load and fully read the reference in its own outer tool result: {reference}. \
         Follow page.next_cursor with only cursor until null; it is loaded once a \
         page.completed lists it. Then continue."
    ))
}

fn batch(values: &[Value]) -> Result<String, HelperError> {
    let mut valid = Vec::new();
    let mut invalid = Vec::new();
    for value in values {
        match parsed(value)? {
            Ok(identity) => valid.push(identity),
            Err(directive) => invalid.push(directive),
        }
    }
    if !valid.is_empty() {
        let call = names_call(&valid);
        invalid.insert(
            0,
            format!(
                "Load and fully read these instructions with one call, in its own outer tool \
                 result: {call}. Follow page.next_cursor with only cursor until null; each is \
                 loaded once a page.completed lists it. Then continue."
            ),
        );
    }
    Ok(invalid.join("\n"))
}

fn parsed(value: &Value) -> Result<Result<&str, String>, HelperError> {
    let reason = if let Value::Str(identity) = value {
        let error = match parse_instruction_requirement(identity) {
            Ok((identity, _)) => return Ok(Ok(identity)),
            Err(error) => error,
        };
        let label = match error {
            InstructionRequirementError::SkillName => "skill name",
            InstructionRequirementError::ReferencePath => "reference path",
        };
        let identity = repr(value).map_err(|_| HelperError::Exception)?;
        format!("Invalid {label} in instruction requirement: {identity}")
    } else {
        "Instruction requirement must be a string".to_owned()
    };
    Ok(Err(format!(
        "Invalid instruction requirement: {reason}. Correct the requirement before continuing."
    )))
}

fn names_call(names: &[&str]) -> String {
    let names = names
        .iter()
        .map(|name| quote(name, true))
        .collect::<Vec<_>>()
        .join(",");
    format!("{GET_SKILL_CALL}{{\"names\":[{names}]}})")
}

// The evaluator uses tagged transport JSON for tuples and non-string keys.
// A directive uses the ordinary Python json.dumps representation instead.
fn json_value(value: &Value) -> Result<Json, HelperError> {
    Ok(match value {
        Value::None => Json::Null,
        Value::Bool(value) => Json::Bool(*value),
        Value::Int(_) => Json::Int(str_value(value).map_err(|_| HelperError::Exception)?),
        Value::Float(value) => Json::Float(*value),
        Value::Str(value) => Json::Str(value.to_string()),
        Value::List(items) | Value::Tuple(items) => {
            Json::Array(items.iter().map(json_value).collect::<Result<_, _>>()?)
        }
        Value::Dict(dict) => Json::Object(
            dict.iter()
                .map(|(key, value)| Ok((json_key(key)?, json_value(value)?)))
                .collect::<Result<_, HelperError>>()?,
        ),
        _ => return Err(HelperError::Exception),
    })
}

fn json_key(value: &Value) -> Result<String, HelperError> {
    match value {
        Value::None => Ok("null".into()),
        Value::Bool(value) => Ok(value.to_string()),
        Value::Float(_) | Value::Int(_) => {
            dumps(&json_value(value)?, PYTHON).map_err(|_| HelperError::Exception)
        }
        Value::Str(value) => Ok(value.to_string()),
        _ => Err(HelperError::Exception),
    }
}
