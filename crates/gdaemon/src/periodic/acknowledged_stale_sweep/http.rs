//! On-demand invocation of the same stale-transition and cleanup owners as the monitor.

use gobby_agents::agent_mutation_routes::CleanupHandler;
use gobby_core::family::Extensions;
use gobby_core::route_family::BoxFut;
use tokio::sync::watch;

use super::*;
use crate::front_door::hook_execution::lanes::LaneHandles;

struct CleanupFence(WriteFence);

pub(crate) fn install(extensions: &mut Extensions, fence: WriteFence) {
    extensions.insert(CleanupFence(fence));
    extensions.insert(CleanupHandler(|family, timeout| -> BoxFut<'_, _> {
        Box::pin(cleanup(family, timeout))
    }));
}

async fn cleanup(family: &FamilyContext, timeout_minutes: u64) -> anyhow::Result<Vec<Uuid>> {
    let handles = family
        .extension::<LaneHandles>()
        .ok_or_else(|| anyhow::anyhow!("daemon lifecycle is unavailable"))?;
    let Some(hold) = handles.stop.hold_end() else {
        return Ok(Vec::new());
    };
    let fence = family
        .extension::<CleanupFence>()
        .ok_or_else(|| anyhow::anyhow!("cleanup lease is unavailable"))?;
    let sweep = build(family, &fence.0)?;
    let capture = sweep.lease.capture()?.apart();
    let timeout_minutes = i32::try_from(timeout_minutes)?;
    tokio::spawn(capture.scope(async move {
        let _hold = hold;
        sweep_for_request(sweep, timeout_minutes).await
    }))
    .await?
}

async fn sweep_for_request(sweep: StaleSweep, timeout_minutes: i32) -> anyhow::Result<Vec<Uuid>> {
    let running = sweep.time_out_running(timeout_minutes).await?;
    for (run_id, _) in running.failed {
        tracing::warn!(%run_id, "stale running agent could not be settled");
    }
    let mut run_ids = running.timed_out;
    let pending = fail_stale_pending_runs(
        sweep.lease.pool(),
        sweep.machine_id,
        SystemTime::now(),
        PENDING_TIMEOUT,
        LIVE_PENDING_TIMEOUT,
    )
    .await?;
    let mut seen: BTreeSet<Uuid> = run_ids.iter().copied().collect();
    run_ids.extend(pending.into_iter().filter(|id| seen.insert(*id)));

    // Stop admission is already held. Continue after either client or server stops listening,
    // while the lease remains valid.
    let (_signal, stopped) = watch::channel(false);
    let stop = NativeStop(stopped);
    for &run_id in &run_ids {
        if !sweep.still_terminal(run_id).await? {
            continue;
        }
        let handoff = CompletionHandoff::Existing {
            run_id,
            message: None,
        };
        if sweep.delivery.deliver_completion(handoff).await.is_err() {
            tracing::warn!(%run_id, "stale run completion handoff was refused");
            continue;
        }
        if sweep.reap(run_id, &stop).await.is_err() {
            tracing::warn!(%run_id, "stale run sandbox cleanup failed");
        }
    }
    Ok(run_ids)
}
