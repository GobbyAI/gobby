//! ghook — sandbox-tolerant hook dispatcher.
//!
//! Three modes:
//!   `ghook --gobby-owned --cli=<c> --type=<t> [--detach]`
//!   `ghook --diagnose    --cli=<c> --type=<t>`
//!   `ghook --version`
//!
//! Mode 1 enqueues an envelope to `~/.gobby/hooks/inbox/` and attempts a
//! POST to the daemon. The enqueue-first transport is an internal detail;
//! stdout, stderr, and exit codes follow the current per-CLI hook protocol.
//!
//! Mode 2 prints a JSON diagnostic, no network, no envelope write.
//!
//! Mode 3 prints the ghook version. It writes
//! `~/.gobby/bin/.ghook-runtime.json` with
//! `{schema_version, ghook_version, response_capability}` only when the running
//! executable is the installed `$GOBBY_HOME/bin/ghook`; any other copy writes
//! nothing. `--runtime-stamp` prints that same stamp JSON to stdout and writes
//! nothing.

use clap::Parser;
use std::process::ExitCode;

mod action;
mod agy_acp_guard;
mod args;
mod cli_config;
mod daemon_down;
mod decision;
mod detach;
mod diagnose;
mod diagnostics;
mod dispatch;
mod envelope;
mod git_verdict;
mod json_value;
mod output;
mod planned_shutdown;
mod runtime;
mod session_binding;
mod source;
mod statusline;
mod terminal_context;
#[cfg(test)]
mod test_http;
mod transport;

use args::{Args, Command};

fn main() -> ExitCode {
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("agy-acp-guard")) {
        return match Args::try_parse() {
            Ok(Args {
                command:
                    Some(Command::AgyAcpGuard {
                        receipt_socket,
                        deadline_ms,
                    }),
                ..
            }) => agy_acp_guard::run(receipt_socket, deadline_ms),
            _ => agy_acp_guard::answer(false),
        };
    }
    let args = Args::parse();

    if let Some(Command::SchemaIdentity { json }) = &args.command {
        if !json {
            eprintln!("ghook: schema-identity requires --json");
            return ExitCode::from(2);
        }
        return match serde_json::to_string(&gobby_core::schema::SchemaIdentityContract::embedded())
        {
            Ok(identity) => match output::stdout(format_args!("{identity}\n")) {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("ghook: {error}");
                    ExitCode::from(1)
                }
            },
            Err(error) => {
                eprintln!("ghook: {error}");
                ExitCode::from(1)
            }
        };
    }

    if args.runtime_stamp {
        return print_runtime_stamp();
    }
    if args.version {
        return print_version();
    }
    if args.diagnose {
        return run_diagnose(&args);
    }
    if args.gobby_owned {
        return dispatch::run_gobby_owned(&args);
    }

    eprintln!("ghook: no mode specified; use one of --gobby-owned, --diagnose, or --version");
    ExitCode::from(2)
}

fn print_runtime_stamp() -> ExitCode {
    let mut bytes = match runtime::stamp_bytes() {
        Ok(bytes) => bytes,
        Err(error) => {
            eprintln!("ghook: {error}");
            return ExitCode::from(1);
        }
    };
    bytes.push(b'\n');
    match output::stdout_bytes(&bytes) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("ghook: {error}");
            ExitCode::from(1)
        }
    }
}

fn print_version() -> ExitCode {
    let stamp = runtime::write_runtime_stamp_if_installed();
    let _ = output::stdout(format_args!("ghook {}\n", diagnose::GHOOK_VERSION));
    // Stamp-write failure is non-fatal: the version is still printed.
    if let Err(e) = stamp {
        output::stderr(format_args!("note: could not write runtime stamp: {e}\n"));
    }
    ExitCode::SUCCESS
}

fn run_diagnose(args: &Args) -> ExitCode {
    let (Some(cli), Some(hook_type)) = (args.cli.as_deref(), args.hook_type.as_deref()) else {
        eprintln!("--diagnose requires --cli and --type");
        return ExitCode::from(2);
    };
    let out = match diagnose::diagnose(cli, hook_type) {
        Ok(out) => out,
        Err(error) => {
            eprintln!("diagnose configuration failed: {error}");
            return ExitCode::from(2);
        }
    };
    match serde_json::to_string_pretty(&out) {
        Ok(s) => {
            let _ = output::stdout(format_args!("{s}\n"));
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("diagnose serialization failed: {e}");
            ExitCode::from(2)
        }
    }
}
