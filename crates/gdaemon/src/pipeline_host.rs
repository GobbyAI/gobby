//! Dormant production adapters behind the pipeline executor's seams.
//!
//! [`PipelineWaitHost`] answers `wait` steps from this process's deliveries and, through
//! [`CompletionReads`], from durable rows. [`ExecutionCompletions`] delivers a finished run to
//! its waiters and to its subscribed sessions. The two share one
//! [`gobby_agents::completion_wait::CompletionWaiter`]; with two, a wait is answered only by
//! its five-second recheck. [`PipelineToolHost`] makes each `mcp` step's call in process, under
//! the scope of the run's launcher.
//!
//! Construction is dormant. Nothing here logs a result, a prompt or a tool argument.

mod completions;
mod context;
pub mod events;
pub mod exec;
mod expansion;
mod prompts;
mod reads;
pub(crate) mod recovery;
mod runs;
mod runtime;
mod sessions;
mod tools;
mod wait;
pub mod webhooks;

#[cfg(test)]
mod adapter_tests;

pub use completions::ExecutionCompletions;
pub use context::PipelineProjectContext;
pub use expansion::ExpansionCleanup;
pub use prompts::PipelinePromptRunner;
pub use reads::CompletionReads;
pub use recovery::recover_approval_continuations;
pub use runs::{
    NativePipelineRunHost, PipelineRunServices, PipelineRunTerminal, TerminalSpawnHold,
};
pub use runtime::{NativeRuntimePorts, PipelineRuntime, RuntimePorts, WebhookSettings};
pub use sessions::NativePipelineSessions;
pub use tools::{LauncherUnread, PipelineToolHost, RunLaunchers};
pub use wait::PipelineWaitHost;
