//! Dormant `gobby hooks status`, `enable` and `disable`, as `src/gobby/cli/extensions.py`
//! prints them. The current project is the cwd's `.gobby/project.json`, read and written
//! through the shared `gobby_core::project_metadata` contract.

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use gobby_core::project_metadata::{self, Metadata, MetadataRefusal, MAX_LOCK_WAIT};
use reqwest::{Method, StatusCode};
use serde_json::{json, Map, Value};

use super::{
    extra_arguments, failed, misused, parse, parse_failure, printed, python_json, python_str,
    truthy, TEST_DEADLINE,
};
use crate::command::operator::{escape_terminal_text, OperatorClient, OperatorOutput};

#[cfg(all(test, unix))]
#[path = "../../../tests/hooks_project_verbs.rs"]
mod tests;

const STATUS_HELP: &str = "Usage: gobby hooks status [OPTIONS]

  Show current hooks configuration from project.json.

  Displays global install status, per-project disable status, and which
  verification commands are configured for git hook stages.

Options:
  --json  Output as JSON
  --help  Show this message and exit.
";
const ENABLE_HELP: &str = "Usage: gobby hooks enable [OPTIONS]

  Re-enable hooks for the current project.

  Removes hooks_disabled from .gobby/project.json.

Options:
  --help  Show this message and exit.
";
const DISABLE_HELP: &str = "Usage: gobby hooks disable [OPTIONS]

  Disable hooks for the current project.

  Sets hooks_disabled: true in .gobby/project.json. Global hooks will pass
  through silently for this project.

Options:
  --help  Show this message and exit.
";

/// `ProjectVerificationConfig`'s standard fields, in `all_commands` order.
pub(super) const STANDARD_COMMANDS: [&str; 9] = [
    "unit_tests",
    "type_check",
    "lint",
    "format",
    "build",
    "doc_tests",
    "integration",
    "security",
    "code_review",
];
/// Hook stages as `(alias, field name)`; the alias wins when both are present.
pub(super) const STAGES: [(&str, &str); 3] = [
    ("pre-commit", "pre_commit"),
    ("pre-push", "pre_push"),
    ("pre-merge", "pre_merge"),
];

/// `gobby hooks status`. `env` stands in for the process environment.
pub(super) async fn status(
    arguments: &[&str],
    cwd: &Path,
    client: &OperatorClient,
    env: &dyn Fn(&str) -> Option<String>,
) -> OperatorOutput {
    let parsed = match parse(arguments, false, true) {
        Ok(parsed) => parsed,
        Err(error) => return parse_failure(STATUS_HELP, error),
    };
    if parsed.help {
        return printed(STATUS_HELP.into());
    }
    if !parsed.positions.is_empty() {
        return misused(STATUS_HELP, &extra_arguments(&parsed.positions));
    }

    let hooks_dir = hooks_dir(env);
    let installed = hooks_dir
        .as_ref()
        .is_some_and(|dir| dir.join("validate_settings.py").exists());
    // A missing file and every refusal read as no project, as Python's failed reads do.
    let project = project_metadata::read(cwd, MAX_LOCK_WAIT).ok().flatten();
    let hooks_disabled = project
        .as_ref()
        .and_then(|project| project.get("hooks_disabled").cloned())
        .unwrap_or(Value::Bool(false));
    let env_disabled = env("GOBBY_HOOKS_DISABLED").as_deref() == Some("1");
    let commands = project.as_ref().and_then(verification_commands);
    let stages = project.as_ref().and_then(hook_stages);
    let rtk = rtk_status(client).await;

    if parsed.json {
        let verification: Map<String, Value> = commands
            .unwrap_or_default()
            .into_iter()
            .map(|(name, command)| (name, Value::String(command)))
            .collect();
        let mut hooks = Map::new();
        for (index, (alias, _)) in STAGES.iter().enumerate() {
            let stage = stages
                .as_ref()
                .map_or(Value::Null, |stages| stages[index].dump());
            hooks.insert((*alias).into(), stage);
        }
        return printed(python_json(&json!({
            "global_installed": installed,
            "hooks_disabled": hooks_disabled,
            "env_disabled": env_disabled,
            "verification": verification,
            "rtk": rtk,
            "hooks": hooks,
        })));
    }

    let text = |value: &Value| escape_terminal_text(&python_str(value)).into_owned();
    let mut out = String::from("Global Hooks:\n");
    match (installed, &hooks_dir) {
        (true, Some(dir)) => {
            let _ = writeln!(
                out,
                "  Installed: {}",
                escape_terminal_text(&dir.display().to_string())
            );
        }
        _ => out.push_str("  Not installed (run 'gobby install')\n"),
    }
    out.push_str("\nPer-Project Status:\n");
    out.push_str(if truthy(&hooks_disabled) {
        "  Hooks: DISABLED (hooks_disabled in .gobby/project.json)\n"
    } else if env_disabled {
        "  Hooks: DISABLED (GOBBY_HOOKS_DISABLED env var set)\n"
    } else {
        "  Hooks: enabled\n"
    });

    let field = |name: &str| rtk.get(name).unwrap_or(&Value::Null);
    out.push_str("\nRTK Command Rewrite:\n");
    let _ = writeln!(out, "  Health: {}", text(field("health")));
    if truthy(field("binary_path")) {
        let _ = writeln!(out, "  Binary: {}", text(field("binary_path")));
        let version = field("version");
        let version = if truthy(version) {
            text(version)
        } else {
            "unknown".into()
        };
        let _ = writeln!(out, "  Version: {version}");
    }
    if rtk.get("rule_enabled").is_some() {
        let rule = if truthy(field("rule_enabled")) {
            "enabled"
        } else {
            "disabled"
        };
        let _ = writeln!(out, "  Rule: {rule}");
    }
    if let Value::Array(conflicts) = field("direct_artifact_conflicts") {
        for conflict in conflicts {
            let _ = writeln!(out, "  Conflict: {}", text(conflict));
        }
    }
    if truthy(field("error")) {
        let _ = writeln!(out, "  Error: {}", text(field("error")));
    }

    out.push_str("\nVerification Commands:\n");
    match commands.filter(|commands| !commands.is_empty()) {
        Some(commands) => {
            for (name, command) in commands {
                let _ = writeln!(
                    out,
                    "  {}: {}",
                    escape_terminal_text(&name),
                    escape_terminal_text(&command)
                );
            }
        }
        None => out.push_str("  (none configured)\n"),
    }

    out.push_str("\nHook Stages:\n");
    let Some(stages) = stages else {
        out.push_str("  (none configured)\n");
        return printed(out);
    };
    for ((alias, _), stage) in STAGES.iter().zip(&stages) {
        if stage.run.is_empty() {
            let _ = writeln!(out, "  {alias}: (no commands)");
            continue;
        }
        let state = if stage.enabled { "enabled" } else { "disabled" };
        let run = escape_terminal_text(&stage.run.join(", ")).into_owned();
        let fail_fast = if stage.fail_fast { "True" } else { "False" };
        let _ = write!(
            out,
            "  {alias} ({state}):\n    run: {run}\n    fail_fast: {fail_fast}\n    timeout: {}s\n",
            stage.timeout
        );
    }
    printed(out)
}

/// `GOBBY_HOOKS_DIR`, else `<gobby home>/hooks`. Gobby home follows Python's
/// `get_gobby_home`: a non-blank `GOBBY_HOME` with `~` expanded, else `~/.gobby`.
fn hooks_dir(env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    if let Some(dir) = env("GOBBY_HOOKS_DIR") {
        return Some(PathBuf::from(dir));
    }
    let home = match env("GOBBY_HOME").filter(|home| !home.trim().is_empty()) {
        Some(home) => match home.strip_prefix('~') {
            Some(rest) if rest.is_empty() || rest.starts_with('/') => {
                std::env::home_dir()?.join(rest.trim_start_matches('/'))
            }
            _ => PathBuf::from(home),
        },
        None => std::env::home_dir()?.join(".gobby"),
    };
    Some(home.join("hooks"))
}

/// The RTK section: the route's object as sent, or Python's failed-read shape. A failing
/// status shows alone, so no route body reaches the terminal.
///
/// Activation condition: no daemon serves `GET /api/rtk/status` yet. A later dormant Verbs 6
/// pair under #26049 adds it (coordinator ruling 34ea7a3b). Until then this always prints the
/// failed-read shape, where Python reads the database.
async fn rtk_status(client: &OperatorClient) -> Value {
    let error = match client
        .request_with_deadline(
            Method::GET,
            &["api", "rtk", "status"],
            &[],
            None,
            None,
            TEST_DEADLINE,
        )
        .await
    {
        Ok(reply) if reply.status == StatusCode::OK => match reply.body {
            Some(Value::Object(status)) => return Value::Object(status),
            _ => "daemon returned a non-object reply".to_owned(),
        },
        Ok(reply) => format!("HTTP {}", reply.status.as_u16()),
        Err(error) => error.message,
    };
    json!({"health": "unknown", "error": error})
}

/// `ProjectVerificationConfig.all_commands()`, or `None` where Python's reader returns none.
/// Types are checked strictly; Pydantic's lax coercion is a recorded difference.
pub(super) fn verification_commands(project: &Metadata) -> Option<Vec<(String, String)>> {
    let section = project
        .get("verification")
        .filter(|section| truthy(section))?;
    let section = section.as_object()?;
    let mut commands = Vec::new();
    for name in STANDARD_COMMANDS {
        match section.get(name) {
            None | Some(Value::Null) => {}
            Some(Value::String(command)) => {
                if !command.is_empty() {
                    commands.push((name.to_owned(), command.clone()));
                }
            }
            Some(_) => return None,
        }
    }
    let custom = match section.get("custom") {
        None => Map::new(),
        Some(Value::Object(custom)) => custom.clone(),
        Some(_) => return None,
    };
    for (name, command) in custom {
        let Value::String(command) = command else {
            return None;
        };
        // dict.update: an existing key keeps its place and takes the new value.
        match commands.iter_mut().find(|(existing, _)| *existing == name) {
            Some(entry) => entry.1 = command,
            None => commands.push((name, command)),
        }
    }
    Some(commands)
}

/// One `HookStageConfig`, with Python's defaults.
pub(super) struct Stage {
    pub(super) run: Vec<String>,
    pub(super) fail_fast: bool,
    pub(super) timeout: i64,
    pub(super) enabled: bool,
}

impl Stage {
    fn parse(value: Option<&Value>) -> Option<Self> {
        let mut stage = Self {
            run: Vec::new(),
            fail_fast: true,
            timeout: 300,
            enabled: true,
        };
        let Some(value) = value else {
            return Some(stage);
        };
        let fields = value.as_object()?;
        if let Some(run) = fields.get("run") {
            stage.run = run
                .as_array()?
                .iter()
                .map(|command| command.as_str().map(str::to_owned))
                .collect::<Option<_>>()?;
        }
        if let Some(fail_fast) = fields.get("fail_fast") {
            stage.fail_fast = fail_fast.as_bool()?;
        }
        if let Some(timeout) = fields.get("timeout") {
            stage.timeout = timeout.as_i64()?;
        }
        if let Some(enabled) = fields.get("enabled") {
            stage.enabled = enabled.as_bool()?;
        }
        Some(stage)
    }

    fn dump(&self) -> Value {
        json!({
            "run": self.run,
            "fail_fast": self.fail_fast,
            "timeout": self.timeout,
            "enabled": self.enabled,
        })
    }
}

/// `HooksConfig`'s three stages, or `None` where Python's reader returns none.
pub(super) fn hook_stages(project: &Metadata) -> Option<Vec<Stage>> {
    let section = project.get("hooks").filter(|section| truthy(section))?;
    let section = section.as_object()?;
    STAGES
        .iter()
        .map(|(alias, field)| Stage::parse(section.get(*alias).or_else(|| section.get(*field))))
        .collect()
}

/// `gobby hooks enable`.
pub(super) fn enable(arguments: &[&str], cwd: &Path) -> OperatorOutput {
    update(
        arguments,
        cwd,
        ENABLE_HELP,
        "Hooks re-enabled for this project.\n",
        |project| {
            project.shift_remove("hooks_disabled");
        },
    )
}

/// `gobby hooks disable`.
pub(super) fn disable(arguments: &[&str], cwd: &Path) -> OperatorOutput {
    update(
        arguments,
        cwd,
        DISABLE_HELP,
        "Hooks disabled for this project.\nHooks will pass through silently until re-enabled.\n",
        |project| {
            project.insert("hooks_disabled".into(), Value::Bool(true));
        },
    )
}

/// Python's `_update_cwd_project_json`: lock, strictly read, change and publish the cwd's
/// project.json, or exit 1 with the reason.
fn update(
    arguments: &[&str],
    cwd: &Path,
    help: &str,
    done: &str,
    change: impl FnOnce(&mut Metadata),
) -> OperatorOutput {
    let parsed = match parse(arguments, false, false) {
        Ok(parsed) => parsed,
        Err(error) => return parse_failure(help, error),
    };
    if parsed.help {
        return printed(help.into());
    }
    if !parsed.positions.is_empty() {
        return misused(help, &extra_arguments(&parsed.positions));
    }
    let gobby = cwd.join(".gobby");
    let marker = gobby.join("project.json");
    if !marker.exists() {
        return OperatorOutput {
            exit: 1,
            stdout: "Run 'gobby init' first to initialize this project.\n".into(),
            stderr: "No .gobby/project.json found in current directory.\n".into(),
        };
    }
    let guard = match project_metadata::lock(cwd, MAX_LOCK_WAIT) {
        Ok(guard) => guard,
        Err(refusal) => return refused(&gobby, &marker, refusal),
    };
    let mut project = match guard.read() {
        Ok(Some(project)) => project,
        // Gone since the check: Python publishes nothing and still reports success.
        Ok(None) => return printed(done.into()),
        Err(refusal) => return refused(&gobby, &marker, refusal),
    };
    change(&mut project);
    #[cfg(unix)]
    let written = guard.replace_preserving_mode(&project, u64::MAX);
    #[cfg(not(unix))]
    let written = guard.replace(&project);
    match written {
        Ok(()) => printed(done.into()),
        Err(error) => failed(format!(
            "Failed to write project.json: {}{}\n",
            escape_terminal_text(&error.to_string()),
            shared_dir_hint(&gobby)
        )),
    }
}

/// The one-step fix when `.gobby` is writable by group or others (a umask-002 default), which
/// gcore refuses and Python accepts. Message text only: gcore has already refused.
#[cfg(unix)]
fn shared_dir_hint(gobby: &Path) -> &'static str {
    use std::os::unix::fs::PermissionsExt;
    match fs::metadata(gobby) {
        Ok(meta) if meta.permissions().mode() & 0o022 != 0 => " (run: chmod g-w,o-w .gobby)",
        _ => "",
    }
}

#[cfg(not(unix))]
fn shared_dir_hint(_gobby: &Path) -> &'static str {
    ""
}

/// A refusal in Python's words where Python has them, else a sentence naming the reason.
fn refused(gobby: &Path, marker: &Path, refusal: MetadataRefusal) -> OperatorOutput {
    let at = format!("Project metadata at {}", marker.display());
    let message = match refusal {
        MetadataRefusal::Malformed => {
            let detail = match fs::read(marker) {
                Ok(bytes) => serde_json::from_slice::<Value>(&bytes)
                    .err()
                    .map_or_else(String::new, |error| error.to_string()),
                Err(error) => error.to_string(),
            };
            format!("Failed to read project.json: {at} is not valid UTF-8 JSON: {detail}")
        }
        MetadataRefusal::NotObject => format!(
            "Failed to read project.json: {at} is not a JSON object (found {})",
            python_type(marker)
        ),
        MetadataRefusal::Unreadable(kind) => format!(
            "Failed to update project.json: {at} could not be read: {}",
            std::io::Error::from(kind)
        ),
        MetadataRefusal::LockDeadline => format!(
            "Failed to update project.json: Project metadata lock for {} was not acquired: \
             durable file lock deadline exceeded",
            marker.display()
        ),
        MetadataRefusal::MetadataInvalid => {
            format!(
                "Failed to update project.json: {at} {}",
                invalid_reason(marker)
            )
        }
        MetadataRefusal::DirectoryInvalid => format!(
            "Failed to update project.json: {} is a symbolic link or not a directory",
            gobby.display()
        ),
        MetadataRefusal::LockInvalid => format!(
            "Failed to update project.json: the lock file {} is unsafe to lock",
            gobby.join(".project.json.lock").display()
        ),
        MetadataRefusal::PendingRecovery => format!(
            "Failed to update project.json: an interrupted project.json update is pending \
             recovery in {}",
            gobby.join(".project-update-recovery").display()
        ),
        MetadataRefusal::RecoveryInvalid => format!(
            "Failed to update project.json: {} is not an owner-only directory",
            gobby.join(".project-update-recovery").display()
        ),
    };
    failed(format!("{}\n", escape_terminal_text(&message)))
}

/// Python's type name for the value a non-object marker holds. Message text only: the
/// refusal is already decided.
fn python_type(marker: &Path) -> &'static str {
    let value = fs::read(marker)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
    match value {
        Some(Value::Array(_)) => "list",
        Some(Value::String(_)) => "str",
        Some(Value::Bool(_)) => "bool",
        Some(Value::Null) => "NoneType",
        Some(Value::Number(number)) if number.is_f64() => "float",
        Some(Value::Number(_)) => "int",
        Some(Value::Object(_)) | None => "unknown",
    }
}

/// Which of gcore's marker checks failed, read from one `lstat`. Message text only: gcore has
/// already refused, so a race here can mislabel the refusal but never permit a write.
fn invalid_reason(marker: &Path) -> &'static str {
    match fs::symlink_metadata(marker) {
        Ok(meta) if meta.file_type().is_symlink() => "is a symbolic link",
        Ok(meta) if !meta.is_file() => "is not a regular file",
        Ok(meta) if link_count(&meta) > 1 => "has more than one hard link",
        // gcore also refuses a foreign owner and a failed temp-file sweep; std cannot tell
        // these apart without the effective uid, so the text names the requirement.
        _ => "is not a single-link regular file owned by the current user",
    }
}

#[cfg(unix)]
fn link_count(meta: &fs::Metadata) -> u64 {
    std::os::unix::fs::MetadataExt::nlink(meta)
}

#[cfg(not(unix))]
fn link_count(_meta: &fs::Metadata) -> u64 {
    1
}
