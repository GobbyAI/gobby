use std::sync::Arc;

use gobby_agents::spawn_occupancy::SpawnOccupancy;
use gobby_terminals::{SpawnOwners, Uncertain};
use uuid::Uuid;

pub(super) struct CoexistingOwners<P> {
    pub(super) python: P,
    pub(super) _native: Arc<SpawnOccupancy>,
}

impl<P: SpawnOwners> SpawnOwners for CoexistingOwners<P> {
    async fn workspace_spawns_in_flight(&self, ids: &[Uuid]) -> Result<Vec<Uuid>, Uncertain> {
        self.python.workspace_spawns_in_flight(ids).await
    }

    async fn terminal_spawns_in_doubt(&self, ids: &[Uuid]) -> Result<Vec<Uuid>, Uncertain> {
        self.python.terminal_spawns_in_doubt(ids).await
    }
}
