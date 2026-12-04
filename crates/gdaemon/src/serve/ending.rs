//! How serve ends: a committed stop's teardown end bounds the wait for the doors and the runtime
//! owner, then the runtime itself. Python mode has no stop control and waits for both.

use std::future::Future;

use anyhow::Result;
use tokio::runtime::Runtime;
use tokio::time::Instant;

use super::{ServeExit, TARGET};
use crate::lifecycle::stop::budget::by_end;
use crate::lifecycle::stop::control::StopControl;

/// Runs `served`, the doors and the runtime owner, to its end, or to the teardown end of a stop
/// that committed meanwhile. An HTTP stop waits for the owner inside the doors, so the whole of
/// `served` is bounded. A restart that finished its generation sets no end.
pub(crate) async fn by_teardown<T>(
    stop: Option<&StopControl>,
    served: impl Future<Output = Result<T>>,
) -> Result<T> {
    let Some(stop) = stop else {
        return served.await;
    };
    tokio::select! { biased;
        result = served => {
            stop.teardown_phase("front_door_closed");
            result
        }
        () = overrun(stop) => {
            tracing::error!(target: TARGET, "stop exceeded its budget");
            anyhow::bail!("stop exceeded its budget")
        }
    }
}

/// Resolves at the committed stop's teardown end.
async fn overrun(stop: &StopControl) {
    let mut intent = stop.exit_intent();
    loop {
        let end = intent.borrow_and_update().map(|budget| budget.teardown);
        if by_end(end, intent.changed()).await.is_none() {
            return;
        }
    }
}

/// Ends the runtime. After a committed stop a started blocking task, as a marker writer stalled
/// in its rename, holds it no longer than the teardown end; otherwise it waits for every one.
pub(crate) fn end_runtime(runtime: Runtime, stop: Option<&StopControl>) {
    let committed = stop.and_then(|stop| *stop.exit_intent().borrow());
    match committed {
        Some(budget) => {
            runtime.shutdown_timeout(budget.teardown.saturating_duration_since(Instant::now()))
        }
        None => drop(runtime),
    }
}

/// Logs the end of a committed stop once its runtime has ended: T6.
pub(crate) fn log_end(result: &Result<ServeExit>, stop: Option<&StopControl>) {
    let Some(stop) = stop else { return };
    match result {
        Ok(ServeExit::ReExec) => stop.teardown_phase("reexec"),
        _ => stop.teardown_phase("exited"),
    }
}
