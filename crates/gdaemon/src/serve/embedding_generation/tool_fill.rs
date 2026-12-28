//! Dormant fill of one project's cached external tools into the tool vectors.

#[cfg(test)]
use std::sync::atomic::AtomicUsize;
use std::{collections::BTreeMap, sync::Arc};

use gobby_core::{
    embedding_generation::EmbeddingServingSlot, family::ConfigEpochPublisher, postgres_pool::Pool,
};
use gobby_runtime::active_credentials::ActiveCredentials;
use uuid::Uuid;

/// What a search finds before it asks for ranked tools.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::serve) enum SearchState {
    /// The project sees no cached external tool.
    NoTools,
    Present,
    /// Tools without points. A fill is running.
    Generating,
    /// No serving lease, or the vector service does not answer.
    Unavailable,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::serve) struct ServerStats {
    pub(in crate::serve) embedded: usize,
    pub(in crate::serve) skipped: usize,
    pub(in crate::serve) failed: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(in crate::serve) struct FillStats {
    pub(in crate::serve) embedded: usize,
    /// Tools deleted between the listing and their write.
    pub(in crate::serve) skipped: usize,
    pub(in crate::serve) failed: usize,
    /// `server/tool: reason`, with the writer's fixed texts only.
    pub(in crate::serve) errors: Vec<String>,
    pub(in crate::serve) by_server: BTreeMap<String, ServerStats>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub(in crate::serve) enum FillError {
    #[error("tool vector service is unavailable")]
    Unavailable,
    #[error("an embedding switch to another configuration is in progress")]
    Switching,
}

pub(in crate::serve) struct ToolEmbeddingFill {
    pool: Arc<Pool>,
    slot: Arc<EmbeddingServingSlot>,
    config: Arc<ConfigEpochPublisher>,
    credentials: Option<Arc<ActiveCredentials>>,
    #[cfg(test)]
    pub(in crate::serve) write_attempts: AtomicUsize,
}

impl ToolEmbeddingFill {
    pub(in crate::serve) fn new(
        pool: Arc<Pool>,
        slot: Arc<EmbeddingServingSlot>,
        config: Arc<ConfigEpochPublisher>,
        credentials: Option<Arc<ActiveCredentials>>,
    ) -> Self {
        Self {
            pool,
            slot,
            config,
            credentials,
            #[cfg(test)]
            write_attempts: AtomicUsize::new(0),
        }
    }

    /// Write every cached external tool the project sees, or join its running fill.
    pub(in crate::serve) async fn fill(
        self: &Arc<Self>,
        _project: Uuid,
    ) -> Result<FillStats, FillError> {
        Err(FillError::Unavailable)
    }

    /// Answer without waiting for a fill, and start one for tools without points.
    pub(in crate::serve) async fn for_search(self: &Arc<Self>, _project: Uuid) -> SearchState {
        SearchState::Unavailable
    }
}
