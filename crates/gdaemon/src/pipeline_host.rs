//! Dormant production adapters behind the pipeline executor's seams.
//!
//! [`PipelineWaitHost`] answers `wait` steps from this process's deliveries and, through
//! [`CompletionReads`], from durable rows. [`ExecutionCompletions`] delivers a finished run to
//! its waiters and to its subscribed sessions. The two share one
//! [`gobby_agents::completion_wait::CompletionWaiter`]; with two, a wait is answered only by
//! its five-second recheck. [`PipelineToolHost`] makes each `mcp` step's call in process, under
//! the scope of the run's launcher.
//!
//! Nothing composes these yet. No type here implements `Debug`, and nothing logs a result, an
//! error text, a prompt or a tool argument.

mod completions;
pub mod events;
pub mod exec;
mod expansion;
mod reads;
mod tools;
mod wait;
pub mod webhooks;

#[cfg(test)]
mod adapter_tests;

pub use completions::ExecutionCompletions;
pub use expansion::ExpansionCleanup;
pub use reads::CompletionReads;
pub use tools::{LauncherUnread, PipelineToolHost, RunLaunchers};
pub use wait::PipelineWaitHost;
