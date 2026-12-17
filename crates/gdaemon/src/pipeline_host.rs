//! Dormant production adapters behind the pipeline executor's seams.
//!
//! [`PipelineWaitHost`] answers `wait` steps from this process's deliveries and, through
//! [`CompletionReads`], from durable rows. [`ExecutionCompletions`] delivers a finished run to
//! its waiters and to its subscribed sessions. The two share one
//! [`gobby_agents::completion_wait::CompletionWaiter`]; with two, a wait is answered only by
//! its five-second recheck.
//!
//! Nothing composes these yet. No type here implements `Debug`, and nothing logs a result, an
//! error text or a prompt.

mod completions;
mod reads;
mod wait;

pub use completions::ExecutionCompletions;
pub use reads::CompletionReads;
pub use wait::PipelineWaitHost;
