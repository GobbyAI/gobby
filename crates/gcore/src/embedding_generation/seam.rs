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

/// Mutation authority for one owner of a shared serving slot.
pub struct EmbeddingServingOwner {
    slot: Arc<EmbeddingServingSlot>,
    token: Arc<OwnerToken>,
}

struct OwnerToken;

#[derive(Default)]
enum SlotAuthority {
    #[default]
    Standalone,
    Disposed,
    Shared(Option<Arc<OwnerToken>>),
}

impl SlotAuthority {
    fn permits(&self, owner: Option<&Arc<OwnerToken>>) -> bool {
        match (self, owner) {
            (Self::Standalone, None) => true,
            (Self::Shared(Some(current)), Some(owner)) => Arc::ptr_eq(current, owner),
            _ => false,
        }
    }
}

#[derive(Default)]
struct SlotState {
    pending: Option<Arc<EmbeddingServingBinding>>,
    current: Option<Arc<ServingGeneration>>,
    authority: SlotAuthority,
}

impl EmbeddingServingSlot {
    /// Create a slot whose mutations require a scoped owner.
    pub fn shared() -> Self {
        Self {
            state: Mutex::new(SlotState {
                authority: SlotAuthority::Shared(None),
                ..SlotState::default()
            }),
        }
    }

    /// Install a new owner, retiring the incumbent and its pending retarget.
    pub fn claim_owner(self: &Arc<Self>) -> Result<EmbeddingServingOwner, Error> {
        let mut slot = self.lock();
        if !matches!(slot.authority, SlotAuthority::Shared(_)) {
            return Err(Error::StaleRetarget);
        }
        let token = Arc::new(OwnerToken);
        slot.clear_generation();
        slot.authority = SlotAuthority::Shared(Some(Arc::clone(&token)));
        Ok(EmbeddingServingOwner {
            slot: Arc::clone(self),
            token,
        })
    }

    /// Fence the incumbent and capture the proposed replacement.
    pub fn begin_retarget(
        &self,
        binding: &EmbeddingServingBinding,
    ) -> Result<RetargetCapture, Error> {
        self.lock_for(None)?.begin_retarget(binding)
    }

    /// Install an activated successor only if this capture is still current.
    pub fn publish_retarget(
        &self,
        capture: RetargetCapture,
        binding: EmbeddingServingBinding,
        lease: Arc<EmbeddingServingLease>,
    ) -> Result<(), Error> {
        self.publish_as(None, capture, binding, lease)
    }

    fn publish_as(
        &self,
        owner: Option<&Arc<OwnerToken>>,
        capture: RetargetCapture,
        binding: EmbeddingServingBinding,
        lease: Arc<EmbeddingServingLease>,
    ) -> Result<(), Error> {
        let mut slot = self.lock();
        if owner.is_none() && matches!(slot.authority, SlotAuthority::Shared(_)) {
            return Err(Error::StaleRetarget);
        }
        if !slot.authority.permits(owner) {
            return Err(slot.reject_candidate(&binding, &lease));
        }
        slot.publish_retarget(capture, binding, lease)
    }

    pub fn current(&self) -> Option<Arc<ServingGeneration>> {
        self.lock().current()
    }

    /// Permanently dispose of a standalone slot.
    pub fn dispose(&self) {
        if let Ok(mut slot) = self.lock_for(None) {
            slot.clear_generation();
            slot.authority = SlotAuthority::Disposed;
        }
    }

    fn lock_for(
        &self,
        owner: Option<&Arc<OwnerToken>>,
    ) -> Result<MutexGuard<'_, SlotState>, Error> {
        let slot = self.lock();
        if slot.authority.permits(owner) {
            Ok(slot)
        } else {
            Err(Error::StaleRetarget)
        }
    }

    fn lock(&self) -> MutexGuard<'_, SlotState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl EmbeddingServingOwner {
    pub fn begin_retarget(
        &self,
        binding: &EmbeddingServingBinding,
    ) -> Result<RetargetCapture, Error> {
        self.slot
            .lock_for(Some(&self.token))?
            .begin_retarget(binding)
    }

    pub fn publish_retarget(
        &self,
        capture: RetargetCapture,
        binding: EmbeddingServingBinding,
        lease: Arc<EmbeddingServingLease>,
    ) -> Result<(), Error> {
        self.slot
            .publish_as(Some(&self.token), capture, binding, lease)
    }

    pub fn current(&self) -> Option<Arc<ServingGeneration>> {
        self.slot.lock_for(Some(&self.token)).ok()?.current()
    }

    /// Retire this owner's generation and allow another owner to claim the slot.
    pub fn retire(&self) {
        if let Ok(mut slot) = self.slot.lock_for(Some(&self.token)) {
            slot.clear_generation();
            slot.authority = SlotAuthority::Shared(None);
        }
    }
}

impl SlotState {
    fn begin_retarget(
        &mut self,
        binding: &EmbeddingServingBinding,
    ) -> Result<RetargetCapture, Error> {
        let incumbent = self.current.as_ref().map(|current| &current.binding);
        let latest = self.pending.as_deref().or(incumbent);
        if latest.is_some_and(|latest| {
            latest.revision > binding.revision
                || (latest.revision == binding.revision && latest.generation != binding.generation)
        }) {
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
        if let Some(current) = &self.current {
            current.lease.fence();
        }

        let binding = Arc::new(binding.clone());
        self.pending = Some(Arc::clone(&binding));
        Ok(RetargetCapture {
            rebuild_required,
            binding,
        })
    }

    fn publish_retarget(
        &mut self,
        capture: RetargetCapture,
        binding: EmbeddingServingBinding,
        lease: Arc<EmbeddingServingLease>,
    ) -> Result<(), Error> {
        let current_capture = self
            .pending
            .as_ref()
            .is_some_and(|pending| Arc::ptr_eq(pending, &capture.binding));
        if !current_capture || *capture.binding != binding || !lease.matches(&binding) {
            return Err(self.reject_candidate(&binding, &lease));
        }
        lease.assert_serving()?;
        self.current = Some(Arc::new(ServingGeneration { binding, lease }));
        self.pending = None;
        Ok(())
    }

    fn reject_candidate(
        &self,
        binding: &EmbeddingServingBinding,
        lease: &Arc<EmbeddingServingLease>,
    ) -> Error {
        if lease.matches(binding)
            && self
                .current
                .as_ref()
                .is_none_or(|current| !Arc::ptr_eq(&current.lease, lease))
        {
            lease.fence();
        }
        Error::StaleRetarget
    }

    fn current(&self) -> Option<Arc<ServingGeneration>> {
        self.current
            .as_ref()
            .filter(|current| current.lease.assert_serving().is_ok())
            .cloned()
    }

    fn clear_generation(&mut self) {
        self.pending = None;
        if let Some(current) = self.current.take() {
            current.lease.fence();
        }
    }
}
