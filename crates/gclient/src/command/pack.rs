//! `gobby pack` and `gobby unpack`: move an installation in one archive.

#[cfg(unix)]
use std::fmt::Write;
use std::path::Path;

#[cfg(unix)]
use gobby_core::pid_file::{probe_daemon_lock, ProbeState};
use gobby_core::{activation, local_token::AGENT_API_TOKEN_ENV};

use super::operator::OperatorOutput;
use super::operator_dispatch::OperatorContext;
#[cfg(unix)]
use super::{restart::host::prove_start, start, stop};

const HELD: &str = "Native archives are not active yet. Use the Python gobby command.";
#[cfg(unix)]
const OVERWRITE_REFUSAL: i32 = 3;
// gdaemon uses this status when unpack may have modified the installation.
#[cfg(unix)]
const UNPACK_MAY_HAVE_WRITTEN: i32 = 4;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Verb {
    Pack,
    Unpack,
}

impl Verb {
    fn name(self) -> &'static str {
        match self {
            Self::Pack => "pack",
            Self::Unpack => "unpack",
        }
    }

    fn synopsis(self) -> &'static str {
        match self {
            Self::Pack => "[OUTPUT]",
            Self::Unpack => "ARCHIVE",
        }
    }

    fn usage(self) -> String {
        format!("Usage: gobby {} [OPTIONS] {}", self.name(), self.synopsis())
    }

    fn allows(self, option: &str) -> bool {
        matches!(option, "--dry-run" | "--no-docker" | "--help")
            || match self {
                Self::Pack => option == "--no-transcripts",
                Self::Unpack => {
                    matches!(option, "--no-postgres" | "--restore-identity" | "--force")
                }
            }
    }

    fn usage_error(self, reason: &str) -> OperatorOutput {
        let name = self.name();
        OperatorOutput {
            exit: 2,
            stdout: String::new(),
            stderr: format!(
                "{}\nTry 'gobby {name} --help' for help.\n\nError: {reason}\n",
                self.usage()
            ),
        }
    }
}

struct Invocation {
    dry_run: bool,
}

impl Invocation {
    fn parse(verb: Verb, arguments: &[String], cwd: &Path) -> Result<Self, OperatorOutput> {
        let mut flags = true;
        let mut dry_run = false;
        let mut positional = None;
        for argument in arguments {
            let word = argument.as_str();
            if flags && word == "--" {
                flags = false;
            } else if flags && word.starts_with('-') && word != "-" {
                if !verb.allows(word) {
                    return Err(verb.usage_error(&format!("No such option '{word}'.")));
                }
                if word == "--help" {
                    return Err(OperatorOutput {
                        stdout: format!("{}\n", verb.usage()),
                        ..OperatorOutput::default()
                    });
                }
                dry_run |= word == "--dry-run";
            } else if positional.replace(word).is_some() {
                return Err(verb.usage_error(&format!("Got unexpected extra argument ({word})")));
            }
        }
        if verb == Verb::Unpack {
            let input =
                positional.ok_or_else(|| verb.usage_error("Missing argument 'ARCHIVE'."))?;
            if !cwd.join(input).exists() {
                return Err(verb.usage_error(&format!(
                    "Invalid value for 'ARCHIVE': Path '{input}' does not exist."
                )));
            }
        }
        Ok(Self { dry_run })
    }
}

pub async fn run(arguments: &[String], context: &OperatorContext) -> OperatorOutput {
    pack_with_admission(arguments, context, || public_refusal(Verb::Pack)).await
}

pub async fn run_unpack(arguments: &[String], context: &OperatorContext) -> OperatorOutput {
    unpack_with_admission(arguments, context, || public_refusal(Verb::Unpack)).await
}

fn public_refusal(verb: Verb) -> Option<&'static str> {
    activation::refusal(verb.name(), std::env::var_os(AGENT_API_TOKEN_ENV).is_some()).or(Some(HELD))
}

async fn pack_with_admission(
    arguments: &[String],
    context: &OperatorContext,
    admission: impl FnOnce() -> Option<&'static str>,
) -> OperatorOutput {
    execute_admitted(Verb::Pack, arguments, context, admission).await
}

async fn unpack_with_admission(
    arguments: &[String],
    context: &OperatorContext,
    admission: impl FnOnce() -> Option<&'static str>,
) -> OperatorOutput {
    execute_admitted(Verb::Unpack, arguments, context, admission).await
}

async fn execute_admitted(
    verb: Verb,
    arguments: &[String],
    context: &OperatorContext,
    admission: impl FnOnce() -> Option<&'static str>,
) -> OperatorOutput {
    let invocation = match Invocation::parse(verb, arguments, &context.cwd) {
        Ok(invocation) => invocation,
        Err(output) => return output,
    };
    if let Some(refusal) = admission() {
        return error(refusal);
    }
    if invocation.dry_run {
        return launch(verb, arguments, context, false).await;
    }
    #[cfg(unix)]
    {
        transact(
            verb,
            arguments,
            context,
            async || stop::run_with_admission(&[], context, || None).await,
            async || start::start(&[], context, true).await,
        )
        .await
    }
    #[cfg(not(unix))]
    {
        error("Native archive maintenance is not supported on this platform.")
    }
}

#[cfg(all(test, unix))]
async fn unpack_with_lifecycle(
    arguments: &[String],
    context: &OperatorContext,
    stop: impl AsyncFnOnce() -> OperatorOutput,
    start: impl AsyncFnOnce() -> OperatorOutput,
) -> OperatorOutput {
    transact(Verb::Unpack, arguments, context, stop, start).await
}

#[cfg(unix)]
async fn transact(
    verb: Verb,
    arguments: &[String],
    context: &OperatorContext,
    stop: impl AsyncFnOnce() -> OperatorOutput,
    start: impl AsyncFnOnce() -> OperatorOutput,
) -> OperatorOutput {
    let pid_file = context.gobby_home.join("gobby.pid");
    let was_running = match probe_daemon_lock(&pid_file) {
        Ok(ProbeState::Daemon) => true,
        Ok(ProbeState::Absent) => false,
        Ok(_) | Err(_) => {
            return error("Cannot prove the daemon state before archive maintenance.")
        }
    };
    let mut output = OperatorOutput::default();
    if was_running {
        if let Err(reason) = prove_start(context, false, &mut output).await {
            return error(&reason);
        }
    }
    let mut arguments = arguments.to_vec();
    let mut preview = launch(verb, &arguments, context, true).await;
    if preview.exit == OVERWRITE_REFUSAL && verb == Verb::Unpack {
        let mut console = match super::comms::Console::stdin() {
            Ok(console) => console,
            Err(failure) => return error(&failure.to_string()),
        };
        match console.confirm("This archive would overwrite existing files. Continue?") {
            Ok(true) => {}
            Ok(false) | Err(_) => return preview,
        }
        arguments.insert(0, "--force".to_owned());
        preview = launch(verb, &arguments, context, true).await;
    }
    if preview.exit != 0 {
        return preview;
    }
    if !was_running {
        return launch(verb, &arguments, context, false).await;
    }

    let stopped = stop().await;
    let stop_failed = stopped.exit != 0;
    append(&mut output, stopped);
    if stop_failed {
        if matches!(probe_daemon_lock(&pid_file), Ok(ProbeState::Absent)) {
            append(&mut output, start().await);
        } else {
            let _ = writeln!(output.stderr, "Run `gobby stop --wait` or `gobby stop --force` explicitly before retrying {}. Use `gobby start` to recover an interrupted stop.", verb.name());
        }
        return output;
    }
    let archive = launch(verb, &arguments, context, false).await;
    let unpack_may_have_written = verb == Verb::Unpack && archive.exit == UNPACK_MAY_HAVE_WRITTEN;
    append(&mut output, archive);
    if unpack_may_have_written {
        let _ = writeln!(
            output.stderr,
            "Unpack may have changed the installation. After checking the restore, run `gobby start`."
        );
        return output;
    }
    let restarted = start().await;
    if restarted.exit != 0 {
        let _ = writeln!(output.stderr, "Run `gobby start` to recover the daemon.");
    }
    append(&mut output, restarted);
    output
}

async fn launch(
    verb: Verb,
    arguments: &[String],
    context: &OperatorContext,
    preview: bool,
) -> OperatorOutput {
    let daemon = match context.gdaemon() {
        Ok(daemon) => daemon,
        Err(failure) => return error(&failure.message),
    };
    // Put the preview flag before the caller's argument terminator, if there is one.
    let words = std::iter::once(verb.name())
        .chain(preview.then_some("--dry-run"))
        .chain(arguments.iter().map(String::as_str));
    let mut command = daemon.command(words, &[]);
    command
        .current_dir(&context.cwd)
        .env("GOBBY_HOME", &context.gobby_home);
    if preview {
        command.env("GOBBY_ARCHIVE_PREFLIGHT", "1");
    } else {
        command.env_remove("GOBBY_ARCHIVE_PREFLIGHT");
    }
    match command.output().await {
        Ok(child) => OperatorOutput {
            exit: child.status.code().unwrap_or(1),
            stdout: String::from_utf8_lossy(&child.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&child.stderr).into_owned(),
        },
        Err(failure) => error(&format!("Could not run gdaemon {}: {failure}", verb.name())),
    }
}

#[cfg(unix)]
fn append(output: &mut OperatorOutput, next: OperatorOutput) {
    if output.exit == 0 {
        output.exit = next.exit;
    }
    output.stdout.push_str(&next.stdout);
    output.stderr.push_str(&next.stderr);
}

fn error(message: &str) -> OperatorOutput {
    OperatorOutput {
        exit: 1,
        stdout: String::new(),
        stderr: format!("Error: {message}\n"),
    }
}

#[cfg(test)]
#[path = "pack/tests.rs"]
mod tests;
