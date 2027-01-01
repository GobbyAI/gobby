//! Read-only Git status for a checkout selected by the hub.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use gobby_core::git_child::{GitExit, run_git_in_c_locale};
use gobby_source::{BRANCH_STATUS_ARGS, BRANCH_STATUS_TIMEOUT, parse_branch_status};
use serde_json::json;

use super::{Dispatched, Stage, reply_err, reply_ok};
use crate::node_commands::{StatusCommand, StatusResult};

enum Failure {
    InvalidRoot,
    GitUnavailable,
}

pub(super) async fn run(command: StatusCommand) -> Dispatched {
    let result = status(PathBuf::from(command.payload.root_path)).await;
    let request_id = &command.request_id;
    let reply = match result {
        Ok(status) => reply_ok(request_id, json!(status)),
        Err(Failure::InvalidRoot) => reply_err(
            request_id,
            "invalid_payload",
            "root_path must be the absolute checkout root",
            Stage::None,
        ),
        Err(Failure::GitUnavailable) => reply_err(
            request_id,
            "command_failed",
            "Git checkout status unavailable",
            Stage::None,
        ),
    };
    Dispatched::answer(reply)
}

async fn status(checkout: PathBuf) -> Result<StatusResult, Failure> {
    if !checkout.is_absolute() {
        return Err(Failure::InvalidRoot);
    }
    tokio::task::spawn_blocking(move || read_status(&checkout))
        .await
        .map_err(|_| Failure::GitUnavailable)?
}

fn read_status(checkout: &Path) -> Result<StatusResult, Failure> {
    let started = Instant::now();
    let root = git(
        checkout,
        &["rev-parse", "--show-toplevel"],
        BRANCH_STATUS_TIMEOUT,
    )?;
    let root = std::str::from_utf8(&root).map_err(|_| Failure::GitUnavailable)?;
    let root = Path::new(root.strip_suffix('\n').unwrap_or(root));
    if !same_root(checkout, root) {
        return Err(Failure::InvalidRoot);
    }
    let stdout = git(
        checkout,
        BRANCH_STATUS_ARGS,
        BRANCH_STATUS_TIMEOUT.saturating_sub(started.elapsed()),
    )?;
    let stdout = String::from_utf8_lossy(&stdout);
    let status = parse_branch_status(&stdout);
    let wire_count = |value: i64| u64::try_from(value).unwrap_or_default();
    Ok(StatusResult {
        current_branch: status.current.map(str::to_owned),
        branch_count: status.branch_count,
        ahead: status.ahead.map(wire_count),
        behind: status.behind.map(wire_count),
    })
}

#[cfg(not(windows))]
fn same_root(checkout: &Path, git_root: &Path) -> bool {
    checkout == git_root
}

#[cfg(windows)]
fn same_root(checkout: &Path, git_root: &Path) -> bool {
    // Git reports DOS paths while a registered checkout may have a verbatim prefix.
    match (checkout.canonicalize(), git_root.canonicalize()) {
        (Ok(checkout), Ok(git_root)) => checkout == git_root,
        _ => false,
    }
}

fn git(checkout: &Path, args: &[&str], timeout: Duration) -> Result<Vec<u8>, Failure> {
    if timeout.is_zero() {
        return Err(Failure::GitUnavailable);
    }
    let args: Vec<_> = args.iter().map(OsString::from).collect();
    let output =
        run_git_in_c_locale(checkout, &args, timeout).map_err(|_| Failure::GitUnavailable)?;
    if output.status != GitExit::Code(0) {
        return Err(Failure::GitUnavailable);
    }
    Ok(output.stdout)
}
