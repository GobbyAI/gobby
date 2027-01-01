use serde_json::{Map, Value};

/// Translate AGY's permission input into the same tool and field names used by Gobby policy.
/// The untouched wire arguments are retained separately for receipt matching.
pub fn normalize_agy_acp_tool(
    name: &str,
    kind: Option<&str>,
    input: &Map<String, Value>,
) -> Option<(&'static str, Map<String, Value>)> {
    let mut input = input.clone();
    let tool = match (name, kind?) {
        ("run_command", "execute") => {
            rename(&mut input, "CommandLine", "command")?;
            nonblank(input.get("command")?)?;
            "Bash"
        }
        ("call_mcp_tool", "execute") => {
            rename(&mut input, "ServerName", "server_name")?;
            rename(&mut input, "ToolName", "tool_name")?;
            rename(&mut input, "Arguments", "arguments")?;
            nonblank(input.get("server_name")?)?;
            nonblank(input.get("tool_name")?)?;
            input.get("arguments")?.as_object()?;
            "mcp__gobby__call_tool"
        }
        ("read_file" | "view_file", "read") => {
            file_path(&mut input)?;
            "Read"
        }
        ("write_file" | "write_to_file", "edit") => {
            file_path(&mut input)?;
            rename(&mut input, "Content", "content")?;
            input.get("content")?.as_str()?;
            "Write"
        }
        ("search_web", "search") => {
            nonblank(input.get("query")?)?;
            "WebSearch"
        }
        ("invoke_subagent", "other") => {
            rename(&mut input, "Prompt", "prompt")?;
            nonblank(input.get("prompt")?)?;
            "Task"
        }
        _ => return None,
    };
    Some((tool, input))
}

fn file_path(input: &mut Map<String, Value>) -> Option<()> {
    rename(input, "Path", "file_path")?;
    nonblank(input.get("file_path")?)?;
    Some(())
}

fn rename(input: &mut Map<String, Value>, source: &str, target: &str) -> Option<()> {
    let value = input.remove(source)?;
    if input.get(target).is_some_and(|current| current != &value) {
        return None;
    }
    input.insert(target.into(), value);
    Some(())
}

fn nonblank(value: &Value) -> Option<&str> {
    value.as_str().filter(|value| !value.trim().is_empty())
}
