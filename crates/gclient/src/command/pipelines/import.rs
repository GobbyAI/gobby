use std::path::{Component, Path, PathBuf};

use gobby_core::project::find_project_root;
use serde_json::{json, Map, Value};

use super::{escape_terminal_text, failure, success, OperatorContext, OperatorOutput};

pub(super) async fn run(
    context: &OperatorContext,
    source: &str,
    output: Option<&str>,
) -> OperatorOutput {
    let root = if output.is_none() {
        let Some(root) = find_project_root(&context.cwd) else {
            return failure("Not in a Gobby project. Use --output to specify destination.");
        };
        Some(root)
    } else {
        None
    };
    let raw = match tokio::fs::read(context.cwd.join(source)).await {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return failure(&format!("File not found: {source}"))
        }
        Err(error) => return failure(&format!("Failed to import: {error}")),
    };
    let converted = match serde_yaml::from_slice::<Value>(&raw) {
        Ok(document) => match convert(&document) {
            Ok(converted) => converted,
            Err(error) => return failure(&format!("Failed to import: {error}")),
        },
        Err(error) => return failure(&format!("Failed to import: invalid YAML: {error}")),
    };
    let name = converted["name"].as_str().unwrap_or_default();
    let destination = if let Some(root) = root {
        let mut components = Path::new(name).components();
        if !matches!(components.next(), Some(Component::Normal(_)))
            || components.next().is_some()
            || name.contains(['/', '\\'])
        {
            return failure("Failed to import: pipeline name must be a single file name.");
        }
        root.join(".gobby/workflows").join(format!("{name}.yaml"))
    } else {
        PathBuf::from(output.unwrap_or_default())
    };
    let yaml = match serde_yaml::to_string(&converted) {
        Ok(yaml) => yaml,
        Err(error) => return failure(&format!("Failed to import: {error}")),
    };
    let path = context.cwd.join(&destination);
    if let Err(error) = write_yaml(&path, yaml).await {
        return failure(&format!("Failed to import: {error}"));
    }
    success(format!(
        "✓ Imported '{}'\n  Saved to: {}\n",
        escape_terminal_text(name),
        escape_terminal_text(&destination.to_string_lossy())
    ))
}

async fn write_yaml(path: &Path, yaml: String) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    tokio::fs::write(path, yaml).await
}

fn convert(document: &Value) -> Result<Value, String> {
    if !document.is_object() {
        return Err("expected YAML object".to_owned());
    }
    let name = document["name"]
        .as_str()
        .filter(|name| !name.is_empty())
        .ok_or("pipeline name is required")?;
    let mut output = json!({"name": name, "type": "pipeline", "version": "1.0"});
    if let Some(description) = string_field(document, "description")? {
        output["description"] = json!(description);
    }
    if let Some(args) = document.get("args") {
        let args = args.as_object().ok_or("pipeline args must be an object")?;
        if !args.is_empty() {
            output["inputs"] = json!(args);
        }
    }
    let steps = match document.get("steps") {
        Some(steps) => steps
            .as_array()
            .map(Vec::as_slice)
            .ok_or("Lobster pipeline 'steps' must be a list")?,
        None => &[],
    };
    let steps = steps
        .iter()
        .enumerate()
        .map(|(index, step)| {
            if !step.is_object() {
                return Err(format!(
                    "Lobster pipeline step at index {index} must be an object"
                ));
            }
            convert_step(step)
        })
        .collect::<Result<Vec<_>, _>>()?;
    output["steps"] = json!(steps);
    Ok(output)
}

fn convert_step(step: &Value) -> Result<Value, String> {
    let id = string_field(step, "id")?.unwrap_or_default();
    let mut output = Map::new();
    output.insert("id".to_owned(), json!(id));
    for (source, target) in [
        ("command", "exec"),
        ("condition", "condition"),
        ("stdin", "input"),
    ] {
        if let Some(value) = string_field(step, source)? {
            let value = if source == "stdin" {
                stdout_reference(value)
            } else {
                value.to_owned()
            };
            output.insert(target.to_owned(), json!(value));
        }
    }
    let approval = &step["approval"];
    if approval == &Value::Bool(true) {
        output.insert("approval".to_owned(), json!({"required": true}));
    } else if approval.is_object() {
        let required = match approval.get("required") {
            Some(value) => value
                .as_bool()
                .ok_or("approval required must be a boolean")?,
            None => true,
        };
        let mut value = json!({"required": required});
        if let Some(message) = string_field(approval, "message")? {
            value["message"] = json!(message);
        }
        if let Some(timeout) = approval
            .get("timeout_seconds")
            .filter(|value| !value.is_null())
        {
            let timeout = timeout
                .as_i64()
                .ok_or("approval timeout_seconds must be an integer")?;
            if timeout != 0 {
                value["timeout_seconds"] = json!(timeout);
            }
        }
        output.insert("approval".to_owned(), value);
    }
    Ok(Value::Object(output))
}

fn string_field<'a>(value: &'a Value, key: &str) -> Result<Option<&'a str>, String> {
    value
        .get(key)
        .filter(|value| !value.is_null())
        .map(|value| {
            value
                .as_str()
                .ok_or_else(|| format!("{key} must be a string"))
        })
        .transpose()
        .map(|value| value.filter(|text| !text.is_empty()))
}

fn stdout_reference(value: &str) -> String {
    let mut output = String::new();
    let mut remaining = value;
    while let Some((before, after)) = remaining.split_once(".stdout") {
        output.push_str(before);
        if after
            .chars()
            .next()
            .is_some_and(|next| next.is_alphanumeric() || next == '_')
        {
            output.push_str(".stdout");
        } else {
            output.push_str(".output");
        }
        remaining = after;
    }
    output.push_str(remaining);
    output
}
