use std::collections::BTreeSet;

use anyhow::{Context, ensure};
use gobby_core::{postgres_pool::Pool, write_fence::WriteFence};
use tokio::time::timeout;
use uuid::Uuid;

use super::{EpochSnapshot, HostInfo, HostSupervisor, READY_DEADLINE, open_control};
use crate::{
    reconcile::{Observation, match_reconciled_inventory},
    repository::{self, Terminal},
};

impl HostSupervisor {
    /// Verify the active host's inventory against durable native rows after reconciliation.
    /// Call during fenced startup, after predecessor severance and before admitting spawns.
    pub async fn reconciled_inventory(
        &self,
        pool: &Pool,
        fence: &WriteFence,
        expected: &HostInfo,
    ) -> anyhow::Result<(EpochSnapshot, Vec<Terminal>)> {
        let capture = pool
            .capture_fence_for(fence)
            .context("terminal recovery fence is not bound")?;
        capture
            .scope(async {
                let machine = Uuid::parse_str(&self.inner.options.machine_id)?;
                let epochs = self.epoch_snapshot().await?;
                let (mut client, host) = open_control(&self.inner.options).await?;
                ensure!(
                    epochs.machine_id == machine
                        && host.pid == expected.pid
                        && host.start_fingerprint == expected.start_fingerprint
                        && host.epoch == expected.epoch
                        && epochs.current_epoch.as_deref() == Some(host.epoch.as_str())
                        && !epochs.exited_epochs.contains(&host.epoch),
                    "terminal recovery host changed before inventory"
                );

                let before = timeout(READY_DEADLINE, client.list()).await??;
                let after = timeout(READY_DEADLINE, client.list()).await??;
                let ping = timeout(READY_DEADLINE, client.ping()).await??;
                let confirmed = self.epoch_snapshot().await?;
                ensure!(
                    confirmed.machine_id == machine
                        && confirmed.current_epoch == epochs.current_epoch
                        && ping.host_pid == host.pid
                        && ping.host_epoch == host.epoch,
                    "terminal recovery host changed during inventory"
                );

                // Read the durable rows under the admitted lease after both host observations.
                let mut rows = pool
                    .fenced_transaction(None, async |tx| {
                        repository::list_reconcilable(tx, machine).await
                    })
                    .await?;
                match_reconciled_inventory(
                    machine,
                    &epochs,
                    Observation::Accepted(&before),
                    &rows,
                )?;
                let matched = match_reconciled_inventory(
                    machine,
                    &confirmed,
                    Observation::Accepted(&after),
                    &rows,
                )?;
                let ids: BTreeSet<_> = matched.into_iter().map(|row| row.id).collect();
                rows.retain(|row| ids.contains(&row.id));
                Ok((confirmed, rows))
            })
            .await
    }
}
