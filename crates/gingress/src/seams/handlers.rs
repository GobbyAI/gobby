//! Dormant handler and pending-context ports over the shared workflow event model.

use std::{error::Error, fmt, future::Future, pin::Pin};

use gobby_workflows::event::{HookEvent, HookEventType, HookResponse};

#[cfg(test)]
mod tests;

/// Manager-visible failure class; the manager owns response mapping.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum HandlerError {
    Ingress { reason: String },
    Handler { message: String },
    SeamUnavailable { message: String },
}

impl fmt::Display for HandlerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ingress { reason } => formatter.write_str(reason),
            Self::Handler { message } => formatter.write_str(message),
            Self::SeamUnavailable { message } => write!(formatter, "seam unavailable: {message}"),
        }
    }
}

impl Error for HandlerError {}

/// Handler registry; callers decide dispatch order and admission.
pub trait HookHandlers: Send + Sync {
    fn has_handler(&self, event_type: HookEventType) -> bool;

    fn handle_session_start<'a>(
        &'a self,
        event: &'a mut HookEvent,
    ) -> Pin<Box<dyn Future<Output = Result<HookResponse, HandlerError>> + Send + 'a>>;

    fn handle_session_end<'a>(
        &'a self,
        event: &'a mut HookEvent,
    ) -> Pin<Box<dyn Future<Output = Result<HookResponse, HandlerError>> + Send + 'a>>;

    fn handle_event<'a>(
        &'a self,
        event: &'a mut HookEvent,
    ) -> Pin<Box<dyn Future<Output = Result<HookResponse, HandlerError>> + Send + 'a>>;
}

/// Failure to read or persist a pending component; no delivery is implied.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PendingContextError {
    QueueUnavailable,
    Storage { message: String },
}

impl fmt::Display for PendingContextError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::QueueUnavailable => formatter.write_str("pending context queue unavailable"),
            Self::Storage { message } => {
                write!(formatter, "pending context storage failed: {message}")
            }
        }
    }
}

impl Error for PendingContextError {}

/// Pending-context operations at the manager's ordered call boundary.
pub trait GrokPendingContext: Send + Sync {
    fn mark_briefing_turn<'a>(
        &'a self,
        event: &'a mut HookEvent,
    ) -> Pin<Box<dyn Future<Output = Result<(), PendingContextError>> + Send + 'a>>;

    fn process_response<'a>(
        &'a self,
        event: &'a mut HookEvent,
        response: &'a mut HookResponse,
    ) -> Pin<Box<dyn Future<Output = Result<(), PendingContextError>> + Send + 'a>>;

    fn flush_response<'a>(
        &'a self,
        event: &'a mut HookEvent,
        response: &'a mut HookResponse,
    ) -> Pin<Box<dyn Future<Output = Result<(), PendingContextError>> + Send + 'a>>;
}
