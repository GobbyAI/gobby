//! Compile-safe monitor boundary for the TERM-HOST liveness witnesses.

use std::{future::Future, sync::Arc, time::Duration};

use chrono::{DateTime, Utc};
use gobby_core::postgres_pool::Pool;
use gobby_sessions::{mutate::StatusSink, processor::Processor};
use gobby_terminals::native_seat::Foreground;
use serde_json::{Map, Value};
use tokio::sync::watch;
use uuid::Uuid;

use crate::front_door::hook_execution::lanes::SummaryScheduler;

struct Monitor {
    pool: Arc<Pool>,
    machine_id: Uuid,
    status_sink: StatusSink,
    summaries: Arc<dyn SummaryScheduler>,
    processor: Option<Arc<Processor>>,
}

#[derive(Clone, Copy)]
enum TerminalProbe<'a> {
    Unavailable,
    Available { host_epoch: Option<&'a str> },
}

impl Monitor {
    async fn poll(
        &self,
        _terminal: TerminalProbe<'_>,
        _foreground: impl Fn(&Map<String, Value>) -> Foreground,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    async fn check(
        &self,
        _candidate: &Candidate,
        _terminal: TerminalProbe<'_>,
        _foreground: impl Fn(&Map<String, Value>) -> Foreground,
    ) -> anyhow::Result<bool> {
        Ok(false)
    }
}

struct Candidate {
    id: Uuid,
    machine_id: Uuid,
    status: String,
    updated_at: DateTime<Utc>,
    terminal_context: Map<String, Value>,
}

async fn poll_loop<Fut: Future<Output = ()>>(
    _interval: Duration,
    _ready: impl Fn() -> bool,
    _stop: watch::Receiver<bool>,
    _sweep: impl FnMut() -> Fut,
) {
}

#[cfg(test)]
mod tests;
