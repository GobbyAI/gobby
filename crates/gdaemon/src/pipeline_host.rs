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
mod reads;
mod tools;
mod wait;

#[cfg(test)]
mod adapter_tests;
#[cfg(test)]
mod events;
#[cfg(test)]
mod exec;
#[cfg(test)]
mod webhooks;

pub use completions::ExecutionCompletions;
pub use reads::CompletionReads;
pub use tools::{LauncherUnread, PipelineToolHost, RunLaunchers};
pub use wait::PipelineWaitHost;
