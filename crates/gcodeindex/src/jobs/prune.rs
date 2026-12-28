//! Hourly code-index prune step.

use std::io;
use std::sync::Arc;

use gobby_code::node::hub::job_prune::prune_scheduled;
use gobby_core::family::{FamilyContext, LeaseState};
use gobby_core::machine::read_machine_id_from_home;
use gobby_core::periodic::{NativeContext, NativeFuture, NativeOutcome, NativeStep, NativeStop};
use gobby_core::postgres_pool::Pool;
use gobby_core::write_fence::WriteFence;

use super::JobSlot;
use crate::family::prepare_prune;

pub const STEP: &str = "code-index-prune";

pub fn prune_step(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    let family = context
        .family
        .ok_or_else(|| io::Error::other("prune requires a family context"))?;
    let pool = family
        .serve_pool()
        .ok_or_else(|| io::Error::other("prune requires the serve pool"))?;
    let fence = context
        .fence
        .ok_or_else(|| io::Error::other("prune requires a write fence"))?;
    if family.lease_state() != Some(LeaseState::Active) || pool.capture_fence_for(fence).is_none() {
        return Err(io::Error::other("prune requires the active lease"));
    }
    let machine_id = read_machine_id_from_home(context.home)
        .map_err(|_| io::Error::other("prune requires the installed machine id"))?;
    Ok(Arc::new(Prune(Arc::new(State {
        family: family.clone(),
        pool,
        fence: fence.clone(),
        machine_id,
        database_url: context.database_url.to_owned(),
        slot: JobSlot::default(),
    }))))
}

struct Prune(Arc<State>);

struct State {
    family: FamilyContext,
    pool: Arc<Pool>,
    fence: WriteFence,
    machine_id: String,
    database_url: String,
    slot: JobSlot,
}

impl State {
    fn interrupted(&self, stop: &NativeStop) -> bool {
        *stop.0.borrow()
            || stop.0.has_changed().is_err()
            || self.family.lease_state() != Some(LeaseState::Active)
            || self.pool.capture_fence_for(&self.fence).is_none()
    }

    async fn run(self: Arc<Self>, stop: NativeStop) -> Result<Option<u64>, &'static str> {
        if self.interrupted(&stop) {
            return Err("code-index prune stopped or lost its lease");
        }
        let Some(guard) = self.slot.try_begin() else {
            return Ok(None);
        };
        let Some(prepared) = prepare_prune(&self.family, None)
            .await
            .map_err(|_| "code-index prune configuration unavailable")?
        else {
            return Ok(None);
        };
        // Await the blocking pass on shutdown. The worker checks the same stop and
        // lease before each effect, and retains the slot until its last write exits.
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            let retention = prepared.retention;
            let hub = prepared.hub(&self.machine_id);
            let outcome = prune_scheduled(&self.database_url, &hub, retention, &self.fence, || {
                self.interrupted(&stop)
            })
            .map_err(|_| "code-index prune failed")?;
            if self.interrupted(&stop) {
                return Err("code-index prune stopped or lost its lease");
            }
            let Some(outcome) = outcome else {
                return Ok(None);
            };
            if !outcome.failed.is_empty() {
                return Err("code-index prune failed for one or more projects");
            }
            Ok(Some(outcome.completed.len() as u64))
        })
        .await
        .map_err(|_| "code-index prune worker failed")?
    }
}

impl NativeStep for Prune {
    fn run(&self, stop: NativeStop) -> NativeFuture {
        let state = Arc::clone(&self.0);
        Box::pin(async move {
            let result = state.run(stop).await;
            NativeOutcome {
                ok: result.is_ok(),
                error: result.err().map(str::to_owned),
                next_delay: None,
                count: result.ok().flatten(),
            }
        })
    }
}
