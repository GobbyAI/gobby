use std::time::SystemTime;

use super::{failed, misused, opt, parse, Kind, OperatorOutput, Parsed, Spec};
use crate::command::operator_dispatch::OperatorContext;
use chrono::DateTime;

#[cfg(unix)]
use {
    super::escape_terminal_text,
    crate::command::{cutover, cutover::Host, start},
    gobby_core::installed_set::{
        self,
        promotion::{
            generations::find_generation,
            restore::{run_restore, RestoreOutcome, RestoreRequest, RestoreRun, RestoreSource},
        },
    },
    serde_json::Value,
    std::{fmt::Write, io, path::Path},
};

const HELP: &str = "Usage: gobby rollback restore [OPTIONS] GENERATION

  Put a retained generation back as the installed binaries and restart the
  daemon.

Options:
  --bin [gcode|gdaemon|ghook|gclient|gmcp|gterm]
                                  Member to restore; repeat for several.
                                  Default: gdaemon.
  --all                           Restore every member recorded.
  --hold-token TEXT               Token of the hold, if any.
  --wait                          Wait for protected cron runs and unresolved
                                  session handoffs before stopping.
  --help                          Show this message and exit.
";

const RESTORE: Spec = Spec {
    help: HELP,
    argument: true,
    options: &[
        opt("--bin", Kind::Bins, false),
        opt("--all", Kind::Flag, false),
        opt("--hold-token", Kind::Text, false),
        opt("--wait", Kind::Flag, false),
    ],
};

fn options(arguments: &[String], now: SystemTime) -> Result<Parsed, OperatorOutput> {
    let parsed = parse(
        &RESTORE,
        arguments,
        super::until::microseconds(DateTime::from(now)),
    )?;
    if !parsed.members.is_empty() && parsed.flag("--all") {
        return Err(misused(HELP, "--bin and --all cannot be combined"));
    }
    Ok(parsed)
}

pub(super) async fn run(
    arguments: &[String],
    context: &OperatorContext,
    now: SystemTime,
) -> OperatorOutput {
    let parsed = match options(arguments, now) {
        Ok(parsed) => parsed,
        Err(output) => return output,
    };
    #[cfg(unix)]
    {
        let context = context.clone();
        tokio::task::spawn_blocking(move || report(live(&parsed, context, now)))
            .await
            .unwrap_or_else(|_| failed("Error: restore ended unexpectedly.\n".into()))
    }
    #[cfg(not(unix))]
    {
        let _ = (parsed, context);
        failed("Error: Native rollback restore is unsupported on this platform.\n".into())
    }
}

#[cfg(unix)]
fn live(
    parsed: &Parsed,
    mut context: OperatorContext,
    now: SystemTime,
) -> io::Result<RestoreOutcome> {
    // Trust the source checkout that built this gclient. Caller cwd is arbitrary.
    context.cwd = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .map_err(|error| {
            io::Error::other(format!("trusted restore checkout is unavailable: {error}"))
        })?;
    let host = cutover::LiveHost::new(context.clone());
    admit(&host)?;
    let bootstrap = start::host_bootstrap(&context).map_err(io::Error::other)?;
    let source = RestoreSource {
        checkout: &context.cwd,
        git: Path::new("/usr/bin/git"),
    };
    execute(
        parsed,
        &context.bin_dir,
        now,
        source,
        &host,
        |candidate, identity| {
            let installed;
            let (daemon, expected) = if let Some(candidate) = candidate {
                (
                    candidate,
                    (!identity.is_null()).then(|| identity.to_string()),
                )
            } else {
                installed = context.gdaemon().map_err(|error| error.message)?;
                (installed.path(), None)
            };
            cutover::prove_start(
                daemon,
                &context,
                &bootstrap,
                &context.cwd,
                candidate.is_some(),
                expected.as_deref(),
            )?;
            host.protected_runs(parsed.flag("--wait"))?;
            cutover::guard_handoffs(daemon, &context, &bootstrap, parsed.flag("--wait"))
        },
        |bin_dir| {
            installed_set::collect(bin_dir)
                .refusal()
                .map_or(Ok(()), |refusal| Err(io::Error::other(refusal)))
        },
    )
}

#[cfg(unix)]
fn admit(host: &impl Host) -> io::Result<()> {
    host.admission().map_or(Ok(()), |refusal| {
        Err(io::Error::other(format!("Refusing to restore: {refusal}")))
    })
}

#[cfg(unix)]
fn execute(
    parsed: &Parsed,
    bin_dir: &Path,
    now: SystemTime,
    source: RestoreSource<'_>,
    host: &impl Host,
    prove: impl FnOnce(Option<&Path>, &Value) -> Result<(), String>,
    verify: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<RestoreOutcome> {
    let generation_id = find_generation(bin_dir, &parsed.argument)?;
    let mut stop_failure = None;
    let outcome = run_restore(
        RestoreRun {
            request: RestoreRequest {
                bin_dir,
                generation_id: &generation_id,
                names: &parsed.members,
                all_members: parsed.flag("--all"),
                hold_token: parsed.text("--hold-token"),
                now,
            },
            source,
        },
        |candidate, identity| prove(candidate, identity).err(),
        || {
            stop_failure = admit(host)
                .map_err(|error| error.to_string())
                .and_then(|()| host.stop())
                .err();
            stop_failure.is_none()
        },
        verify,
        || host.start().map_err(io::Error::other),
    );
    match (outcome, stop_failure) {
        (Err(error), Some(detail)) => Err(io::Error::other(format!("{error}: {detail}"))),
        (outcome, _) => outcome,
    }
}

#[cfg(unix)]
fn report(result: io::Result<RestoreOutcome>) -> OperatorOutput {
    let outcome = match result {
        Ok(outcome) => outcome,
        Err(error) => {
            return failed(format!(
                "Error: {}\n",
                escape_terminal_text(&error.to_string())
            ));
        }
    };
    let print = escape_terminal_text;
    let mut output = super::said(format!(
        "Restored generation {}; the daemon was started again.",
        print(&outcome.generation)
    ));
    let restored_client = outcome.restored.contains_key("gclient");
    for (name, version) in outcome.restored {
        let _ = writeln!(output.stdout, "Restored {name} {}.", print(&version));
    }
    for (name, version) in outcome.burned {
        let _ = writeln!(
            output.stdout,
            "Burned the outgoing {name} {}; it cannot be promoted again.",
            print(&version)
        );
    }
    for file in outcome.moved_aside {
        let _ = writeln!(
            output.stdout,
            "Moved aside the unverified file {}.",
            print(&file)
        );
    }
    for warning in outcome.warnings {
        let _ = writeln!(output.stderr, "Warning: {}", print(&warning));
    }
    if restored_client {
        output
            .stderr
            .push_str("Warning: The gobby alias may still point to the previous gclient.\n");
    }
    output
}

#[cfg(all(test, unix))]
pub(super) fn execute_fixture(
    arguments: &[String],
    bin_dir: &Path,
    now: SystemTime,
    source: RestoreSource<'_>,
    host: &impl Host,
    prove: impl FnOnce(Option<&Path>) -> Option<String>,
    verify: impl FnOnce(&Path) -> io::Result<()>,
) -> OperatorOutput {
    let parsed = match options(arguments, now) {
        Ok(parsed) => parsed,
        Err(output) => return output,
    };
    report(admit(host).and_then(|()| {
        execute(
            &parsed,
            bin_dir,
            now,
            source,
            host,
            |candidate, _| {
                prove(candidate).map_or_else(|| host.protected_runs(parsed.flag("--wait")), Err)
            },
            verify,
        )
    }))
}
