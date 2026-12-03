//! R4-owned embedding serving lease for a native consumer.

use std::{sync::Arc, time::Duration};

use gobby_core::{
    embedding_generation::{
        EmbeddingGenerationError, EmbeddingGenerationState, EmbeddingServingBinding,
        ServingGeneration,
    },
    route_family::BoxFut,
};
use uuid::Uuid;

use crate::periodic::registry::BindRefused;
use crate::periodic::{Cadence, GroupSpec, Registry, SegmentSpec};

const STEP: &str = "embedding-serving-lease";

#[expect(
    dead_code,
    reason = "The fail-closed test stub does not call its source yet"
)]
pub(crate) trait ServingSource: Send + Sync {
    fn capture(&self) -> BoxFut<'_, Result<EmbeddingServingBinding, EmbeddingGenerationError>>;

    /// Rebuild through the watermark carried by the supplied binding.
    fn rebuild<'a>(
        &'a self,
        binding: &'a EmbeddingServingBinding,
    ) -> BoxFut<'a, Result<(), EmbeddingGenerationError>>;
}

pub(crate) struct ServingOwner;

impl ServingOwner {
    pub(crate) fn new(
        _state: EmbeddingGenerationState,
        _daemon_id: Uuid,
        _duration: Duration,
        _source: Arc<dyn ServingSource>,
    ) -> Self {
        Self
    }

    pub(crate) fn current(&self) -> Option<Arc<ServingGeneration>> {
        None
    }

    pub(crate) async fn retarget(&self) -> Result<(), EmbeddingGenerationError> {
        Err(EmbeddingGenerationError::Unavailable)
    }
}

pub(crate) fn group(cadence: Duration) -> GroupSpec {
    GroupSpec {
        group: STEP.into(),
        segments: vec![SegmentSpec::Native {
            step: STEP.into(),
            skip_rest_on_error: true,
            error_scope: STEP.into(),
        }],
        slots: Vec::new(),
        node_slots: None,
        hub_only: true,
        iteration_timeout: None,
        cadence: Cadence {
            first_run: Duration::ZERO,
            next: cadence,
        },
    }
}

pub(crate) fn bind(
    _registry: &Registry,
    _owner: Option<Arc<ServingOwner>>,
) -> Result<(), BindRefused> {
    Ok(())
}
