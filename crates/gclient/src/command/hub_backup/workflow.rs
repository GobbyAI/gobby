use std::ffi::{OsStr, OsString};
use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Deserialize;

use super::{OperatorContext, OperatorOutput};
use crate::command::operator::escape_terminal_text;

pub(super) const DATABASE_ENV: &str = "GOBBY_DATABASE_URL";
const NAME: &str = "hub-backup";
const BACKUP_USAGE: &str = "[OPTIONS] [COMMAND] [ARGS]...";
const RESTORE_USAGE: &str = "[OPTIONS] BACKUP_ROOT";
const RESTORE: &str = "hub-backup restore";

const HELP: &str = concat!(
    "Usage: gobby hub-backup [OPTIONS] [COMMAND] [ARGS]...\n\n",
    "  Back up every hub datastore and prove each artifact restores.\n\n",
    "Options:\n",
    "  --output DIRECTORY  Backup directory (default: ~/.gobby/backups/hub/<UTC\n",
    "                      timestamp>).\n",
    "  --json              Print the manifest path and a store summary as JSON.\n",
    "  --force             Interrupt an active restart-protected cron run and\n",
    "                      bypass unresolved session handoffs (the run resumes\n",
    "                      after the next start)\n",
    "  --wait              Wait for protected cron runs and unresolved session\n",
    "                      handoffs before backing up\n",
    "  --help              Show this message and exit.\n\n",
    "Commands:\n",
    "  restore  Restore PostgreSQL from a verified hub backup into an explicit...\n",
);

const RESTORE_HELP: &str = concat!(
    "Usage: gobby hub-backup restore [OPTIONS] BACKUP_ROOT\n\n",
    "  Restore PostgreSQL and files_home from a verified hub backup.\n\n",
    "Options:\n",
    "  --database-url TEXT  Target database URL.\n",
    "  --clean              Drop existing PostgreSQL objects before restoring.\n",
    "  --yes                Restore without asking for confirmation.\n",
    "  --help               Show this message and exit.\n",
);

pub(super) trait Host {
    fn variable(&self, name: &str) -> Option<OsString>;
    fn admission(&self) -> Result<(), String>;
    async fn daemon_running(&self) -> Result<bool, String>;
    async fn start_proof(&self) -> Result<(), String>;
    async fn handoff(&self, force: bool, wait: bool) -> Result<(), String>;
    async fn protected_runs(&self, force: bool, wait: bool) -> Result<Vec<String>, String>;
    async fn stop(&self, force: bool, wait: bool) -> Result<(), String>;
    async fn original_daemon_gone(&self) -> Result<bool, String>;
    async fn one_shot(&self, command: &mut Command) -> OperatorOutput;
    async fn start(&self) -> Result<(), String>;
    fn confirm_restore(&self) -> Result<bool, String>;
}

#[derive(Default)]
struct Backup<'a> {
    output: Option<&'a str>,
    json: bool,
    force: bool,
    wait: bool,
}

#[derive(Default)]
struct Restore<'a> {
    root: Option<&'a str>,
    url: Option<&'a str>,
    clean: bool,
    yes: bool,
}

enum Request<'a> {
    Backup(Backup<'a>),
    Restore(Restore<'a>),
    Help(&'static str),
}

fn parse(arguments: &[String]) -> Result<Request<'_>, OperatorOutput> {
    let mut backup = Backup::default();
    let mut words = arguments.iter().map(String::as_str);
    while let Some(word) = words.next() {
        let (name, value) = option(word);
        match (name, value) {
            ("--output", value) => {
                backup.output = Some(argument(name, value, &mut words, NAME, BACKUP_USAGE)?)
            }
            ("--json", None) => backup.json = true,
            ("--force", None) => backup.force = true,
            ("--wait", None) => backup.wait = true,
            ("--help", None) => return Ok(Request::Help(HELP)),
            ("restore", None) => return parse_restore(words),
            _ => {
                let message = if word.starts_with('-') {
                    format!("No such option '{}'.", escape_terminal_text(name))
                } else {
                    format!("No such command '{}'.", escape_terminal_text(word))
                };
                return Err(usage(NAME, BACKUP_USAGE, &message));
            }
        }
    }
    if backup.force && backup.wait {
        return Err(usage(
            NAME,
            BACKUP_USAGE,
            "--force and --wait are mutually exclusive.",
        ));
    }
    Ok(Request::Backup(backup))
}

fn parse_restore<'a>(
    mut words: impl Iterator<Item = &'a str>,
) -> Result<Request<'a>, OperatorOutput> {
    let mut restore = Restore::default();
    let mut positional = false;
    while let Some(word) = words.next() {
        let (name, value) = option(word);
        if !positional && word.starts_with('-') {
            match (name, value) {
                ("--", None) => positional = true,
                ("--database-url", value) => {
                    restore.url = Some(argument(name, value, &mut words, RESTORE, RESTORE_USAGE)?)
                }
                ("--clean", None) => restore.clean = true,
                ("--yes", None) => restore.yes = true,
                ("--help", None) => return Ok(Request::Help(RESTORE_HELP)),
                _ => {
                    return Err(usage(
                        RESTORE,
                        RESTORE_USAGE,
                        &format!("No such option '{}'.", escape_terminal_text(name)),
                    ))
                }
            }
        } else if restore.root.replace(word).is_some() {
            return Err(usage(
                RESTORE,
                RESTORE_USAGE,
                "Got an unexpected extra argument.",
            ));
        }
    }
    Ok(Request::Restore(restore))
}

fn option(word: &str) -> (&str, Option<&str>) {
    word.split_once('=')
        .map_or((word, None), |(key, value)| (key, Some(value)))
}

fn argument<'a>(
    name: &str,
    inline: Option<&'a str>,
    words: &mut impl Iterator<Item = &'a str>,
    command: &str,
    syntax: &str,
) -> Result<&'a str, OperatorOutput> {
    inline.or_else(|| words.next()).ok_or_else(|| {
        usage(
            command,
            syntax,
            &format!("Option '{name}' requires an argument."),
        )
    })
}

pub(super) async fn execute(
    arguments: &[String],
    context: &OperatorContext,
    host: &impl Host,
) -> OperatorOutput {
    match parse(arguments) {
        Err(output) => output,
        Ok(Request::Help(help)) => OperatorOutput {
            stdout: help.into(),
            ..OperatorOutput::default()
        },
        Ok(Request::Backup(options)) => backup(options, context, host).await,
        Ok(Request::Restore(options)) => restore(options, context, host).await,
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Mode {
    Managed,
    Rehearsal,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Preflight {
    mode: Mode,
}

async fn backup(
    options: Backup<'_>,
    context: &OperatorContext,
    host: &impl Host,
) -> OperatorOutput {
    if let Err(reason) = host.admission() {
        return failed(&reason);
    }
    let path = options.output.map_or_else(
        || {
            context
                .gobby_home
                .join("backups/hub")
                .join(chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string())
        },
        |path| context.cwd.join(path),
    );
    let mut preflight = command("preflight");
    preflight.arg("--output").arg(&path);
    let preflight = host.one_shot(&mut preflight).await;
    if preflight.exit != 0 {
        return preflight;
    }
    let Ok(Preflight { mode }) = serde_json::from_str(&preflight.stdout) else {
        return failed("The hub-backup preflight gave no valid answer");
    };
    let running = match mode {
        Mode::Rehearsal => false,
        Mode::Managed => match host.daemon_running().await {
            Ok(running) => running,
            Err(error) => return failed(&error),
        },
    };
    let warnings = if running {
        match admit_stop(&options, host).await {
            Ok(warnings) => warnings,
            Err(error) => return failed(&error),
        }
    } else {
        Vec::new()
    };
    if running {
        if let Err(error) = host.stop(options.force, options.wait).await {
            return add_warnings(failed_stop(host, &error).await, &warnings);
        }
    }
    let mut run = command("run");
    run.arg("--output").arg(&path);
    if options.json {
        run.arg("--json");
    }
    let mut output = add_warnings(host.one_shot(&mut run).await, &warnings);
    if running {
        if let Err(error) = host.start().await {
            let saved = (output.exit == 0).then_some(path.as_path());
            start_failed(&mut output, saved, &error);
        }
    }
    output
}

async fn admit_stop(options: &Backup<'_>, host: &impl Host) -> Result<Vec<String>, String> {
    host.start_proof().await?;
    host.handoff(options.force, options.wait).await?;
    host.protected_runs(options.force, options.wait).await
}

async fn failed_stop(host: &impl Host, error: &str) -> OperatorOutput {
    let mut output = failed(error);
    match host.original_daemon_gone().await {
        Ok(true) => {
            if let Err(error) = host.start().await {
                start_failed(&mut output, None, &error);
            }
        }
        Ok(false) => output
            .stderr
            .push_str("The daemon is still running. If it exits, run gobby start.\n"),
        Err(error) => {
            let _ = writeln!(
                output.stderr,
                "Recovery refused (daemon state unknown): {error}. Once safe, run gobby start."
            );
        }
    }
    output
}

fn start_failed(output: &mut OperatorOutput, saved: Option<&Path>, error: &str) {
    if let Some(path) = saved {
        let path = path.to_string_lossy();
        let _ = writeln!(
            output.stderr,
            "The backup succeeded at {}, but the daemon is down: {error}. Run gobby start.",
            escape_terminal_text(&path)
        );
    } else {
        let _ = writeln!(
            output.stderr,
            "The daemon could not be restarted: {error}. Run gobby start."
        );
    }
    if output.exit == 0 {
        output.exit = 1;
    }
}

fn add_warnings(mut output: OperatorOutput, warnings: &[String]) -> OperatorOutput {
    if !warnings.is_empty() {
        output.stderr = format!("{}\n{}", warnings.join("\n"), output.stderr);
    }
    output
}

async fn restore(
    options: Restore<'_>,
    context: &OperatorContext,
    host: &impl Host,
) -> OperatorOutput {
    let Some(root) = options.root else {
        return usage(RESTORE, RESTORE_USAGE, "Missing argument 'BACKUP_ROOT'.");
    };
    let path: PathBuf = context.cwd.join(root);
    if root.is_empty() || !path.is_dir() {
        return usage(
            RESTORE,
            RESTORE_USAGE,
            &format!(
                "Invalid value for 'BACKUP_ROOT': Directory '{}' does not exist.",
                escape_terminal_text(root)
            ),
        );
    }
    let configured = options
        .url
        .map_or_else(|| host.variable(DATABASE_ENV), |url| Some(url.into()));
    let Some(url) = configured
        .as_deref()
        .and_then(OsStr::to_str)
        .filter(|url| !url.trim().is_empty())
    else {
        return usage(RESTORE, RESTORE_USAGE, "Missing option '--database-url'.");
    };
    if let Err(reason) = host.admission() {
        return failed(&reason);
    }
    match host.daemon_running().await {
        Ok(false) => {}
        Ok(true) => return failed("Stop the daemon first: gobby stop"),
        Err(error) => return failed(&error),
    }
    if !options.yes {
        match host.confirm_restore() {
            Ok(true) => {}
            Ok(false) => {
                return OperatorOutput {
                    stdout: "Aborted.\n".into(),
                    ..OperatorOutput::default()
                }
            }
            Err(error) => return failed(&error),
        }
    }
    let mut restore = command("restore");
    restore.arg(path).env(DATABASE_ENV, url);
    if options.clean {
        restore.arg("--clean");
    }
    let mut output = host.one_shot(&mut restore).await;
    output.stdout = redact_target(&output.stdout, url);
    output.stderr = redact_target(&output.stderr, url);
    output
}

fn command(action: &str) -> Command {
    let mut command = Command::new("gdaemon");
    command.args([NAME, action]);
    command
}

fn redact_target(text: &str, target: &str) -> String {
    let mut safe = text.replace(target, "<redacted database URL>");
    if let Ok(url) = reqwest::Url::parse(target) {
        if let Some(password) = url.password().filter(|password| !password.is_empty()) {
            safe = safe.replace(password, "<redacted credential>");
        }
    }
    safe
}

fn usage(command: &str, syntax: &str, message: &str) -> OperatorOutput {
    OperatorOutput {
        exit: 2,
        stderr: format!("Usage: gobby {command} {syntax}\nTry 'gobby {command} --help' for help.\n\nError: {message}\n"),
        ..OperatorOutput::default()
    }
}

pub(super) fn failed(message: &str) -> OperatorOutput {
    OperatorOutput {
        exit: 1,
        stderr: format!("Error: {message}\n"),
        ..OperatorOutput::default()
    }
}
