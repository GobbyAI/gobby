//! Bounded backend spawn. The descriptor sealing its fork child runs before exec lives in
//! `gobby_core::descriptor_seal`.

use anyhow::{Context, Result, bail};
use std::{io, os::fd::OwnedFd, time::Duration};
use tokio::{process::Child, sync::oneshot, time::timeout};

pub(super) use gobby_core::descriptor_seal::{seal_inherited_descriptors, seal_plan};

/// Longest the supervisor waits for a backend spawn to reach exec.
pub(super) const SPAWN_DEADLINE: Duration = Duration::from_secs(10);

/// Spawn on a helper thread and wait at most `deadline` for the child to exec, without blocking
/// the runtime.
///
/// `Command::spawn` returns only after the child execs: std reads an exec-status pipe until its
/// write end closes, and a forked child keeps that end open until exec. A child stalled before
/// exec therefore blocks whichever thread calls it for as long as the stall lasts. The helper
/// thread keeps that blocked call, and the async wait gives up at the deadline. A child produced
/// after the deadline is dropped on the helper thread, and `kill_on_drop` ends it.
///
/// The helper owns `read_ends`, the descriptors the child inherits, until spawn returns. A
/// `pre_exec` captures their raw numbers, so those numbers stay occupied when the caller gives up
/// at the deadline.
pub(super) async fn spawn_bounded(
    read_ends: Vec<OwnedFd>,
    spawn: impl FnOnce() -> io::Result<Child> + Send + 'static,
    deadline: Duration,
) -> Result<Child> {
    let (spawned, outcome) = oneshot::channel();
    let runtime = tokio::runtime::Handle::current();
    std::thread::spawn(move || {
        let _runtime = runtime.enter();
        let _read_ends = read_ends;
        // A failed send means the caller gave up; dropping the returned child kills it.
        let _ = spawned.send(spawn());
    });
    match timeout(deadline, outcome).await {
        Ok(Ok(child)) => child.context("spawn backend"),
        Ok(Err(_)) => bail!("spawn backend thread ended early"),
        Err(_) => bail!("spawn backend did not exec within {deadline:?}"),
    }
}
