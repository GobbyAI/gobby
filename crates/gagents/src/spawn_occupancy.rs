//! Attempt ownership for workspace placement and in-doubt terminal dispatch.

use uuid::Uuid;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SpawnResource {
    WorkspacePane(Uuid),
    Terminal(Uuid),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SpawnClaim {
    pub resource: SpawnResource,
    pub attempt_id: Uuid,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OccupancyError {
    Unavailable,
    Conflict,
    AlreadyInitialized,
}

#[derive(Default)]
pub struct SpawnOccupancy {
    _pending: (),
}

impl SpawnOccupancy {
    pub fn initialize(&self, _recovered: &[SpawnClaim]) -> Result<(), OccupancyError> {
        Ok(())
    }

    pub fn mark(&self, _claim: SpawnClaim) -> Result<(), OccupancyError> {
        Err(OccupancyError::Unavailable)
    }

    pub fn settle(&self, _claim: SpawnClaim) -> Result<bool, OccupancyError> {
        Err(OccupancyError::Unavailable)
    }

    pub fn workspace_spawns_in_flight(&self, _ids: &[Uuid]) -> Result<Vec<Uuid>, OccupancyError> {
        Err(OccupancyError::Unavailable)
    }

    pub fn terminal_spawns_in_doubt(&self, _ids: &[Uuid]) -> Result<Vec<Uuid>, OccupancyError> {
        Err(OccupancyError::Unavailable)
    }
}
