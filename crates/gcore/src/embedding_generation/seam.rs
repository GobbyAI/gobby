use std::{
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use super::{EmbeddingGenerationError as Error, EmbeddingServingBinding, EmbeddingServingLease};
use crate::config::EmbeddingConfig;

/// A native vector projection that can build, replay and publish a generation.
pub trait CollectionRebuildSeam: Send + Sync {
    fn rebuild<'a>(
        &'a self,
        _physical_name: &'a str,
        _config: &'a EmbeddingConfig,
    ) -> Pin<Box<dyn Future<Output = Result<(), Error>> + Send + 'a>> {
        Box::pin(async { Ok(()) })
    }

    fn project_change<'a>(
        &'a self,
        _source_id: &'a str,
        _physical_name: &'a str,
        _config: &'a EmbeddingConfig,
    ) -> Pin<Box<dyn Future<Output = Result<(), Error>> + Send + 'a>> {
        Box::pin(async { Ok(()) })
    }

    fn promote<'a>(
        &'a self,
        _config: &'a EmbeddingConfig,
    ) -> Pin<Box<dyn Future<Output = Result<(), Error>> + Send + 'a>> {
        Box::pin(async { Ok(()) })
    }

    fn discard(&self) -> Pin<Box<dyn Future<Output = Result<(), Error>> + Send + '_>> {
        Box::pin(async { Ok(()) })
    }
}

/// One retarget attempt, valid only until superseded or disposed.
pub struct RetargetCapture {
    pub rebuild_required: bool,
    binding: Arc<EmbeddingServingBinding>,
}

pub struct ServingGeneration {
    pub binding: EmbeddingServingBinding,
    pub lease: Arc<EmbeddingServingLease>,
}

/// Publishes a model, collections and lease as one generation.
#[derive(Default)]
pub struct EmbeddingServingSlot {
    state: Mutex<SlotState>,
}

#[derive(Default)]
struct SlotState {
    pending: Option<Arc<EmbeddingServingBinding>>,
    current: Option<Arc<ServingGeneration>>,
    disposed: bool,
}

impl EmbeddingServingSlot {
    /// Fence the incumbent and capture the proposed replacement.
    pub fn begin_retarget(
        &self,
        binding: &EmbeddingServingBinding,
    ) -> Result<RetargetCapture, Error> {
        let mut slot = self.lock();
        let incumbent = slot.current.as_ref().map(|current| &current.binding);
        let latest = slot.pending.as_deref().or(incumbent);
        if slot.disposed
            || latest.is_some_and(|latest| {
                latest.revision > binding.revision
                    || (latest.revision == binding.revision
                        && latest.generation != binding.generation)
            })
        {
            return Err(Error::StaleRetarget);
        }

        let rebuild_required = incumbent.is_none_or(|current| {
            current.generation != binding.generation
                || current.revision != binding.revision
                || current.dim != binding.dim
                || current.physical_names != binding.physical_names
                || current.config.model != binding.config.model
                || current.config.query_prefix != binding.config.query_prefix
                || current.config.api_base != binding.config.api_base
        });
        if let Some(current) = &slot.current {
            current.lease.fence();
        }

        let binding = Arc::new(binding.clone());
        slot.pending = Some(Arc::clone(&binding));
        Ok(RetargetCapture {
            rebuild_required,
            binding,
        })
    }

    /// Install an activated successor only if this capture is still current.
    pub fn publish_retarget(
        &self,
        capture: RetargetCapture,
        binding: EmbeddingServingBinding,
        lease: Arc<EmbeddingServingLease>,
    ) -> Result<(), Error> {
        let mut slot = self.lock();
        let current_capture = slot
            .pending
            .as_ref()
            .is_some_and(|pending| Arc::ptr_eq(pending, &capture.binding));
        let lease_matches = lease.matches(&binding);

        if slot.disposed || !current_capture || *capture.binding != binding || !lease_matches {
            if lease_matches
                && slot
                    .current
                    .as_ref()
                    .is_none_or(|current| !Arc::ptr_eq(&current.lease, &lease))
            {
                lease.fence();
            }
            return Err(Error::StaleRetarget);
        }
        lease.assert_serving()?;
        slot.current = Some(Arc::new(ServingGeneration { binding, lease }));
        slot.pending = None;
        Ok(())
    }

    pub fn current(&self) -> Option<Arc<ServingGeneration>> {
        self.lock()
            .current
            .as_ref()
            .filter(|current| current.lease.assert_serving().is_ok())
            .cloned()
    }

    pub fn dispose(&self) {
        let mut slot = self.lock();
        slot.disposed = true;
        slot.pending = None;
        if let Some(current) = slot.current.take() {
            current.lease.fence();
        }
    }

    fn lock(&self) -> MutexGuard<'_, SlotState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}
