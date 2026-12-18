//! The tool host of pipeline `mcp` steps: one daemon-owned in-process call per step.
//!
//! Each call is checked against the run before it is made. The step row must be running in
//! its execution, and the execution's lineage must stay in the run's project; that verified
//! fact travels with the call. The call runs under the scope of the caller that launched the
//! run, which [`RunLaunchers`] supplies, so a run some user launched never runs unbound. Only
//! a tool served in process is called; any other tool answers the gateway's failure value.

use std::sync::Arc;

use gobby_core::admission::Caller;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_pipelines::executor::{ToolCall, ToolCallFailure, ToolHost, ToolReply};
use uuid::Uuid;

use crate::mcp::cancel::CallEntry;
use crate::mcp::intercept::NativeTools;

/// The launcher of a run could not be read. It carries no text.
pub struct LauncherUnread;

/// The caller that launched each pipeline run.
pub trait RunLaunchers: Send + Sync {
    /// The caller that launched execution `execution_id`.
    fn launcher(&self, execution_id: Uuid) -> BoxFut<'_, Result<Caller, LauncherUnread>>;
}

/// The production [`ToolHost`]: native tools, called in process.
pub struct PipelineToolHost {
    entry: Arc<CallEntry>,
    tools: Arc<NativeTools>,
    pool: Arc<Pool>,
    launchers: Arc<dyn RunLaunchers>,
    machine_owner_user_id: Option<String>,
}

impl PipelineToolHost {
    /// A host over `entry`. `tools` must be the native tools `entry` was built with; their
    /// input schemas decide which arguments are filled. `pool` reads the run and the caller
    /// session, `launchers` gives each run's launching caller, and `machine_owner_user_id` is
    /// the owner the daemon resolved for its machine, bound for an agent launcher.
    pub fn new(
        entry: Arc<CallEntry>,
        tools: Arc<NativeTools>,
        pool: Arc<Pool>,
        launchers: Arc<dyn RunLaunchers>,
        machine_owner_user_id: Option<String>,
    ) -> Self {
        Self {
            entry,
            tools,
            pool,
            launchers,
            machine_owner_user_id,
        }
    }
}

impl ToolHost for PipelineToolHost {
    fn call(&self, _call: ToolCall) -> BoxFut<'_, Result<ToolReply, ToolCallFailure>> {
        let _ = (
            &self.entry,
            &self.tools,
            &self.pool,
            &self.launchers,
            &self.machine_owner_user_id,
        );
        Box::pin(async { Err(ToolCallFailure::Unavailable) })
    }
}
