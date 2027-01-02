//! `gobby pack` and `gobby unpack`: move an installation in one archive.

#[cfg(unix)]
use std::fmt::Write;
use std::path::Path;

use gobby_core::{activation, local_token::AGENT_API_TOKEN_ENV};
#[cfg(unix)]
use gobby_core::{
    bootstrap::HubDatabaseBootstrap,
    child::{
        self, Capture, Captured, ChildError, ChildSpec, Cleanup, EnvPolicy, LeaderExit, RunOutcome,
        RunSpec,
    },
    pid_file::{probe_daemon_lock, CheckedDaemonIdentity, ProbeState},
};

use super::operator::OperatorOutput;
use super::operator_dispatch::OperatorContext;
#[cfg(unix)]
use super::{
    daemon_probe::serving_daemon,
    offline_operation::{original_daemon_gone, Interrupt},
    operator::OperatorClient,
    protected_runs::clear_proved_runs,
    restart::host::prove_start,
    start, stop,
};

const HELD: &str = "Native archives are not active yet. Use the Python gobby command.";
#[cfg(unix)]
const OVERWRITE_REFUSAL: i32 = 3;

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
            async |original, bootstrap, interrupt| {
                stop_for_archive(context, original, bootstrap, interrupt).await
            },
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
    transact(
        Verb::Unpack,
        arguments,
        context,
        async move |_, _, interrupt: &Interrupt| {
            if let Err(reason) = interrupt.arm() {
                return error(&reason);
            }
            stop().await
        },
        start,
    )
    .await
}

#[cfg(unix)]
async fn transact(
    verb: Verb,
    arguments: &[String],
    context: &OperatorContext,
    stop: impl AsyncFnOnce(&CheckedDaemonIdentity, &HubDatabaseBootstrap, &Interrupt) -> OperatorOutput,
    start: impl AsyncFnOnce() -> OperatorOutput,
) -> OperatorOutput {
    let pid_file = context.gobby_home.join("gobby.pid");
    let mut output = OperatorOutput::default();
    let running = match probe_daemon_lock(&pid_file) {
        Ok(ProbeState::Daemon) => match stop::checked_identity(pid_file.clone()).await {
            Ok(Some(original)) => match prove_start(context, false, &mut output).await {
                Ok(bootstrap) => Some((original, bootstrap)),
                Err(reason) => return error(&reason),
            },
            Ok(None) => {
                return error("Cannot prove the daemon identity before archive maintenance.")
            }
            Err(reason) => return error(&reason),
        },
        Ok(ProbeState::Absent) => None,
        Ok(_) | Err(_) => {
            return error("Cannot prove the daemon state before archive maintenance.")
        }
    };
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
    let interrupt = Interrupt::default();
    let daemon_was_stopped = if let Some((original, bootstrap)) = running {
        let stopped = stop(&original, &bootstrap, &interrupt).await;
        let stop_failed = stopped.exit != 0;
        append(&mut output, stopped);
        if stop_failed && !matches!(original_daemon_gone(pid_file, original).await, Ok(true)) {
            let _ = writeln!(output.stderr, "Run `gobby stop --wait` or `gobby stop --force` explicitly before retrying {}. Use `gobby start` to recover an interrupted stop.", verb.name());
            return output;
        }
        true
    } else {
        false
    };
    if output.exit == 0 {
        let (archive, keep_stopped) = launch_offline(verb, &arguments, context, &interrupt).await;
        append(&mut output, archive);
        if keep_stopped {
            let _ = writeln!(
                output.stderr,
                "Check the archive operation before running `gobby start`."
            );
            return output;
        }
    }
    if !daemon_was_stopped {
        return output;
    }
    let restarted = start().await;
    if restarted.exit != 0 {
        let _ = writeln!(output.stderr, "Run `gobby start` to recover the daemon.");
    }
    append(&mut output, restarted);
    output
}

#[cfg(unix)]
async fn stop_for_archive(
    context: &OperatorContext,
    original: &CheckedDaemonIdentity,
    bootstrap: &HubDatabaseBootstrap,
    interrupt: &Interrupt,
) -> OperatorOutput {
    let configured = match context.daemon_url() {
        Ok(configured) => configured,
        Err(failure) => return error(&failure.message),
    };
    let port = super::restart::seat_address(&configured)
        .map_or(bootstrap.daemon_port, |address| address.port());
    let pid_file = context.gobby_home.join("gobby.pid");
    let prove_original = async || match serving_daemon(&pid_file, port).await? {
        Some(current) if current == *original => Ok(()),
        _ => Err(String::from(
            "Cannot prove the original daemon and its listener before archive shutdown",
        )),
    };
    if let Err(reason) = prove_original().await {
        return error(&reason);
    }
    let url = gobby_core::daemon_url::local_daemon_url(&bootstrap.bind_host, port);
    let client = match OperatorClient::for_local_listener(
        &url,
        &context.gobby_home,
        &context.bootstrap_path(),
    ) {
        Ok(client) => client,
        Err(failure) => return error(&failure.message),
    };
    let mut output = OperatorOutput::default();
    if !clear_proved_runs(
        &client,
        async || prove_original().await,
        false,
        false,
        |message, failed| stop::step(&mut output, message, failed),
    )
    .await
    {
        output.exit = 1;
        return output;
    }
    if let Err(reason) = stop::stop_checked(context, &client, original, false, false, async || {
        prove_original().await?;
        interrupt.arm()?;
        if interrupt.token().is_cancelled() {
            return Err("Archive maintenance was interrupted before shutdown".into());
        }
        Ok(())
    })
    .await
    {
        append(&mut output, error(&reason));
        return output;
    }
    stop::step(&mut output, "Daemon stopped", false);
    output
}

#[cfg(unix)]
async fn launch_offline(
    verb: Verb,
    arguments: &[String],
    context: &OperatorContext,
    interrupt: &Interrupt,
) -> (OperatorOutput, bool) {
    let daemon = match context.gdaemon() {
        Ok(daemon) => daemon,
        Err(failure) => return (error(&failure.message), false),
    };
    if let Err(reason) = interrupt.arm() {
        return (error(&reason), false);
    }
    let words = std::iter::once(verb.name()).chain(arguments.iter().map(String::as_str));
    let child = ChildSpec::new(daemon.path().as_os_str(), &context.cwd)
        .args(words)
        .env(
            start::inherited_environment(),
            EnvPolicy::Inherit {
                remove: &["GOBBY_ARCHIVE_PREFLIGHT"],
                overlay: start::launch_environment(context),
            },
        );
    let spec = RunSpec {
        child,
        stdin: None,
        stdout: Capture::Uncapped,
        stderr: Capture::Uncapped,
        leader_exit: LeaderExit::Return,
    };
    let (code, capture, cleanup, unpack_may_have_written) =
        match child::run_cooperative(spec, interrupt.token().clone()).await {
            RunOutcome::Exited {
                code,
                capture,
                cleanup,
            } => (
                code,
                capture,
                cleanup,
                !matches!(code, 0..=OVERWRITE_REFUSAL),
            ),
            RunOutcome::Signaled {
                signal,
                capture,
                cleanup,
            } => (signal.saturating_add(128), capture, cleanup, true),
            RunOutcome::Cancelled { capture, cleanup } => {
                let mut output = archive_output(1, capture);
                if cleanup == Cleanup::Unconfirmed {
                    append(
                        &mut output,
                        error("Archive child cleanup could not be confirmed"),
                    );
                    return (output, true);
                }
                append(
                    &mut output,
                    error("Archive maintenance was interrupted before launch"),
                );
                return (output, false);
            }
            RunOutcome::SpawnFailed(failure) => {
                return (
                    error(&format!("Could not run gdaemon {}: {failure}", verb.name())),
                    matches!(
                        failure,
                        ChildError::CleanupFailed
                            | ChildError::ContainmentFailed
                            | ChildError::IoFailed
                    ),
                );
            }
            RunOutcome::TimedOut { .. } | RunOutcome::StageUnmet { .. } => {
                return (error("Archive child cleanup could not be confirmed"), true);
            }
        };
    let mut output = archive_output(code, capture);
    if cleanup == Cleanup::Unconfirmed {
        append(
            &mut output,
            error("Archive child cleanup could not be confirmed"),
        );
        return (output, true);
    }
    (output, verb == Verb::Unpack && unpack_may_have_written)
}

#[cfg(unix)]
fn archive_output(code: i32, capture: Captured) -> OperatorOutput {
    let mut output = OperatorOutput {
        exit: code,
        stdout: String::from_utf8_lossy(&capture.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&capture.stderr).into_owned(),
    };
    if let Some(failure) = capture.io {
        append(&mut output, error(&failure.to_string()));
    }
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
