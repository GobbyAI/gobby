use std::collections::BTreeMap;
use std::sync::LazyLock;

use fancy_regex::Regex;
use serde_json::{Map, Value};

use super::{ParseError, ParsedSkill, trim};

static SEMVER: LazyLock<Result<Regex, fancy_regex::Error>> = LazyLock::new(|| {
    Regex::new(
        r"\A(?:0|[1-9]\d*)\.(?:0|[1-9]\d*)\.(?:0|[1-9]\d*)(?:-[a-zA-Z0-9.-]+)?(?:\+[a-zA-Z0-9.-]+)?(?=\n?\z)",
    )
});
static NODE: LazyLock<Result<Regex, fancy_regex::Error>> =
    LazyLock::new(|| Regex::new(r"\A>=\d+\.\d+\.\d+\z"));
static RELEASE: LazyLock<Result<Regex, fancy_regex::Error>> = LazyLock::new(|| {
    Regex::new(
        r"\A\d+\.\d+\.\d+(?:-[0-9A-Za-z]+(?:[.-][0-9A-Za-z]+)*)?(?:\+[0-9A-Za-z]+(?:[.-][0-9A-Za-z]+)*)?\z",
    )
});

#[derive(Debug, PartialEq, Eq)]
pub enum Depth {
    Exact(i64),
    Set(Vec<i64>),
    Range(String),
}

#[derive(Debug, PartialEq, Eq)]
pub struct Audience {
    pub audience: String,
    pub depth: Option<Depth>,
    pub steps: Option<Vec<String>>,
    pub task_categories: Option<Vec<String>>,
    pub sources: Option<Vec<String>>,
    pub format_overrides: Option<BTreeMap<String, String>>,
    pub priority: i64,
}

pub(super) fn parse(
    mut fields: Map<String, Value>,
    body: &str,
) -> Result<(ParsedSkill, Vec<String>), ParseError> {
    let name = required_text(&mut fields, "name")?;
    let description = required_text(&mut fields, "description")?;
    let compatibility = optional_text(&mut fields, "compatibility")?;
    let license = optional_text(&mut fields, "license")?;
    let allowed_tools = fields
        .remove("allowed-tools")
        .filter(truthy)
        .or_else(|| fields.remove("allowed_tools").filter(truthy));
    let allowed_tools = allowed_tools
        .as_ref()
        .and_then(|value| string_list(value, false));
    let triggers = fields
        .get("triggers")
        .filter(|value| truthy(value))
        .and_then(|value| string_list(value, true));

    let mut metadata = match fields.remove("metadata") {
        Some(Value::Object(map)) => Some(map),
        None | Some(Value::Null) => None,
        _ => return Err(validation("Field 'metadata' must be a mapping")),
    };
    let top_level = |key| fields.get(key).filter(|value| !value.is_null());
    for key in ["alwaysApply", "category", "internal"] {
        if let Some(value) = top_level(key) {
            metadata
                .get_or_insert_with(Map::new)
                .insert(key.to_owned(), value.clone());
        }
    }

    let skillport = metadata.as_ref().and_then(|map| map.get("skillport"));
    let gobby = metadata.as_ref().and_then(|map| map.get("gobby"));
    let version = top_level("version")
        .or_else(|| {
            metadata
                .as_ref()?
                .get("version")
                .filter(|value| !value.is_null())
        })
        .map(python_string);
    let always_apply = top_level("alwaysApply")
        .or_else(|| skillport?.get("alwaysApply"))
        .is_some_and(truthy);
    let internal = top_level("internal")
        .or_else(|| gobby?.get("internal"))
        .is_some_and(truthy);
    let injection_format =
        top_level("injectionFormat").map_or_else(|| "summary".to_owned(), python_string);
    validate_runtime(gobby.and_then(|value| value.get("runtime")))?;
    let audience = audience(gobby.and_then(Value::as_object))?;
    let errors = validate_spec(
        &name,
        &description,
        compatibility.as_deref(),
        version.as_deref(),
        skillport,
    )?;

    let skill = ParsedSkill {
        name,
        description,
        body: body.to_owned(),
        version,
        license,
        compatibility,
        allowed_tools,
        metadata,
        always_apply,
        internal,
        injection_format,
        triggers,
        audience,
        warnings: Vec::new(),
    };
    Ok((skill, errors))
}

pub(super) fn validate_runtime(runtime: Option<&Value>) -> Result<(), ParseError> {
    let Some(runtime) = runtime else {
        return Ok(());
    };
    let runtime = runtime
        .as_object()
        .ok_or_else(|| validation("metadata.gobby.runtime must be a mapping"))?;
    if let Some(cli) = runtime.get("cli") {
        let cli = cli
            .as_object()
            .ok_or_else(|| validation("metadata.gobby.runtime.cli must be a mapping"))?;
        for key in ["npm", "version", "bin"] {
            if cli
                .get(key)
                .is_some_and(|value| text_nonempty(value).is_none())
            {
                return Err(validation(format!(
                    "metadata.gobby.runtime.cli.{key} must be a non-empty string"
                )));
            }
        }
    }
    if let Some(node) = runtime.get("node")
        && !matches(&NODE, node.as_str().unwrap_or_default())?
    {
        return Err(validation(
            "metadata.gobby.runtime.node must match >=MAJOR.MINOR.PATCH",
        ));
    }
    if let Some(release) = runtime.get("skill_release")
        && !matches(&RELEASE, release.as_str().unwrap_or_default())?
    {
        return Err(validation(
            "metadata.gobby.runtime.skill_release must be a semantic version",
        ));
    }
    Ok(())
}

fn audience(gobby: Option<&Map<String, Value>>) -> Result<Option<Audience>, ParseError> {
    let Some(gobby) = gobby else { return Ok(None) };
    if ![
        "audience",
        "depth",
        "steps",
        "task_categories",
        "sources",
        "format_overrides",
        "priority",
    ]
    .iter()
    .any(|key| gobby.contains_key(*key))
    {
        return Ok(None);
    }
    let audience = match gobby.get("audience") {
        Some(value) => text_nonempty(value)
            .ok_or_else(|| validation("metadata.gobby.audience must be a non-empty string"))?,
        None => "all",
    };
    let depth = match gobby.get("depth") {
        Some(Value::String(range)) => Some(Depth::Range(range.clone())),
        Some(Value::Array(depths)) => depths
            .iter()
            .map(integer)
            .collect::<Option<Vec<_>>>()
            .map(Depth::Set),
        Some(value) if value.is_i64() || value.is_boolean() => integer(value).map(Depth::Exact),
        _ => None,
    };
    let sources = gobby.get("sources").and_then(|value| match value {
        Value::String(source) => Some(vec![source.clone()]),
        _ => sequence_as_strings(value),
    });
    Ok(Some(Audience {
        audience: audience.to_owned(),
        depth,
        steps: gobby.get("steps").and_then(sequence_as_strings),
        task_categories: gobby.get("task_categories").and_then(sequence_as_strings),
        sources,
        format_overrides: gobby
            .get("format_overrides")
            .and_then(Value::as_object)
            .map(|map| {
                map.iter()
                    .map(|(key, value)| (key.clone(), python_string(value)))
                    .collect()
            }),
        priority: gobby.get("priority").and_then(integer).unwrap_or(50),
    }))
}

fn validate_spec(
    name: &str,
    description: &str,
    compatibility: Option<&str>,
    version: Option<&str>,
    skillport: Option<&Value>,
) -> Result<Vec<String>, ParseError> {
    let mut errors = Vec::new();
    if name != name.to_lowercase() {
        errors.push("Skill name must be lowercase".to_owned());
    }
    if name.chars().count() > 64 {
        errors.push("Skill name exceeds maximum length of 64 characters".to_owned());
    }
    for (invalid, message) in [
        (
            name.starts_with('-'),
            "Skill name cannot start with a hyphen",
        ),
        (name.ends_with('-'), "Skill name cannot end with a hyphen"),
        (
            name.contains("--"),
            "Skill name cannot contain consecutive hyphens",
        ),
    ] {
        if invalid {
            errors.push(message.to_owned());
        }
    }
    if errors.is_empty() && !slug(name) {
        errors.push(
            "Skill name must contain only lowercase letters, numbers, and single hyphens"
                .to_owned(),
        );
    }
    if trim(description).is_empty() {
        errors.push("Skill description is required".to_owned());
    } else if description.chars().count() > 1024 {
        errors.push("Skill description exceeds maximum length of 1024 characters".to_owned());
    }
    if compatibility.is_some_and(|value| value.chars().count() > 500) {
        errors.push("Skill compatibility exceeds maximum length of 500 characters".to_owned());
    }
    if let Some(tags) = skillport
        .and_then(|map| map.get("tags"))
        .filter(|value| !value.is_null())
    {
        if let Some(tags) = tags.as_array() {
            for (index, tag) in tags.iter().enumerate() {
                match tag.as_str() {
                    None => errors.push(format!("Tag at index {index} must be a string")),
                    Some(tag) if trim(tag).is_empty() => {
                        errors.push(format!("Tag at index {index} cannot be empty"))
                    }
                    Some(tag) if tag.chars().count() > 64 => {
                        let prefix: String = tag.chars().take(20).collect();
                        errors.push(format!(
                            "Tag '{prefix}...' exceeds maximum length of 64 characters"
                        ));
                    }
                    _ => {}
                }
            }
        } else {
            errors.push("Tags must be a list".to_owned());
        }
    }
    if let Some(version) = version.filter(|value| !value.is_empty())
        && !matches(&SEMVER, version)?
    {
        errors.push(format!("Version '{version}' does not follow semver pattern (e.g., '1.0.0', '2.1.3', '1.0.0-beta')"));
    }
    if let Some(category) = skillport
        .and_then(|map| map.get("category"))
        .filter(|value| !value.is_null())
        && !category
            .as_str()
            .is_some_and(|category| category.is_empty() || slug(category))
    {
        errors.push(
            "Category must be lowercase letters, numbers, and hyphens, starting with a letter"
                .to_owned(),
        );
    }
    Ok(errors)
}

pub(super) fn slug(value: &str) -> bool {
    let value = value.strip_suffix('\n').unwrap_or(value);
    value.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        && value.split('-').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        })
}

fn required_text(fields: &mut Map<String, Value>, field: &str) -> Result<String, ParseError> {
    fields
        .remove(field)
        .filter(truthy)
        .ok_or_else(|| validation(format!("Missing required field: {field}")))?
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| validation(format!("Field '{field}' must be a string")))
}

fn optional_text(
    fields: &mut Map<String, Value>,
    field: &str,
) -> Result<Option<String>, ParseError> {
    match fields.remove(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text)),
        _ => Err(validation(format!("Field '{field}' must be a string"))),
    }
}

fn text_nonempty(value: &Value) -> Option<&str> {
    value.as_str().filter(|value| !trim(value).is_empty())
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64() != Some(0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
}

fn integer(value: &Value) -> Option<i64> {
    match value {
        Value::Bool(value) => Some(i64::from(*value)),
        Value::String(value) => trim(value).parse().ok(),
        Value::Number(value) => value.as_i64().or_else(|| {
            let number = value.as_f64()?.trunc();
            (number >= i64::MIN as f64 && number < i64::MAX as f64).then_some(number as i64)
        }),
        _ => None,
    }
}

fn python_string(value: &Value) -> String {
    match value {
        Value::String(value) => value.clone(),
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        value => value.to_string(),
    }
}

fn sequence_as_strings(value: &Value) -> Option<Vec<String>> {
    value
        .as_array()
        .map(|values| values.iter().map(python_string).collect())
}

fn string_list(value: &Value, drop_empty: bool) -> Option<Vec<String>> {
    if let Some(text) = value.as_str() {
        return Some(
            text.split(',')
                .map(trim)
                .filter(|part| !drop_empty || !part.is_empty())
                .map(str::to_owned)
                .collect(),
        );
    }
    let mut values = sequence_as_strings(value)?;
    if drop_empty {
        values = values
            .into_iter()
            .filter_map(|value| {
                let value = trim(&value);
                (!value.is_empty()).then(|| value.to_owned())
            })
            .collect();
    }
    Some(values)
}

fn matches(pattern: &Result<Regex, fancy_regex::Error>, scalar: &str) -> Result<bool, ParseError> {
    pattern
        .as_ref()
        .map_err(validation)?
        .is_match(scalar)
        .map_err(validation)
}

fn validation(error: impl std::fmt::Display) -> ParseError {
    ParseError::Validation(error.to_string())
}
