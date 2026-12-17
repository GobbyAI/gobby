//! The process-local registry for staged compact boundary confirmation.

use std::{future::Future, sync::Arc};

use gobby_sessions::handoff_dispatch::DeliveryClaim;
use tokio::sync::oneshot;
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq)]
pub struct TerminalProcess {
    pub terminal_id: Uuid,
    pub pid: u32,
    pub started_at: f64,
}

#[derive(Clone, Debug)]
pub struct BoundaryBinding {
    pub session_id: Uuid,
    pub machine_id: Uuid,
    pub project_id: Option<Uuid>,
    pub source: String,
    pub external_id: String,
    pub process: Option<TerminalProcess>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Unregister {
    Missing,
    Unconfirmed,
    Confirmed,
}

#[derive(Default)]
pub struct BoundaryRegistry {
    _private: (),
}

impl BoundaryRegistry {
    pub async fn register(
        &self,
        _binding: BoundaryBinding,
        _claim: Arc<DeliveryClaim>,
    ) -> Option<oneshot::Receiver<Uuid>> {
        None
    }

    pub async fn arm(&self, _claim: &DeliveryClaim) -> bool {
        false
    }

    pub async fn unregister(&self, _claim: &DeliveryClaim) -> Unregister {
        Unregister::Missing
    }

    pub async fn notify<E, F>(
        &self,
        _binding: &BoundaryBinding,
        _record: impl FnOnce(Arc<DeliveryClaim>, Uuid) -> F,
    ) -> Result<bool, E>
    where
        F: Future<Output = Result<bool, E>>,
    {
        Ok(false)
    }
}

#[cfg(test)]
#[path = "boundary_tests.rs"]
mod tests;
