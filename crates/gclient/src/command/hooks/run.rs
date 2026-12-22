//! Dormant `gobby hooks run`: a stage's verification commands from `.gobby/project.json`, run
//! and printed as `src/gobby/cli/extensions.py` and `src/gobby/hooks/verification_runner.py`
//! run and print them.

use std::ffi::OsString;
use std::fmt::Write as _;
use std::io::{self, IsTerminal};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::{Duration, Instant};

use gobby_core::project_metadata::{self, Metadata, MAX_LOCK_WAIT};
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

use super::project::{hook_stages, verification_commands, Stage, STAGES, STANDARD_COMMANDS};
use super::{extra_arguments, misused, no_such_option, printed, python_json};
use crate::command::operator::{escape_terminal_text, OperatorOutput};

#[cfg(all(test, unix))]
#[path = "../../../tests/hooks_run_verb.rs"]
mod tests;

/// The long options `gobby hooks run` declares (src/gobby/cli/extensions.py:158-165), offered
/// as suggestions.
const LONG_OPTIONS: [&str; 4] = ["--dry-run", "--help", "--json", "--verbose"];

const HELP: &str = "Usage: gobby hooks run [OPTIONS] {pre-commit|pre-push|pre-merge}

  Run verification commands for a git hook stage.

  STAGE is the hook stage to run (pre-commit, pre-push, or pre-merge).

  This command reads verification commands from .gobby/project.json and
  executes them according to the hooks configuration.

  Example configuration in project.json:

    \"verification\": {
      \"lint\": \"ruff check src/\",
      \"format\": \"ruff format --check src/\"
    },
    \"hooks\": {
      \"pre-commit\": {
        \"run\": [\"lint\", \"format\"],
        \"fail_fast\": true
      }
    }

Options:
  -v, --verbose  Show command output
  --dry-run      Show what would run without executing
  --json         Output as JSON
  --help         Show this message and exit.
";

/// Click's metavar for the stage argument.
const METAVAR: &str = "{pre-commit|pre-push|pre-merge}";
/// `_FAILURE_STDOUT_TAIL_LINES` in `extensions.py`.
const FAILURE_STDOUT_TAIL_LINES: usize = 40;
/// The environment `run_command` drops so a worktree's commands find their own environment.
const DROPPED_ENVIRONMENT: [&str; 2] = ["VIRTUAL_ENV", "VIRTUAL_ENV_PROMPT"];

/// What a run takes from the gclient process: the environment its commands inherit, a stdin
/// for each command, and whether stdout is a terminal that takes Click's colours.
pub(super) struct Host {
    pub(super) environment: Vec<(OsString, OsString)>,
    pub(super) stdin: Box<dyn Fn() -> Stdio + Send + Sync>,
    pub(super) color: bool,
}

impl Host {
    pub(super) fn current() -> Self {
        Self {
            environment: std::env::vars_os().collect(),
            stdin: Box::new(Stdio::inherit),
            color: io::stdout().is_terminal(),
        }
    }
}

/// The command line as Click parses it.
#[derive(Default)]
struct Options<'a> {
    positions: Vec<&'a str>,
    verbose: bool,
    dry_run: bool,
    json: bool,
    help: bool,
}

/// `gobby hooks run`.
pub(super) async fn run(arguments: &[&str], cwd: &Path, host: &Host) -> OperatorOutput {
    let options = match parse(arguments) {
        Ok(options) => options,
        Err(refusal) => return refusal,
    };
    if options.help {
        return printed(HELP.into());
    }
    let Some(&stage) = options.positions.first() else {
        return usage(&format!(
            "Missing argument '{METAVAR}'. Choose from:\n\tpre-commit,\n\tpre-push,\n\tpre-merge"
        ));
    };
    let Some(index) = STAGES.iter().position(|(alias, _)| *alias == stage) else {
        return usage(&format!(
            "Invalid value for '{METAVAR}': {} is not one of 'pre-commit', 'pre-push', \
             'pre-merge'.",
            escape_terminal_text(&python_repr(stage))
        ));
    };
    if options.positions.len() > 1 {
        return misused(HELP, &extra_arguments(&options.positions[1..]));
    }

    let project = project(cwd);
    let config = Config::read(project.as_ref(), index);
    if options.dry_run {
        return printed(dry_run(stage, &config));
    }
    let result = run_stage(stage, &config, cwd, host).await;
    if options.json {
        return OperatorOutput {
            exit: i32::from(!result.success),
            stdout: python_json(&result.json(options.verbose)),
            ..OperatorOutput::default()
        };
    }
    if result.skipped {
        let stdout = match (&result.skip_reason, options.verbose) {
            (Some(reason), true) => format!("Skipped: {reason}\n"),
            _ => String::new(),
        };
        return printed(stdout);
    }
    OperatorOutput {
        exit: i32::from(!result.success),
        stdout: render(&result, options.verbose, host.color),
        ..OperatorOutput::default()
    }
}

fn parse<'a>(arguments: &[&'a str]) -> Result<Options<'a>, OperatorOutput> {
    let mut options = Options::default();
    let mut positional_only = false;
    for &word in arguments {
        if positional_only || !word.starts_with('-') || word == "-" {
            options.positions.push(word);
        } else if word == "--" {
            positional_only = true;
        } else if let Some(long) = word.strip_prefix("--") {
            let (name, value) = match long.split_once('=') {
                Some((name, value)) => (name, Some(value)),
                None => (long, None),
            };
            let flag = match name {
                "verbose" => &mut options.verbose,
                "dry-run" => &mut options.dry_run,
                "json" => &mut options.json,
                "help" => &mut options.help,
                _ => {
                    let option = format!("--{name}");
                    return Err(misused(HELP, &no_such_option(&option, &LONG_OPTIONS)));
                }
            };
            if value.is_some() {
                return Err(bare(&format!("Option '--{name}' does not take a value.")));
            }
            *flag = true;
        } else {
            for letter in word.chars().skip(1) {
                if letter != 'v' {
                    return Err(misused(HELP, &no_such_option(&format!("-{letter}"), &[])));
                }
                options.verbose = true;
            }
        }
    }
    Ok(options)
}

/// A usage error under the usage line, for a message whose untrusted parts are already escaped.
fn usage(message: &str) -> OperatorOutput {
    OperatorOutput {
        exit: 2,
        stderr: format!(
            "{}\nTry 'gobby hooks run --help' for help.\n\nError: {message}\n",
            HELP.lines().next().unwrap_or_default()
        ),
        ..OperatorOutput::default()
    }
}

/// A usage error Click prints without the usage line.
fn bare(message: &str) -> OperatorOutput {
    OperatorOutput {
        exit: 2,
        stderr: format!("Error: {}\n", escape_terminal_text(message)),
        ..OperatorOutput::default()
    }
}

/// Python's `repr` of a string, as Click names an invalid choice: its quote choice, backslash
/// escapes, and `\xNN`, `\uNNNN` or `\UNNNNNNNN` for a character `char::escape_debug` would
/// escape. Where Rust's printable set differs from `str.isprintable` (combining marks, which
/// Rust escapes), the output differs: a recorded difference.
fn python_repr(value: &str) -> String {
    let quote = if value.contains('\'') && !value.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut output = String::with_capacity(value.len() + 2);
    output.push(quote);
    for character in value.chars() {
        match character {
            '\\' => output.push_str(r"\\"),
            '\t' => output.push_str(r"\t"),
            '\n' => output.push_str(r"\n"),
            '\r' => output.push_str(r"\r"),
            _ if character == quote => {
                output.push('\\');
                output.push(quote);
            }
            '\'' | '"' => output.push(character),
            _ if character.escape_debug().eq([character]) => output.push(character),
            _ => {
                let code = u32::from(character);
                let _ = if code < 0x100 {
                    write!(output, r"\x{code:02x}")
                } else if code < 0x1_0000 {
                    write!(output, r"\u{code:04x}")
                } else {
                    write!(output, r"\U{code:08x}")
                };
            }
        }
    }
    output.push(quote);
    output
}

/// The nearest `.gobby/project.json` at or above the resolved cwd, as `find_project_root` finds
/// it. A missing file and every refusal read as no project.
fn project(cwd: &Path) -> Option<Metadata> {
    let resolved = cwd.canonicalize().ok();
    let start = resolved.as_deref().unwrap_or(cwd);
    let root = start
        .ancestors()
        .find(|directory| directory.join(".gobby").join("project.json").exists())?;
    project_metadata::read(root, MAX_LOCK_WAIT).ok().flatten()
}

/// The stage's settings and the verification section, where Python's readers return them.
struct Config<'a> {
    stage: Option<Stage>,
    verification: Option<&'a serde_json::Map<String, Value>>,
}

impl<'a> Config<'a> {
    fn read(project: Option<&'a Metadata>, index: usize) -> Self {
        let stage = project
            .and_then(hook_stages)
            .and_then(|stages| stages.into_iter().nth(index));
        let verification = project
            .filter(|project| verification_commands(project).is_some())
            .and_then(|project| project.get("verification"))
            .and_then(Value::as_object);
        Self {
            stage,
            verification,
        }
    }

    /// `ProjectVerificationConfig.get_command`: a standard name reads only its own field.
    fn command(&self, name: &str) -> Option<&'a str> {
        let section = self.verification?;
        let command = if STANDARD_COMMANDS.contains(&name) {
            section.get(name)
        } else {
            section.get("custom")?.as_object()?.get(name)
        };
        command?.as_str().filter(|command| !command.is_empty())
    }
}

fn dry_run(stage: &str, config: &Config<'_>) -> String {
    let Some(settings) = config
        .stage
        .as_ref()
        .filter(|settings| !settings.run.is_empty())
    else {
        return format!("No commands configured for '{stage}'\n");
    };
    if config.verification.is_none() {
        return "No verification commands defined in project.json\n".into();
    }
    let mut output = format!("Would run for '{stage}':\n");
    for name in &settings.run {
        let name_text = escape_terminal_text(name);
        let _ = match config.command(name) {
            Some(command) => writeln!(output, "  {name_text}: {}", escape_terminal_text(command)),
            None => writeln!(output, "  {name_text}: (not defined)"),
        };
    }
    output
}

/// `VerificationResult`.
struct Outcome {
    name: String,
    command: String,
    success: bool,
    exit_code: Option<i32>,
    stdout: String,
    stderr: String,
    duration_ms: u64,
    error: Option<String>,
}

impl Outcome {
    fn failed(name: &str, command: &str, duration_ms: u64, error: String) -> Self {
        Self {
            name: name.to_owned(),
            command: command.to_owned(),
            success: false,
            exit_code: None,
            stdout: String::new(),
            stderr: String::new(),
            duration_ms,
            error: Some(error),
        }
    }

    fn undefined(name: &str) -> Self {
        let error = format!("Command '{name}' not defined in verification config");
        Self::failed(name, "", 0, error)
    }
}

/// `StageResult`.
struct StageResult<'a> {
    stage: &'a str,
    success: bool,
    skipped: bool,
    skip_reason: Option<String>,
    results: Vec<Outcome>,
}

impl StageResult<'_> {
    fn json(&self, verbose: bool) -> Value {
        let output = |text: &str| {
            if verbose {
                Value::String(text.to_owned())
            } else {
                Value::Null
            }
        };
        let results: Vec<Value> = self
            .results
            .iter()
            .map(|result| {
                json!({
                    "name": result.name,
                    "command": result.command,
                    "success": result.success,
                    "exit_code": result.exit_code,
                    "duration_ms": result.duration_ms,
                    "skipped": false,
                    "skip_reason": null,
                    "error": result.error,
                    "stdout": output(&result.stdout),
                    "stderr": output(&result.stderr),
                })
            })
            .collect();
        json!({
            "stage": self.stage,
            "success": self.success,
            "skipped": self.skipped,
            "skip_reason": self.skip_reason,
            "results": results,
        })
    }
}

async fn run_stage<'a>(
    stage: &'a str,
    config: &Config<'_>,
    cwd: &Path,
    host: &Host,
) -> StageResult<'a> {
    let skipped = |reason: String| StageResult {
        stage,
        success: true,
        skipped: true,
        skip_reason: Some(reason),
        results: Vec::new(),
    };
    let Some(settings) = config.stage.as_ref() else {
        return skipped("No hooks configured in project.json".into());
    };
    if !settings.enabled {
        return skipped(format!("Hook stage '{stage}' is disabled"));
    }
    if settings.run.is_empty() {
        return skipped(format!("No commands configured for '{stage}'"));
    }
    let mut result = StageResult {
        stage,
        success: false,
        skipped: false,
        skip_reason: None,
        results: Vec::new(),
    };
    if config.verification.is_none() {
        let names = if settings.fail_fast {
            &settings.run[..1]
        } else {
            &settings.run[..]
        };
        result.results = names.iter().map(|name| Outcome::undefined(name)).collect();
        return result;
    }
    result.success = true;
    for name in &settings.run {
        let outcome = match config.command(name) {
            Some(command) => run_command(name, command, cwd, settings.timeout, host).await,
            None => Outcome::undefined(name),
        };
        let passed = outcome.success;
        result.results.push(outcome);
        if !passed {
            result.success = false;
            if settings.fail_fast {
                break;
            }
        }
    }
    result
}

/// `run_command`: `/bin/sh -c` in the physical cwd, as `spawn.run`'s `cd -P` leaves it, with
/// the parent's environment less the virtualenv pair and its stdin. A timeout kills and reaps
/// the shell and returns at once, without waiting for anything still holding its pipes.
async fn run_command(name: &str, command: &str, cwd: &Path, timeout: i64, host: &Host) -> Outcome {
    let started = Instant::now();
    let elapsed = || u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let physical: PathBuf = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    let mut process = Command::new("/bin/sh");
    process
        .arg("-c")
        .arg(command)
        .current_dir(&physical)
        .env_clear()
        .envs(
            host.environment
                .iter()
                .filter(|(key, _)| !DROPPED_ENVIRONMENT.iter().any(|dropped| key == dropped))
                .map(|(key, value)| (key, value)),
        )
        .env("PWD", &physical)
        .stdin((host.stdin)())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = match process.spawn() {
        Ok(child) => child,
        Err(error) => return Outcome::failed(name, command, elapsed(), error.to_string()),
    };
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    // A timeout past tokio's horizon falls back to a far-future deadline: no timeout.
    let limit = Duration::from_secs(u64::try_from(timeout.max(0)).unwrap_or(0));
    let finished = tokio::time::timeout(limit, async {
        tokio::join!(read_all(stdout), read_all(stderr), child.wait())
    })
    .await;
    let (stdout, stderr, status) = match finished {
        Ok(finished) => finished,
        Err(_) => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            let error = format!("Command timed out after {timeout} seconds");
            return Outcome::failed(name, command, elapsed(), error);
        }
    };
    let (stdout, stderr, status) = match (stdout, stderr, status) {
        (Ok(stdout), Ok(stderr), Ok(status)) => (stdout, stderr, status),
        (Err(error), _, _) | (_, Err(error), _) | (_, _, Err(error)) => {
            return Outcome::failed(name, command, elapsed(), error.to_string())
        }
    };
    let exit_code = return_code(status);
    Outcome {
        name: name.to_owned(),
        command: command.to_owned(),
        success: exit_code == Some(0),
        exit_code,
        stdout: text(&stdout),
        stderr: text(&stderr),
        duration_ms: elapsed(),
        error: None,
    }
}

async fn read_all(stream: Option<impl AsyncRead + Unpin>) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    if let Some(mut stream) = stream {
        stream.read_to_end(&mut bytes).await?;
    }
    Ok(bytes)
}

/// `Popen.returncode`: the exit status, or the negated signal that ended the process.
fn return_code(status: ExitStatus) -> Option<i32> {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        status
            .code()
            .or_else(|| status.signal().map(|signal| -signal))
    }
    #[cfg(not(unix))]
    {
        status.code()
    }
}

/// Text-mode output: lossy UTF-8 (a recorded difference) with universal newlines.
fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .replace("\r\n", "\n")
        .replace('\r', "\n")
}

fn render(result: &StageResult<'_>, verbose: bool, color: bool) -> String {
    let mut output = String::new();
    for outcome in &result.results {
        let name = escape_terminal_text(&outcome.name);
        let duration = outcome.duration_ms;
        if outcome.success {
            let mark = style(&format!("✓ {name}"), "32", color);
            let _ = writeln!(output, "{mark} ({duration}ms)");
        } else {
            let mark = style(&format!("✗ {name}"), "31", color);
            let _ = writeln!(output, "{mark} ({duration}ms)");
            if let Some(error) = &outcome.error {
                let _ = writeln!(output, "    Error: {}", escape_terminal_text(error));
            }
            if verbose && !outcome.stderr.is_empty() {
                let _ = writeln!(output, "    stderr:\n{}", indent(&outcome.stderr, 6));
            } else if !outcome.stderr.is_empty() {
                let first = outcome
                    .stderr
                    .trim_matches(is_python_space)
                    .split('\n')
                    .next()
                    .unwrap_or_default();
                if !first.is_empty() {
                    let _ = writeln!(output, "    {}", escape_terminal_text(first));
                }
            }
            if !verbose && !outcome.stdout.is_empty() {
                let lines = split_lines(outcome.stdout.trim_end_matches(is_python_space));
                let tail =
                    lines[lines.len().saturating_sub(FAILURE_STDOUT_TAIL_LINES)..].join("\n");
                let _ = writeln!(output, "    stdout tail:\n{}", indent(&tail, 6));
            }
        }
        if verbose && !outcome.stdout.is_empty() {
            let _ = writeln!(output, "    stdout:\n{}", indent(&outcome.stdout, 6));
        }
    }
    if !result.results.is_empty() {
        let passed = result
            .results
            .iter()
            .filter(|outcome| outcome.success)
            .count();
        let failed = result.results.len() - passed;
        let _ = write!(output, "\nPassed: {passed}, Failed: {failed}, Skipped: 0\n");
    }
    output
}

/// `click.style(text, fg=...)`, which `click.echo` keeps only on a terminal.
fn style(text: &str, color_code: &str, color: bool) -> String {
    if color {
        format!("\u{1b}[{color_code}m{text}\u{1b}[0m")
    } else {
        text.to_owned()
    }
}

/// `_indent`: strip, split on newlines and prefix every line, each line escaped.
fn indent(text: &str, spaces: usize) -> String {
    let prefix = " ".repeat(spaces);
    text.trim_matches(is_python_space)
        .split('\n')
        .map(|line| format!("{prefix}{}", escape_terminal_text(line)))
        .collect::<Vec<_>>()
        .join("\n")
}

/// `str.splitlines` after universal newlines: the line boundaries other than `\r`.
fn split_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut lines: Vec<&str> = text
        .split([
            '\n', '\u{b}', '\u{c}', '\u{1c}', '\u{1d}', '\u{1e}', '\u{85}', '\u{2028}', '\u{2029}',
        ])
        .collect();
    if lines.last() == Some(&"") {
        lines.pop();
    }
    lines
}

/// `str.isspace`, which `strip` uses: Rust's whitespace plus the separators U+001C..=U+001F.
fn is_python_space(character: char) -> bool {
    character.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&character)
}
