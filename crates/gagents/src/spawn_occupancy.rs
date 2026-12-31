//! Attempt ownership for workspace placement and in-doubt terminal dispatch.

use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};
use std::fmt;
use std::sync::Mutex;

use uuid::Uuid;

mod recovery;
pub use recovery::ReconciledSpawnClaims;
#[cfg(any(unix, test))]
pub use recovery::launch_claims;

/// The workspace and terminal registries use independent ID spaces.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum SpawnResource {
    WorkspacePane(Uuid),
    Terminal(Uuid),
}

/// The placement writer assigns a new attempt ID for each attempt and persists
/// it with the resources before dispatching effects that can outlive the writer.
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

impl fmt::Display for OccupancyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Unavailable => "spawn occupancy unavailable",
            Self::Conflict => "spawn resource already belongs to another attempt",
            Self::AlreadyInitialized => "spawn occupancy already initialized",
        })
    }
}

impl std::error::Error for OccupancyError {}

/// One authority shared by the placement writer and its local probes. A new
/// instance stays unavailable until the durable recovery snapshot is installed.
#[derive(Default)]
pub struct SpawnOccupancy {
    claims: Mutex<Option<BTreeMap<SpawnResource, Uuid>>>,
}

impl SpawnOccupancy {
    /// Checks exact attempt ownership for every claim in one snapshot.
    pub fn holds_all(&self, expected: &[SpawnClaim]) -> Result<bool, OccupancyError> {
        let claims = self
            .claims
            .lock()
            .map_err(|_| OccupancyError::Unavailable)?;
        let claims = claims.as_ref().ok_or(OccupancyError::Unavailable)?;
        Ok(expected
            .iter()
            .all(|claim| claims.get(&claim.resource) == Some(&claim.attempt_id)))
    }

    /// Install the complete snapshot after fencing the previous owner and
    /// reconciling durable placement and host outcomes. Leave this instance
    /// uninitialized while the snapshot is incomplete or uncertain.
    pub fn initialize(&self, recovered: &[SpawnClaim]) -> Result<(), OccupancyError> {
        let mut claims = self
            .claims
            .lock()
            .map_err(|_| OccupancyError::Unavailable)?;
        if claims.is_some() {
            return Err(OccupancyError::AlreadyInitialized);
        }
        let mut restored = BTreeMap::new();
        for &claim in recovered {
            insert_claim(&mut restored, claim)?;
        }
        *claims = Some(restored);
        Ok(())
    }

    /// Reserve a pane before inserting its row or mark a terminal before an
    /// in-doubt dispatch. A repeated mark from the same attempt is idempotent.
    pub fn mark(&self, claim: SpawnClaim) -> Result<(), OccupancyError> {
        let mut claims = self
            .claims
            .lock()
            .map_err(|_| OccupancyError::Unavailable)?;
        insert_claim(claims.as_mut().ok_or(OccupancyError::Unavailable)?, claim)
    }

    /// Release this attempt's claim after durable bind or rollback. A stale
    /// or repeated settlement returns false and leaves other claims intact.
    pub fn settle(&self, claim: SpawnClaim) -> Result<bool, OccupancyError> {
        let mut claims = self
            .claims
            .lock()
            .map_err(|_| OccupancyError::Unavailable)?;
        let claims = claims.as_mut().ok_or(OccupancyError::Unavailable)?;
        if let Entry::Occupied(entry) = claims.entry(claim.resource)
            && *entry.get() == claim.attempt_id
        {
            entry.remove();
            return Ok(true);
        }
        Ok(false)
    }

    /// Return the requested pane IDs held by placement attempts.
    pub fn workspace_spawns_in_flight(&self, ids: &[Uuid]) -> Result<Vec<Uuid>, OccupancyError> {
        self.held_ids(ids, SpawnResource::WorkspacePane)
    }

    /// Return the requested terminal IDs held by in-doubt dispatch attempts.
    pub fn terminal_spawns_in_doubt(&self, ids: &[Uuid]) -> Result<Vec<Uuid>, OccupancyError> {
        self.held_ids(ids, SpawnResource::Terminal)
    }

    fn held_ids(
        &self,
        ids: &[Uuid],
        resource: fn(Uuid) -> SpawnResource,
    ) -> Result<Vec<Uuid>, OccupancyError> {
        let claims = self
            .claims
            .lock()
            .map_err(|_| OccupancyError::Unavailable)?;
        let claims = claims.as_ref().ok_or(OccupancyError::Unavailable)?;
        let held: BTreeSet<_> = ids
            .iter()
            .copied()
            .filter(|&id| claims.contains_key(&resource(id)))
            .collect();
        Ok(held.into_iter().collect())
    }
}

fn insert_claim(
    claims: &mut BTreeMap<SpawnResource, Uuid>,
    claim: SpawnClaim,
) -> Result<(), OccupancyError> {
    match claims.entry(claim.resource) {
        Entry::Vacant(entry) => {
            entry.insert(claim.attempt_id);
            Ok(())
        }
        Entry::Occupied(entry) if *entry.get() == claim.attempt_id => Ok(()),
        Entry::Occupied(_) => Err(OccupancyError::Conflict),
    }
}
