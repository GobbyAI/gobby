//! In-process waits for a completion: an agent run or a pipeline execution.

use std::time::Duration;

use gobby_core::route_family::BoxFut;
use serde_json::Value;
use uuid::Uuid;

/// What the durable row says about a completion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DurableCompletion {
    Pending,
    Missing,
    Settled(Value),
}

/// The durable row could not be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompletionUnread;

/// Reads the durable row of one kind of completion.
pub trait CompletionRead: Send + Sync {
    fn read(&self, completion_id: Uuid) -> BoxFut<'_, Result<DurableCompletion, CompletionUnread>>;
}

/// Why a wait ended without a result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitFailure {
    Missing,
    TimedOut,
}

/// The waits in progress in this process.
#[derive(Debug, Default)]
pub struct CompletionWaiter {}

impl CompletionWaiter {
    /// Not built yet: every wait times out at once.
    ///
    /// # Errors
    ///
    /// Always [`WaitFailure::TimedOut`].
    pub async fn wait(
        &self,
        _completion_id: Uuid,
        _timeout: Option<Duration>,
        _durable: &dyn CompletionRead,
    ) -> Result<Value, WaitFailure> {
        Err(WaitFailure::TimedOut)
    }

    /// Not built yet: releases nothing.
    pub fn notify(&self, _completion_id: Uuid, _result: &Value) -> usize {
        0
    }
}
