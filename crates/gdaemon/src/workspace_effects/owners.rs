use std::sync::Arc;

use gobby_agents::spawn_occupancy::SpawnOccupancy;
use gobby_terminals::{SpawnOwners, Uncertain};
use uuid::Uuid;

pub(super) struct CoexistingOwners<P> {
    pub(super) python: P,
    pub(super) native: Arc<SpawnOccupancy>,
}

impl<P: SpawnOwners> SpawnOwners for CoexistingOwners<P> {
    async fn workspace_spawns_in_flight(&self, ids: &[Uuid]) -> Result<Vec<Uuid>, Uncertain> {
        let python = self.python.workspace_spawns_in_flight(ids).await?;
        let native = self
            .native
            .workspace_spawns_in_flight(ids)
            .map_err(|_| Uncertain)?;
        union(ids, python, native)
    }

    async fn terminal_spawns_in_doubt(&self, ids: &[Uuid]) -> Result<Vec<Uuid>, Uncertain> {
        let python = self.python.terminal_spawns_in_doubt(ids).await?;
        let native = self
            .native
            .terminal_spawns_in_doubt(ids)
            .map_err(|_| Uncertain)?;
        union(ids, python, native)
    }
}

fn union(ids: &[Uuid], mut python: Vec<Uuid>, native: Vec<Uuid>) -> Result<Vec<Uuid>, Uncertain> {
    if python.iter().any(|id| !ids.contains(id)) {
        return Err(Uncertain);
    }
    python.extend(native);
    python.sort_unstable();
    python.dedup();
    Ok(python)
}
