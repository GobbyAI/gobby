//! The read-only gcode tool runtime for daemon-owned generation.

use std::ffi::OsStr;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use gobby_core::ai::generation::{
    ToolCall, ToolError, ToolExecutor, ToolLoopLimits, ToolPolicy, ToolSchema,
};
use gobby_core::child::{
    Capture, Captured, ChildSpec, EnvPolicy, LeaderExit, LookupMode, ProviderEnvironment,
    RunOutcome, RunSpec, resolve_executable, run_blocking,
};
use serde_json::{Value, json};

const READ_ONLY_COMMANDS: &[&str] = &[
    "search",
    "search-symbol",
    "search-text",
    "search-content",
    "grep",
    "outline",
    "symbol",
    "symbols",
    "symbol-at",
    "repo-outline",
    "tree",
    "kinds",
    "callers",
    "callees",
    "usages",
    "imports",
    "path",
    "blast-radius",
    "graph",
];
const METACHARACTERS: &str = ";&|\x60$<>\n\r\0";
const STRIPPED_ENV: &[&str] = &[
    "DATABASE_URL",
    "GCODE_DATABASE_URL",
    "GOBBY_POSTGRES_DSN",
    "GOBBY_AGENT_API_TOKEN",
];
const STDERR_CAP: usize = 2048;

pub(super) fn validate_read_only_policy(policy: &ToolPolicy) -> Result<(), ToolError> {
    if policy.cli != "gcode" || policy.allow_mutation || policy.tools.is_empty() {
        return Err(tool_error(
            "expected a nonempty read-only gcode tool policy",
        ));
    }
    Ok(())
}

pub(super) fn validate_read_only_command(command: &str) -> Result<(), ToolError> {
    if !READ_ONLY_COMMANDS.contains(&command) {
        return Err(tool_error(
            "gcode subcommand is outside the read-only allowlist",
        ));
    }
    Ok(())
}

/// Executes the admitted gcode subcommands in one project.
pub struct ToolRuntime {
    tools: Vec<(String, String)>,
    project: PathBuf,
    limits: ToolLoopLimits,
    environment: ProviderEnvironment,
}

impl ToolRuntime {
    /// Builds the runtime from the admitted policy and trusted project and environment.
    pub fn new(
        policy: ToolPolicy,
        project: PathBuf,
        limits: ToolLoopLimits,
        environment: ProviderEnvironment,
    ) -> Result<Self, ToolError> {
        validate_read_only_policy(&policy)?;
        limits
            .validate()
            .map_err(|error| tool_error(error.to_string()))?;
        let mut tools = Vec::new();
        for command in policy.tools {
            validate_read_only_command(&command)?;
            let name = format!("gcode_{}", command.replace('-', "_"));
            if !tools.iter().any(|(existing, _)| existing == &name) {
                tools.push((name, command));
            }
        }
        Ok(Self {
            tools,
            project,
            limits,
            environment,
        })
    }

    fn validate_invocation(&self, command: &str, args: &[&str]) -> Result<(), ToolError> {
        if command == "graph" && args.first() != Some(&"view") {
            return Err(tool_error("gcode graph only permits the view subcommand"));
        }
        for (index, arg) in args.iter().enumerate() {
            let project_override = if *arg == "--project" {
                Some(args.get(index + 1).copied().unwrap_or_default())
            } else {
                arg.strip_prefix("--project=")
            };
            if project_override.is_some_and(|value| Path::new(value) != self.project) {
                return Err(tool_error("gcode project must match the admitted project"));
            }
        }
        Ok(())
    }

    fn run(&self, command: &str, args: &[&str]) -> String {
        let cap = self.limits.max_bytes_per_tool_result;
        if !self.project.is_dir() {
            return capped("[error: tool working directory unavailable]".into(), cap);
        }
        let path = self.environment.iter().find_map(|(key, value)| {
            (key == "PATH" || (cfg!(windows) && key.eq_ignore_ascii_case("PATH")))
                .then_some(value.as_os_str())
        });
        let Some(executable) = resolve_executable(
            OsStr::new("gcode"),
            &self.project,
            path,
            LookupMode::AbsolutePathOnly,
        ) else {
            return capped("[error: executable 'gcode' not found]".into(), cap);
        };
        let seconds = self.limits.tool_timeout_seconds;
        let Some(deadline) = Instant::now().checked_add(Duration::from_secs(seconds)) else {
            return capped(
                "[error: tool timeout exceeds the supported duration]".into(),
                cap,
            );
        };
        let child = ChildSpec::new(executable, &self.project)
            .args(std::iter::once(command).chain(args.iter().copied()))
            .env(
                self.environment.clone(),
                EnvPolicy::Inherit {
                    remove: STRIPPED_ENV,
                    overlay: ProviderEnvironment::new(),
                },
            );
        let spec = RunSpec {
            child,
            stdin: None,
            stdout: Capture::Head(cap),
            stderr: Capture::Tail(STDERR_CAP),
            leader_exit: LeaderExit::AwaitEof,
        };
        let text = match run_blocking(spec, deadline) {
            RunOutcome::Exited { code, capture, .. } => captured_text(code, capture, cap),
            RunOutcome::Signaled {
                signal, capture, ..
            } => captured_text(-signal, capture, cap),
            RunOutcome::TimedOut { .. } => format!("[error: tool timed out after {seconds}s]"),
            RunOutcome::SpawnFailed(_) => "[error: could not run gcode]".into(),
            RunOutcome::Cancelled { .. } | RunOutcome::StageUnmet { .. } => {
                "[error: gcode execution interrupted]".into()
            }
        };
        capped(text, cap)
    }
}

impl ToolExecutor for ToolRuntime {
    fn schemas(&self) -> Vec<ToolSchema> {
        self.tools.iter().map(|(name, command)| ToolSchema {
            name: name.clone(),
            description: format!("Run read-only gcode {command} for repository investigation."),
            parameters: json!({
                "type": "object",
                "properties": {
                    "args": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": format!("Arguments for gcode {command} (flags and positionals).")
                    }
                },
                "required": [],
                "additionalProperties": false
            }),
        }).collect()
    }

    fn execute(&self, call: &ToolCall) -> Result<String, ToolError> {
        let (_, command) = self
            .tools
            .iter()
            .find(|(name, _)| name == &call.name)
            .ok_or_else(|| tool_error("tool is not exposed by this gcode policy"))?;
        let args = arguments(&call.arguments)?;
        self.validate_invocation(command, &args)?;
        Ok(self.run(command, &args))
    }
}

fn arguments(input: &Value) -> Result<Vec<&str>, ToolError> {
    if input.is_null() {
        return Ok(Vec::new());
    }
    let object = input
        .as_object()
        .ok_or_else(|| tool_error("tool arguments must be an object"))?;
    let Some(value) = object.get("args").filter(|value| !value.is_null()) else {
        return Ok(Vec::new());
    };
    let args = value
        .as_array()
        .ok_or_else(|| tool_error("tool args must be an array of strings"))?;
    args.iter()
        .map(|value| {
            let arg = value
                .as_str()
                .ok_or_else(|| tool_error("tool args must be an array of strings"))?;
            if arg.contains(|character| METACHARACTERS.contains(character)) {
                return Err(tool_error(
                    "tool argument contains a prohibited metacharacter",
                ));
            }
            Ok(arg)
        })
        .collect()
}

fn captured_text(code: i32, capture: Captured, cap: usize) -> String {
    if capture.io.is_some() {
        return "[error: could not capture gcode output]".into();
    }
    let mut text = decode_utf8(&capture.stdout);
    if capture.stdout_total > cap as u64 {
        let shown = text.len();
        let _ = write!(
            text,
            "\n[output truncated: first {shown} of {} bytes shown (cap {cap}). Narrow the query (gcode supports --limit/--offset) or drill down by symbol.]",
            capture.stdout_total,
        );
    }
    if code != 0 {
        let mut tail = decode_utf8(&capture.stderr);
        if capture.stderr_total > STDERR_CAP as u64 {
            let shown = tail.len();
            let _ = write!(
                tail,
                "\n[stderr: last {shown} of {} bytes (cap {STDERR_CAP})]",
                capture.stderr_total
            );
        }
        if !text.is_empty() {
            text.push('\n');
        }
        let _ = write!(text, "[exit {code}: {tail}]");
    }
    text
}

fn decode_utf8(bytes: &[u8]) -> String {
    bytes.utf8_chunks().map(|chunk| chunk.valid()).collect()
}

fn capped(mut text: String, cap: usize) -> String {
    let mut end = cap.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text
}

fn tool_error(message: impl Into<String>) -> ToolError {
    ToolError {
        message: message.into(),
    }
}
