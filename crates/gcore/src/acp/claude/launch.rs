//! Claude CLI argv and child environment, ported from the pinned SDK 0.2.144
//! `claude_agent_sdk/_internal/transport/subprocess_cli.py`.

use std::ffi::{OsStr, OsString};
use std::path::Path;

use serde_json::Value;

use super::super::launch::{
    AGENT_TOKEN, IDENTITY_KEYS, env_get, remove_key, resolve_executable, set_key,
};
use super::super::{ChildEnvironment, ClientError};
use super::ClaudeLaunchOptions;

/// `claude_agent_sdk.__version__`, which the SDK exports as `CLAUDE_AGENT_SDK_VERSION`.
const SDK_VERSION: &str = "0.2.144";
/// cmd.exe metacharacters the SDK refuses in resume values on Windows (`:44`).
const CMD_EXE_METACHARACTERS: &str = "&|<>^%!\"";

/// `_build_command` (`:562-783`) for the options the chat call site sets, minus the
/// executable. `permission_prompt` is the SDK's `can_use_tool` presence, which
/// selects `--permission-prompt-tool stdio` (`client.py`).
pub(super) fn build_flags(
    options: &ClaudeLaunchOptions,
    permission_prompt: bool,
) -> Result<Vec<OsString>, ClientError> {
    let mut argv: Vec<OsString> = vec![
        "--output-format".into(),
        "stream-json".into(),
        "--verbose".into(),
        "--system-prompt".into(),
        options.system_prompt.clone().unwrap_or_default().into(),
    ];
    if !options.allowed_tools.is_empty() {
        argv.extend([
            "--allowedTools".into(),
            options.allowed_tools.join(",").into(),
        ]);
    }
    if let Some(model) = options.model.as_deref().filter(|model| !model.is_empty()) {
        argv.extend(["--model".into(), model.into()]);
    }
    if permission_prompt {
        argv.extend(["--permission-prompt-tool".into(), "stdio".into()]);
    }
    if let Some(mode) = options
        .permission_mode
        .as_deref()
        .filter(|mode| !mode.is_empty())
    {
        argv.extend(["--permission-mode".into(), mode.into()]);
    }
    if options.continue_conversation {
        argv.push("--continue".into());
    }
    if let Some(resume) = options
        .resume
        .as_ref()
        .filter(|resume| !resume.0.is_empty())
    {
        reject_windows_cmd_metacharacters("resume", &resume.0)?;
        argv.push(format!("--resume={}", resume.0).into());
    }
    if let Some(settings) = &options.settings {
        argv.extend(["--settings".into(), settings.clone().into_os_string()]);
    }
    if let Some(config) = mcp_config(options.mcp_servers.as_ref())? {
        argv.extend(["--mcp-config".into(), config.into()]);
    }
    if options.include_partial_messages {
        argv.push("--include-partial-messages".into());
    }
    argv.push(format!("--setting-sources={}", options.setting_sources.join(",")).into());
    if let Some(effort) = &options.effort {
        argv.extend(["--effort".into(), effort.into()]);
    }
    argv.extend(["--input-format".into(), "stream-json".into()]);
    Ok(argv)
}

/// `--mcp-config` (`:657-682`): an object is wrapped as `{"mcpServers": ...}` with
/// `instance` stripped from SDK servers; a string passes through as a path or JSON.
fn mcp_config(servers: Option<&Value>) -> Result<Option<String>, ClientError> {
    match servers {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok((!text.is_empty()).then(|| text.clone())),
        Some(Value::Object(servers)) if servers.is_empty() => Ok(None),
        Some(Value::Object(servers)) => {
            let servers: serde_json::Map<String, Value> = servers
                .iter()
                .map(|(name, config)| {
                    let config = match config {
                        Value::Object(fields) if fields.get("type") == Some(&"sdk".into()) => {
                            Value::Object(
                                fields
                                    .iter()
                                    .filter(|(key, _)| key.as_str() != "instance")
                                    .map(|(key, value)| (key.clone(), value.clone()))
                                    .collect(),
                            )
                        }
                        other => other.clone(),
                    };
                    (name.clone(), config)
                })
                .collect();
            let mut wrapped = serde_json::Map::new();
            wrapped.insert("mcpServers".into(), Value::Object(servers));
            Ok(Some(python_dumps(&Value::Object(wrapped))))
        }
        Some(_) => Err(ClientError::Launch(
            "Claude MCP servers must be an object or a config path".into(),
        )),
    }
}

/// Python `json.dumps` with its default `", "`/`": "` separators and `ensure_ascii`.
fn python_dumps(value: &Value) -> String {
    let mut out = String::new();
    write_python(value, &mut out);
    out
}

fn write_python(value: &Value, out: &mut String) {
    match value {
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                write_python(item, out);
            }
            out.push(']');
        }
        Value::Object(fields) => {
            out.push('{');
            for (index, (key, item)) in fields.iter().enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                write_ascii_string(key, out);
                out.push_str(": ");
                write_python(item, out);
            }
            out.push('}');
        }
        Value::String(text) => write_ascii_string(text, out),
        scalar => out.push_str(&scalar.to_string()),
    }
}

fn write_ascii_string(text: &str, out: &mut String) {
    let escaped = Value::String(text.to_owned()).to_string();
    for character in escaped.chars() {
        if character.is_ascii() {
            out.push(character);
        } else {
            let mut units = [0_u16; 2];
            for unit in character.encode_utf16(&mut units) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
}

/// `_reject_windows_cmd_metacharacters` (`:443-463`); POSIX accepts every value.
fn reject_windows_cmd_metacharacters(option: &str, value: &str) -> Result<(), ClientError> {
    if cfg!(windows)
        && value
            .chars()
            .any(|c| CMD_EXE_METACHARACTERS.contains(c) || c == '\r' || c == '\n')
    {
        return Err(ClientError::Launch(format!(
            "{option} value contains characters that are unsafe to pass on a Windows command line"
        )));
    }
    Ok(())
}

/// `_is_windows_batch_cli` (`:396-404`): any path segment ending in `.bat` or `.cmd`.
fn is_windows_batch_cli(path: &OsStr) -> bool {
    path.to_string_lossy()
        .replace('\\', "/")
        .split('/')
        .flat_map(|component| component.split(':'))
        .any(|segment| {
            let segment = segment.trim_end_matches(['.', ' ']).to_ascii_lowercase();
            segment.ends_with(".bat") || segment.ends_with(".cmd")
        })
}

/// The SDK's process env (`:809-848`) over the caller's parent environment: daemon
/// token, pane identity and `CLAUDECODE` removed; entrypoint; SDK option overrides,
/// then caller-required entries; the prepared sandbox overlay; SDK version; `PWD`.
/// A prepared launch strips the daemon token after the final merge
/// (`srt_runtime.py:159-166`).
pub(super) fn compose_env(
    options: &ClaudeLaunchOptions,
    overlay: Option<&ChildEnvironment>,
) -> ChildEnvironment {
    let mut env = options.parent_env.clone();
    for key in IDENTITY_KEYS.iter().chain([&AGENT_TOKEN, &"CLAUDECODE"]) {
        remove_key(&mut env, key);
    }
    set_key(&mut env, "CLAUDE_CODE_ENTRYPOINT".into(), "sdk-py".into());
    for (key, value) in options.env_overrides.iter().chain(&options.required_env) {
        set_key(&mut env, key.clone(), value.clone());
    }
    for (key, value) in overlay.into_iter().flatten() {
        set_key(&mut env, key.clone(), value.clone());
    }
    set_key(
        &mut env,
        "CLAUDE_AGENT_SDK_VERSION".into(),
        SDK_VERSION.into(),
    );
    if !options.cwd.as_os_str().is_empty() {
        set_key(&mut env, "PWD".into(), options.cwd.clone().into_os_string());
    }
    if overlay.is_some() {
        remove_key(&mut env, AGENT_TOKEN);
    }
    env
}

/// The full argv. A prepared launch's argv replaces the executable, as Python's
/// `cli_path=<shim>` does, and never falls back to the unwrapped CLI.
pub(super) fn command(
    options: &ClaudeLaunchOptions,
    prepared: Option<Vec<OsString>>,
    env: &ChildEnvironment,
    flags: Vec<OsString>,
) -> Result<Vec<OsString>, ClientError> {
    let mut argv = match prepared {
        Some(argv) if argv.is_empty() => {
            return Err(ClientError::Launch(
                "empty prepared Claude launch argv".into(),
            ));
        }
        Some(mut argv) => {
            argv[0] = resolve_executable(&argv[0], &options.cwd, env_get(env, "PATH"));
            argv
        }
        None => vec![match &options.cli_path {
            Some(path) => path.clone().into_os_string(),
            None => {
                let found =
                    resolve_executable(OsStr::new("claude"), &options.cwd, env_get(env, "PATH"));
                if !Path::new(&found).is_absolute() {
                    return Err(ClientError::Launch(
                        "Claude Code CLI not found in PATH".into(),
                    ));
                }
                found
            }
        }],
    };
    if cfg!(windows) && is_windows_batch_cli(&argv[0]) {
        return Err(ClientError::Launch(
            "refusing to run a .bat/.cmd Claude CLI through cmd.exe".into(),
        ));
    }
    argv.extend(flags);
    Ok(argv)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_config_matches_python_json_dumps() {
        let servers = serde_json::json!({
            "wire": {"type": "sdk", "name": "wire", "instance": "dropped"},
            "ext": {"command": "caf\u{e9}", "args": ["a", 1, null]},
        });
        assert_eq!(
            mcp_config(Some(&servers)).unwrap().unwrap(),
            r#"{"mcpServers": {"wire": {"type": "sdk", "name": "wire"}, "ext": {"command": "caf\u00e9", "args": ["a", 1, null]}}}"#
        );
    }

    #[test]
    fn batch_cli_detection_matches_sdk_segments() {
        assert!(is_windows_batch_cli(OsStr::new(r"C:\npm\claude.CMD")));
        assert!(is_windows_batch_cli(OsStr::new("dir/claude.bat. ")));
        assert!(!is_windows_batch_cli(OsStr::new("/usr/local/bin/claude")));
    }
}
