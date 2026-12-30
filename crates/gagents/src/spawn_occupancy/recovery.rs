#[cfg(any(unix, test))]
use std::collections::BTreeMap;

#[cfg(any(unix, test))]
use anyhow::{Context, ensure};
use gobby_core::{postgres_pool::Pool, write_fence::WriteFence};
use gobby_terminals::host::{HostInfo, HostSupervisor};
#[cfg(any(unix, test))]
use gobby_terminals::{
    repository::{State, Terminal},
    workspace_placement::PlacementAttempt,
};
use uuid::Uuid;

use super::SpawnClaim;
#[cfg(any(unix, test))]
use super::{SpawnResource, insert_claim};

#[cfg(test)]
#[path = "recovery/tests.rs"]
mod tests;

/// Claims recovered from a complete, authenticated host and durable terminal inventory.
#[derive(Debug)]
pub struct ReconciledSpawnClaims {
    machine_id: Uuid,
    epoch: String,
    lease_epoch: i64,
    claims: Vec<SpawnClaim>,
}

impl ReconciledSpawnClaims {
    /// Recover claims after predecessor fencing and host reconciliation, before admitting spawns.
    #[cfg(unix)]
    pub async fn recover(
        pool: &Pool,
        fence: &WriteFence,
        host: &HostSupervisor,
        expected: &HostInfo,
    ) -> anyhow::Result<Self> {
        let (epochs, rows) = host.reconciled_inventory(pool, fence, expected).await?;
        Ok(Self {
            machine_id: epochs.machine_id,
            epoch: epochs
                .current_epoch
                .context("reconciled host epoch is absent")?,
            lease_epoch: fence.epoch(),
            claims: project_claims(&rows)?,
        })
    }

    /// No authenticated inventory can be obtained on this platform.
    #[cfg(not(unix))]
    pub async fn recover(
        _pool: &Pool,
        _fence: &WriteFence,
        _host: &HostSupervisor,
        _expected: &HostInfo,
    ) -> anyhow::Result<Self> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "terminal host inventory reconciliation is unavailable on this platform",
        )
        .into())
    }

    pub fn machine_id(&self) -> Uuid {
        self.machine_id
    }

    /// The authenticated native terminal host epoch.
    pub fn epoch(&self) -> &str {
        &self.epoch
    }

    /// The admitted daemon write-fence epoch used to read the durable terminal rows.
    pub fn lease_epoch(&self) -> i64 {
        self.lease_epoch
    }

    pub fn into_claims(self) -> Vec<SpawnClaim> {
        self.claims
    }
}

#[cfg(any(unix, test))]
fn project_claims(rows: &[Terminal]) -> anyhow::Result<Vec<SpawnClaim>> {
    let mut claims = BTreeMap::new();
    for row in rows.iter().filter(|row| row.state == State::Pending) {
        for claim in launch_claims(row)? {
            insert_claim(&mut claims, claim)?;
        }
    }
    Ok(claims
        .into_iter()
        .map(|(resource, attempt_id)| SpawnClaim {
            resource,
            attempt_id,
        })
        .collect())
}

/// The claims the launch of `row` holds, whatever the row's state is now.
#[cfg(any(unix, test))]
pub fn launch_claims(row: &Terminal) -> anyhow::Result<Vec<SpawnClaim>> {
    let key = row
        .spawn_key
        .as_deref()
        .context("pending terminal spawn key is absent")?;
    let mut claims = Vec::new();
    let attempt_id = if let Ok(attempt) = PlacementAttempt::from_key(row.id, key) {
        claims.push(SpawnClaim {
            resource: SpawnResource::WorkspacePane(attempt.pane_id),
            attempt_id: attempt.attempt_id,
        });
        attempt.attempt_id
    } else if let Some(remote) = key.strip_prefix("remote:") {
        let run_id = Uuid::parse_str(remote).context("invalid remote spawn key")?;
        ensure!(
            row.agent_run_id == Some(run_id) && remote == run_id.to_string(),
            "remote spawn key does not match the durable agent run"
        );
        run_id
    } else {
        ensure!(key == row.id.to_string(), "unrecognized terminal spawn key");
        row.id
    };
    claims.push(SpawnClaim {
        resource: SpawnResource::Terminal(row.id),
        attempt_id,
    });
    Ok(claims)
}
