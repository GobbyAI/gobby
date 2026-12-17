//! Dormant owners for admitted hook edits.

use std::fmt;
use std::sync::Arc;
use std::time::Instant;

use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres_pool::Pool;
use gobby_workflows::event::HookEvent;
use gobby_workflows::seams::NodeCheckoutBackend;
use uuid::Uuid;

/// The identity and checkout epoch fixed by ingress admission.
#[derive(Clone, Copy)]
pub struct HookEditScope {
    pub session: Uuid,
    pub project: Uuid,
    pub machine: Uuid,
    pub epoch: EpochScope,
    pub deadline: Instant,
}

#[derive(Debug)]
pub enum EditReservationError {
    Refused(String),
    Host(anyhow::Error),
}

impl fmt::Display for EditReservationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(reason) => formatter.write_str(reason),
            Self::Host(error) => fmt::Display::fmt(error, formatter),
        }
    }
}

impl std::error::Error for EditReservationError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Refused(_) => None,
            Self::Host(error) => Some(error.as_ref()),
        }
    }
}

impl From<anyhow::Error> for EditReservationError {
    fn from(error: anyhow::Error) -> Self {
        Self::Host(error)
    }
}

type IndexNotification<'a> = &'a (dyn Fn(Uuid, &str, &str) + Sync);

/// Owner API for a future hook composer.
pub struct HookEditOwner<'a, B> {
    _pool: Arc<Pool>,
    _open_node: Arc<dyn Fn() -> B + Send + Sync>,
    _notify_index: Option<IndexNotification<'a>>,
}

impl<'a, B: NodeCheckoutBackend> HookEditOwner<'a, B> {
    pub fn new(
        pool: Arc<Pool>,
        open_node: impl Fn() -> B + Send + Sync + 'static,
        notify_index: Option<IndexNotification<'a>>,
    ) -> Self {
        Self {
            _pool: pool,
            _open_node: Arc::new(open_node),
            _notify_index: notify_index,
        }
    }

    pub async fn reserve_edit_path(
        &self,
        _scope: HookEditScope,
        _event: &HookEvent,
    ) -> Result<(), EditReservationError> {
        Ok(())
    }

    pub async fn release_edit_path(
        &self,
        scope: HookEditScope,
        event: &HookEvent,
    ) -> anyhow::Result<()> {
        self.release_worktree_edit_calls(scope, event).await
    }

    pub async fn release_worktree_edit_calls(
        &self,
        _scope: HookEditScope,
        _event: &HookEvent,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    pub async fn record_file_mutation(
        &self,
        _scope: HookEditScope,
        _event: &HookEvent,
        _is_canonical_edit: bool,
    ) -> anyhow::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests;
