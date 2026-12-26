//! Claude CLI argv and child environment, ported from the pinned SDK 0.2.144
//! `claude_agent_sdk/_internal/transport/subprocess_cli.py`.

use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;
use tokio::io::AsyncReadExt;

use super::super::diagnostics::{credential_values, redact};
use super::super::launch::{
    AGENT_TOKEN, IDENTITY_KEYS, env_get, remove_key, resolve_executable, set_key,
};
use super::super::{ChildEnvironment, ClientError};
use super::ClaudeLaunchOptions;

/// `claude_agent_sdk.__version__`, which the SDK exports as `CLAUDE_AGENT_SDK_VERSION`.
const SDK_VERSION: &str = "0.2.144";
/// `MINIMUM_CLAUDE_CODE_VERSION` (`:36`).
const MINIMUM_CLAUDE_CODE_VERSION: [u64; 3] = [2, 0, 0];
/// `_check_claude_version`'s `fail_after(2)` (`:1150`).
const VERSION_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
/// cmd.exe metacharacters the SDK refuses in resume values on Windows (`:44`).
const CMD_EXE_METACHARACTERS: &str = "&|<>^%!\"";

/// `_build_command` (`:562-783`) for the options the chat call site sets, minus the
/// executable. `permission_prompt` is the SDK's `can_use_tool` presence, which
/// selects `--permission-prompt-tool stdio` (`client.py`). `system_prompt_file` and
/// `strict_mcp_config` have no SDK caller; unset, they leave the argv as the SDK's.
pub(super) fn build_flags(
    options: &ClaudeLaunchOptions,
    permission_prompt: bool,
) -> Result<Vec<OsString>, ClientError> {
    let (prompt_flag, prompt): (_, OsString) =
        match (&options.system_prompt, &options.system_prompt_file) {
            (Some(_), Some(_)) => {
                return Err(ClientError::Launch(
                    "Claude takes a system prompt or a system prompt file, never both".into(),
                ));
            }
            (None, Some(file)) => ("--system-prompt-file", file.into()),
            (prompt, None) => ("--system-prompt", prompt.clone().unwrap_or_default().into()),
        };
    let mut argv: Vec<OsString> = vec![
        "--output-format".into(),
        "stream-json".into(),
        "--verbose".into(),
        prompt_flag.into(),
        prompt,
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
    if options.strict_mcp_config {
        argv.push("--strict-mcp-config".into());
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

/// The argv prefix that runs the CLI. A prepared launch's argv replaces the executable,
/// as Python's `cli_path=<shim>` does, and never falls back to the unwrapped CLI.
pub(super) fn cli_command(
    options: &ClaudeLaunchOptions,
    prepared: Option<Vec<OsString>>,
    env: &ChildEnvironment,
) -> Result<Vec<OsString>, ClientError> {
    let argv = match prepared {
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
    Ok(argv)
}

/// `_check_claude_version` (`:799-800,1144-1185`): run `<cli> -v` and warn below the
/// SDK minimum. Advisory only, so every failure is ignored. The probe uses the same
/// argv prefix and scrubbed environment as the session; Python gives it the raw
/// daemon environment. The skip is read from the daemon's environment alone.
pub(super) async fn check_version(
    options: &ClaudeLaunchOptions,
    cli: &[OsString],
    env: &ChildEnvironment,
) {
    if env_get(&options.parent_env, "CLAUDE_AGENT_SDK_SKIP_VERSION_CHECK")
        .is_some_and(|value| !value.is_empty())
    {
        return;
    }
    let Ok(mut child) = tokio::process::Command::new(&cli[0])
        .args(&cli[1..])
        .arg("-v")
        .env_clear()
        .envs(env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
    else {
        return;
    };
    let probe = async {
        if let Some(mut stdout) = child.stdout.take() {
            // One read, as anyio's `stdout.receive()` with its default `max_bytes`.
            let mut chunk = vec![0; 65_536];
            if let Ok(length) = stdout.read(&mut chunk).await
                && let Ok(output) = std::str::from_utf8(&chunk[..length])
                && let Some(version) = unsupported_version(output)
            {
                let warning = format!(
                    "Claude Code version {version} at {} is unsupported in the Agent SDK. Minimum required version is 2.0.0. Some features may not work correctly.",
                    Path::new(&cli[0]).display()
                );
                log::warn!("{}", redact(&warning, &credential_values(env)));
            }
        }
        super::terminate(&mut child);
        let _ = child.wait().await;
    };
    // Python waits without a bound after terminating; here the SDK's 2 s covers the
    // read and the exit, then the child is killed and reaped.
    if tokio::time::timeout(VERSION_PROBE_TIMEOUT, probe)
        .await
        .is_err()
    {
        let _ = child.kill().await;
    }
}

/// The leading `[0-9]+\.[0-9]+\.[0-9]+` of the stripped output when it is below
/// `MINIMUM_CLAUDE_CODE_VERSION`.
fn unsupported_version(output: &str) -> Option<&str> {
    // `str.strip` also strips U+001C..U+001F.
    let output = output
        .trim_start_matches(|c: char| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c));
    let mut rest = output;
    let mut parts = [0_u64; 3];
    for (index, part) in parts.iter_mut().enumerate() {
        if index > 0 {
            rest = rest.strip_prefix('.')?;
        }
        let after = rest.trim_start_matches(|c: char| c.is_ascii_digit());
        let digits = &rest[..rest.len() - after.len()];
        if digits.is_empty() {
            return None;
        }
        // A component past `u64` is above any minimum.
        *part = digits.parse().unwrap_or(u64::MAX);
        rest = after;
    }
    (parts < MINIMUM_CLAUDE_CODE_VERSION).then(|| &output[..output.len() - rest.len()])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flags(options: ClaudeLaunchOptions) -> Vec<String> {
        build_flags(&options, true)
            .unwrap()
            .into_iter()
            .map(|flag| flag.into_string().unwrap())
            .collect()
    }

    fn with_gobby_mcp() -> ClaudeLaunchOptions {
        ClaudeLaunchOptions {
            mcp_servers: Some(serde_json::json!({"gobby": {"command": "gmcp", "args": []}})),
            ..ClaudeLaunchOptions::default()
        }
    }

    #[test]
    fn default_flags_stay_as_the_sdk_builds_them() {
        assert_eq!(
            flags(ClaudeLaunchOptions {
                system_prompt: Some("prompt".into()),
                ..with_gobby_mcp()
            }),
            [
                "--output-format",
                "stream-json",
                "--verbose",
                "--system-prompt",
                "prompt",
                "--permission-prompt-tool",
                "stdio",
                "--mcp-config",
                r#"{"mcpServers": {"gobby": {"command": "gmcp", "args": []}}}"#,
                "--setting-sources=",
                "--input-format",
                "stream-json",
            ]
        );
    }

    #[test]
    fn strict_mcp_config_adds_only_its_flag() {
        let mut strict = flags(ClaudeLaunchOptions {
            strict_mcp_config: true,
            ..with_gobby_mcp()
        });
        let flag = strict
            .iter()
            .position(|flag| flag == "--strict-mcp-config")
            .expect("the strict flag is passed");
        strict.remove(flag);
        assert_eq!(strict, flags(with_gobby_mcp()));
    }

    #[test]
    fn a_system_prompt_file_replaces_the_prompt_argument() {
        let argv = flags(ClaudeLaunchOptions {
            system_prompt_file: Some("/private/prompt".into()),
            ..ClaudeLaunchOptions::default()
        });
        assert_eq!(argv[3..5], ["--system-prompt-file", "/private/prompt"]);
        assert!(!argv.contains(&"--system-prompt".into()), "{argv:?}");
    }

    #[test]
    fn a_system_prompt_and_its_file_are_refused_without_the_text() {
        let refused = build_flags(
            &ClaudeLaunchOptions {
                system_prompt: Some("private persona".into()),
                system_prompt_file: Some("/private/prompt".into()),
                ..ClaudeLaunchOptions::default()
            },
            true,
        );
        let Err(ClientError::Launch(message)) = refused else {
            panic!("a prompt and a prompt file must be refused");
        };
        assert!(!message.contains("private persona"), "{message}");
    }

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
    fn version_parsing_matches_the_sdk_prefix_regex() {
        assert_eq!(
            unsupported_version("\n\u{1c}1.10.3-beta (Claude Code)"),
            Some("1.10.3")
        );
        for supported in ["2.0.0", "10.0.0", "99999999999999999999.0.0"] {
            assert_eq!(unsupported_version(supported), None, "{supported}");
        }
        for unmatched in ["", "v1.0.0", "1.0", "1..0", "1.0.x"] {
            assert_eq!(unsupported_version(unmatched), None, "{unmatched}");
        }
    }

    #[test]
    fn version_parsing_keeps_the_documented_cpython_digit_limit_difference() {
        let output = format!("1.{}.0", "9".repeat(4_301));
        assert_eq!(unsupported_version(&output), Some(output.as_str()));
    }

    #[test]
    fn batch_cli_detection_matches_sdk_segments() {
        assert!(is_windows_batch_cli(OsStr::new(r"C:\npm\claude.CMD")));
        assert!(is_windows_batch_cli(OsStr::new("dir/claude.bat. ")));
        assert!(!is_windows_batch_cli(OsStr::new("/usr/local/bin/claude")));
    }
}
