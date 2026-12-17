use anyhow::{Context, ensure};
use gobby_agents::spawn_occupancy::{ReconciledSpawnClaims, SpawnOccupancy};
use gobby_core::{postgres_pool::Pool, write_fence::WriteFence};
use gobby_terminals::host::HostInfo;
use uuid::Uuid;

use crate::workspace_effects::restore_occupancy;

pub(crate) async fn restore(
    pool: &Pool,
    machine: Uuid,
    host: &HostInfo,
    fence: &WriteFence,
    occupancy: &SpawnOccupancy,
    recovered: anyhow::Result<ReconciledSpawnClaims>,
) -> anyhow::Result<()> {
    let recovered = recovered?;
    ensure!(
        recovered.machine_id() == machine,
        "recovery machine mismatch"
    );
    ensure!(
        recovered.epoch() == host.epoch,
        "recovery host epoch mismatch"
    );
    ensure!(
        recovered.lease_epoch() == fence.epoch(),
        "recovery lease epoch mismatch"
    );
    let capture = pool
        .capture_fence_for(fence)
        .context("workspace occupancy restore requires the active lease fence")?;
    capture
        .scope(restore_occupancy(pool, machine, occupancy, async {
            Ok(recovered.into_claims())
        }))
        .await
}
