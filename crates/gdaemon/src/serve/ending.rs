//! How serve ends: the wait for the doors and the runtime owner, then the runtime itself.

use std::future::Future;

use anyhow::Result;
use tokio::runtime::Runtime;

use crate::lifecycle::stop::control::StopControl;

/// Runs `served`, the doors and the runtime owner, to its end. `stop` is the Rust runner's stop
/// control; Python mode has none.
pub(crate) async fn by_teardown<T>(
    _stop: Option<&StopControl>,
    served: impl Future<Output = Result<T>>,
) -> Result<T> {
    served.await
}

/// Ends the runtime, waiting for every started blocking task.
pub(crate) fn end_runtime(runtime: Runtime, _stop: Option<&StopControl>) {
    drop(runtime);
}
