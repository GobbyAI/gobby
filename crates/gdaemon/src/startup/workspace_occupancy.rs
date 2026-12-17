use gobby_agents::spawn_occupancy::{ReconciledSpawnClaims, SpawnOccupancy};
use gobby_core::{postgres_pool::Pool, write_fence::WriteFence};
use gobby_terminals::host::HostInfo;
use uuid::Uuid;

pub(crate) async fn restore(
    _pool: &Pool,
    _machine: Uuid,
    _host: &HostInfo,
    _fence: &WriteFence,
    _occupancy: &SpawnOccupancy,
    recovered: anyhow::Result<ReconciledSpawnClaims>,
) -> anyhow::Result<()> {
    recovered?;
    anyhow::bail!("workspace occupancy restore is not composed")
}
