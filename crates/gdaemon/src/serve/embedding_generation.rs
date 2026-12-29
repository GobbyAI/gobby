//! R4-owned embedding serving lease for a native consumer.

pub(super) mod production;
pub(super) mod switch;
#[cfg_attr(
    not(test),
    allow(
        dead_code,
        reason = "the embed route and the tool search will call this fill"
    )
)]
pub(super) mod tool_fill;
mod tool_rebuild;
#[cfg_attr(
    not(test),
    allow(dead_code, reason = "the Wave 5 tool route will call this writer")
)]
pub(super) mod tool_writer;

use std::{
    sync::{Arc, Mutex, OnceLock, Weak},
    time::Duration,
};

use gobby_core::{
    embedding_generation::{
        EmbeddingGenerationError as Error, EmbeddingGenerationState, EmbeddingServingBinding,
        EmbeddingServingLease, EmbeddingServingOwner, EmbeddingServingSlot, ServingGeneration,
    },
    family::FamilyContext,
    postgres_pool::{FenceCapture, Pool},
    route_family::BoxFut,
    write_fence::WriteFence,
};
use tokio::{
    sync::watch,
    time::{sleep, timeout},
};
use uuid::Uuid;

use crate::periodic::registry::{
    BindRefused, GroupOrigin, NativeFuture, NativeOutcome, NativeStep, NativeStop,
};
use crate::periodic::{Cadence, GroupSpec, Registry, SegmentSpec};

const STEP: &str = "embedding-serving-lease";
// Match the Python lease and renewal timing in embedding_lease.py.
const LEASE_DURATION: Duration = Duration::from_secs(30);
const INITIAL_RETRY: Duration = Duration::from_secs(1);
const MAX_RETRY: Duration = Duration::from_secs(5);
const REACQUIRE_POLL: Duration = Duration::from_secs(5);

/// A native consumer's resolved binding and catch-up proof, independent of the switch runner.
pub trait ServingSource: Send + Sync {
    /// Capture and verify a coherent serving binding from the current configuration.
    fn capture(&self) -> BoxFut<'_, Result<EmbeddingServingBinding, Error>>;

    /// Rebuild through the watermark carried by the supplied binding.
    fn rebuild<'a>(&'a self, binding: &'a EmbeddingServingBinding)
    -> BoxFut<'a, Result<(), Error>>;
}

/// Install this in the admitted family context to opt in to the daemon-owned lease.
pub struct ServingConsumer {
    source: Arc<dyn ServingSource>,
    slot: Arc<EmbeddingServingSlot>,
    owner: Mutex<Weak<ServingOwner>>,
}

impl ServingConsumer {
    pub fn new(source: Arc<dyn ServingSource>) -> Self {
        Self {
            source,
            slot: Arc::new(EmbeddingServingSlot::shared()),
            owner: Mutex::default(),
        }
    }

    pub fn current(&self) -> Option<Arc<ServingGeneration>> {
        self.slot.current()
    }

    pub(crate) fn slot(&self) -> Arc<EmbeddingServingSlot> {
        Arc::clone(&self.slot)
    }

    pub async fn retarget(&self) -> Result<(), Error> {
        self.owner().ok_or(Error::Unavailable)?.retarget().await
    }

    fn owner(&self) -> Option<Arc<ServingOwner>> {
        self.owner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .upgrade()
    }
}

pub(crate) struct ServingRegistration {
    pool: Arc<Pool>,
    consumer: Arc<ServingConsumer>,
    daemon_id: Uuid,
    refill_context: Option<FamilyContext>,
}

impl ServingRegistration {
    pub(crate) fn new(pool: Arc<Pool>, consumer: Arc<ServingConsumer>, daemon_id: Uuid) -> Self {
        Self {
            pool,
            consumer,
            daemon_id,
            refill_context: None,
        }
    }

    pub(crate) fn with_memory_refill(mut self, context: FamilyContext) -> Self {
        self.refill_context = Some(context);
        self
    }

    pub(crate) fn group() -> GroupSpec {
        group(LEASE_DURATION / 3)
    }

    pub(crate) fn bind(&self, registry: &Registry, fence: &WriteFence) -> Result<(), BindRefused> {
        let Some(authority) = self.pool.capture_fence_for(fence) else {
            tracing::warn!(
                "embedding serving native unbound: serve pool has no matching write fence"
            );
            return Ok(());
        };
        let mut owner = ServingOwner::new(
            EmbeddingGenerationState::new(Arc::clone(&self.pool)),
            self.daemon_id,
            LEASE_DURATION,
            Arc::clone(&self.consumer.source),
            authority,
        );
        owner.refill = self.refill_context.clone().map(|context| MemoryRefill {
            pool: Arc::clone(&self.pool),
            context,
            task: Mutex::new(None),
        });
        let owner = Arc::new(owner);
        let previous = {
            let mut installed = self
                .consumer
                .owner
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            // Binding precedes driver start. A refused binding leaves the previous owner intact.
            bind(registry, Some(Arc::clone(&owner)))?;
            owner.attach(&self.consumer.slot);
            std::mem::replace(&mut *installed, Arc::downgrade(&owner))
        };
        if let Some(previous) = previous.upgrade() {
            previous.dispose();
        }
        Ok(())
    }
}

pub(crate) struct ServingOwner {
    state: EmbeddingGenerationState,
    authority: FenceCapture,
    daemon_id: Uuid,
    duration: Duration,
    source: Arc<dyn ServingSource>,
    slot: OnceLock<EmbeddingServingOwner>,
    transition: tokio::sync::Mutex<()>,
    lifecycle: watch::Sender<OwnerState>,
    refill: Option<MemoryRefill>,
}

struct MemoryRefill {
    pool: Arc<Pool>,
    context: FamilyContext,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl Drop for MemoryRefill {
    fn drop(&mut self) {
        self.abort();
    }
}

impl MemoryRefill {
    fn abort(&self) {
        if let Some(task) = self
            .task
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
        {
            task.abort();
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OwnerState {
    Pending,
    Running,
    Disposed,
}

impl ServingOwner {
    pub(crate) fn new(
        state: EmbeddingGenerationState,
        daemon_id: Uuid,
        duration: Duration,
        source: Arc<dyn ServingSource>,
        authority: FenceCapture,
    ) -> Self {
        Self {
            state,
            authority,
            daemon_id,
            duration,
            source,
            slot: OnceLock::new(),
            transition: tokio::sync::Mutex::new(()),
            lifecycle: watch::channel(OwnerState::Pending).0,
            refill: None,
        }
    }

    pub(crate) fn attach(&self, slot: &Arc<EmbeddingServingSlot>) {
        // A shared slot can only retire an owner, so it remains claimable for its lifetime.
        self.slot.get_or_init(|| {
            slot.claim_owner()
                .expect("serving consumer has a shared slot")
        });
    }

    pub(crate) fn current(&self) -> Option<Arc<ServingGeneration>> {
        self.slot.get()?.current()
    }

    pub(crate) async fn retarget(&self) -> Result<(), Error> {
        let mut lifecycle = self.lifecycle.subscribe();
        match *lifecycle.borrow() {
            OwnerState::Pending => return Err(Error::Unavailable),
            OwnerState::Disposed => return Err(Error::StaleRetarget),
            OwnerState::Running => {}
        }
        tokio::select! {
            biased;
            _ = lifecycle.wait_for(|state| *state == OwnerState::Disposed) => Err(Error::StaleRetarget),
            result = async {
                let _transition = self.transition.lock().await;
                self.retarget_locked().await
            } => result,
        }
    }

    async fn retarget_locked(&self) -> Result<(), Error> {
        let slot = self.slot.get().ok_or(Error::Unavailable)?;
        if let Some(current) = self.current() {
            current.lease.fence();
        }
        if let Some(refill) = &self.refill {
            refill.abort();
        }
        let binding = self.source.capture().await?;
        let capture = slot.begin_retarget(&binding)?;
        if capture.rebuild_required {
            self.authority
                .clone()
                .scope(self.source.rebuild(&binding))
                .await?;
            if self.source.capture().await? != binding {
                return Err(Error::StaleRetarget);
            }
        }
        let lease = Arc::new(
            self.state
                .prepare_serving_lease(
                    self.daemon_id,
                    &binding,
                    self.duration,
                    binding.caught_up_watermark,
                )
                .with_write_fence(self.authority.clone())?,
        );
        lease.activate().await?;
        slot.publish_retarget(capture, binding, lease)?;
        if let (Some(refill), Some(generation)) = (&self.refill, slot.current()) {
            let mut task = refill
                .task
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if generation.binding.physical_names.is_some()
                && *self.lifecycle.borrow() == OwnerState::Running
            {
                let pool = Arc::clone(&refill.pool);
                let context = refill.context.clone();
                let authority = self.authority.clone();
                *task = Some(tokio::spawn(authority.scope(async move {
                    gobby_memory::refill_pending_vectors(pool, context, &generation).await;
                })));
            }
        }
        Ok(())
    }

    async fn maintain(&self) -> Result<(), Error> {
        let _transition = self.transition.lock().await;
        if let Some(current) = self.current() {
            match renew(&current.lease).await {
                Ok(()) => return Ok(()),
                Err(_) => {
                    current.lease.fence();
                    tracing::warn!("embedding serving lease fenced; attempting reacquisition");
                }
            }
        }
        self.retarget_locked().await
    }

    fn dispose(&self) {
        if let Some(slot) = self.slot.get() {
            slot.retire();
        }
        self.lifecycle.send_replace(OwnerState::Disposed);
        if let Some(refill) = &self.refill {
            refill.abort();
        }
    }
}

async fn renew(lease: &EmbeddingServingLease) -> Result<(), Error> {
    let mut backoff = INITIAL_RETRY;
    loop {
        match timeout(lease.remaining()?, lease.renew()).await {
            Ok(Err(error @ Error::LeaseRenewTransient(_))) => {
                if lease.remaining()? <= backoff {
                    return Err(error);
                }
                sleep(backoff).await;
                backoff = (backoff * 2).min(MAX_RETRY);
            }
            Ok(result) => return result,
            Err(_) => return Err(Error::LeaseExpired),
        }
    }
}

struct ServingStep(Arc<ServingOwner>);

struct DisposeOnStop<'a>(&'a ServingOwner);

impl Drop for DisposeOnStop<'_> {
    fn drop(&mut self) {
        self.0.dispose();
    }
}

impl NativeStep for ServingStep {
    fn run(&self, mut stop: NativeStop) -> NativeFuture {
        let owner = Arc::clone(&self.0);
        Box::pin(async move {
            if !owner.lifecycle.send_if_modified(|state| {
                if *state == OwnerState::Pending {
                    *state = OwnerState::Running;
                    true
                } else {
                    false
                }
            }) {
                return NativeOutcome {
                    ok: false,
                    error: Some(Error::StaleRetarget.to_string()),
                    next_delay: None,
                    count: None,
                };
            }
            let _dispose = DisposeOnStop(&owner);
            let mut lifecycle = owner.lifecycle.subscribe();
            tokio::select! {
                biased;
                () = stop.stopped() => {},
                _ = lifecycle.wait_for(|state| *state == OwnerState::Disposed) => {},
                () = async {
                    let mut unavailable = false;
                    loop {
                        let delay = match owner.maintain().await {
                            Ok(()) => {
                                unavailable = false;
                                owner.duration / 3
                            }
                            Err(_) => {
                                if !unavailable {
                                    tracing::warn!("embedding serving lease is unavailable");
                                    unavailable = true;
                                }
                                REACQUIRE_POLL
                            }
                        };
                        sleep(delay).await;
                    }
                } => {},
            }
            NativeOutcome {
                ok: true,
                error: None,
                next_delay: None,
                count: None,
            }
        })
    }
}

pub(crate) fn group(cadence: Duration) -> GroupSpec {
    GroupSpec {
        group: STEP.into(),
        origin: GroupOrigin::LeaseNative,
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
    registry: &Registry,
    owner: Option<Arc<ServingOwner>>,
) -> Result<(), BindRefused> {
    if let Some(owner) = owner {
        registry.bind_native(STEP, Arc::new(ServingStep(owner)))?;
    }
    Ok(())
}
