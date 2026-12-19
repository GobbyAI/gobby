//! Settles the delivery receipts in the hub's inbox outside a startup pass: a live delivery's
//! acknowledgment, and a replay's, without waiting for the next pass.
//!
//! Only receipt files are touched, through the pass's own settlement; every other file stays as
//! it is. The drain settles nothing until the recovery driver has run its step: the driver runs
//! it only when the hooks family owns `RecoverySlot::HookInboxDrain`, so under Proxy, Compare or
//! an inactive cut no acknowledgment is settled here (R23319-C4ARM-1bc4bce4).
//!
//! Owed by the cut that contributes the owner row (Flip A): the armed state lasts for the
//! process because a backend or cut change takes a restart today. A cut that can deactivate at
//! runtime must disarm the drain when it does.

use super::{
    BARRIER_BUDGET, BARRIER_POLL, Core, Hub, HubInboxDrain, PassFault, Shape, fault_text, ordinary,
    shape,
};
use crate::hook_spool::{prepare_drain, read_bytes};
use anyhow::Context;
use gobby_core::{durable_file::FileLock, family::lifecycle::HookError};
use serde_json::Value;
use std::{
    path::Path,
    sync::{Arc, atomic::Ordering},
};
use tokio::time::Instant;

/// The one line a live settlement logs when its budget runs out. It names no session, path,
/// delivery or receipt.
const BUDGET_EXPIRED: &str =
    "hub hook drain: live acknowledgments left for the next pass at the barrier budget";

/// How long a settlement waits for the drain lock a pass holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AckWait {
    /// A live delivery: retries the lock every `BARRIER_POLL` until `BARRIER_BUDGET`, then
    /// settles nothing and leaves the receipts for the next pass.
    Live,
    /// A replay, which runs inside a pass: one try, so it never waits on its own pass.
    Replay,
}

impl HubInboxDrain {
    /// Settles the receipts in the inbox and returns how many were consumed. An unarmed or
    /// stopping drain returns `Ok(0)` before any lock, listing or query. A receipt written after
    /// the listing is left for the next call or pass.
    pub async fn settle_acks(&self, wait: AckWait) -> Result<usize, HookError> {
        let core = &self.core;
        if !core.armed.load(Ordering::Acquire) || core.stopping() {
            return Ok(0);
        }
        let Some(lock) = core.ack_lock(wait).await? else {
            if wait == AckWait::Live {
                tracing::info!(target: "gobby.hooks", "{BUDGET_EXPIRED}");
            }
            return Ok(0);
        };
        let hub = Hub::read(&core.gobby_home).await?;
        let lock = Arc::new(lock);
        let mut settled = 0;
        for path in core.listing().await? {
            match core.settle_file(&hub, &path, &lock).await {
                Ok(true) => settled += 1,
                Ok(false) => (),
                Err(error) if error.downcast_ref::<PassFault>().is_some() => {
                    let text = fault_text(&path, &error);
                    tracing::warn!(target: "gobby.hooks", "hub hook drain settlement failed at {text}");
                    return Err(ordinary(format!("settlement failed at {text}")));
                }
                Err(error) => tracing::warn!(
                    target: "gobby.hooks",
                    "hub hook drain retaining {}",
                    fault_text(&path, &error)
                ),
            }
        }
        Ok(settled)
    }
}

impl Core {
    /// The drain lock: one try for a replay; for a live delivery, a try every `BARRIER_POLL`
    /// until `BARRIER_BUDGET` has passed. None when a pass still holds it.
    async fn ack_lock(&self, wait: AckWait) -> Result<Option<FileLock>, HookError> {
        let deadline = Instant::now() + BARRIER_BUDGET;
        loop {
            let inbox = self.inbox.clone();
            let lock = tokio::task::spawn_blocking(move || prepare_drain(&inbox))
                .await
                .map_err(ordinary)?
                .map_err(ordinary)?;
            if lock.is_some() || wait == AckWait::Replay {
                return Ok(lock);
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(None);
            }
            tokio::time::sleep(BARRIER_POLL.min(deadline - now)).await;
        }
    }

    /// One listed file under the drain lock: a receipt is settled as a pass settles it, and any
    /// other file is left untouched. Answers whether a receipt was consumed.
    async fn settle_file(
        &self,
        hub: &Hub,
        path: &Path,
        lock: &Arc<FileLock>,
    ) -> anyhow::Result<bool> {
        let owned = path.to_owned();
        let (bytes, _, mut identity) =
            tokio::task::spawn_blocking(move || read_bytes(&owned)).await??;
        let Ok(envelope) = serde_json::from_slice::<Value>(&bytes) else {
            return Ok(false);
        };
        let Some(Shape::Receipt {
            receipt_id,
            generation,
        }) = shape(&envelope)
        else {
            return Ok(false);
        };
        identity._drain_lock = Some(Arc::clone(lock));
        let id = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .context("invalid envelope filename")?;
        self.settle_receipt(hub, path, id, receipt_id, generation, &identity)
            .await
    }
}
