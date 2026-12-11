//! Per-manager state for deferred Claude compaction deliveries.

use gobby_core::{hook_ledger::EpochScope, route_family::BoxFut};
use gobby_workflows::event::HookEvent;
use time::OffsetDateTime;

use super::DispatchError;

/// A guarded transcript scan always visits records in reverse write order.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BoundaryQuery {
    Newest,
    After(Option<String>),
    Since(OffsetDateTime),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BoundaryScan {
    pub newest: Option<String>,
    pub fresh: bool,
}

/// The transcript reader must reject inaccessible or foreign paths. `None`
/// denotes an unreadable transcript, distinct from a readable empty scan.
pub trait CompactionReader: Send + Sync {
    fn scan<'a>(
        &'a self,
        event: &'a HookEvent,
        query: BoundaryQuery,
    ) -> BoxFut<'a, Result<Option<BoundaryScan>, DispatchError>>;
}

#[derive(Debug, Default, PartialEq)]
pub struct CompactionRoute {
    pub held: bool,
    pub replays: Vec<HookEvent>,
}

#[derive(Default)]
pub struct CompactionOwnership {
    _reserved: (),
}

impl CompactionOwnership {
    pub fn route<'a>(
        &'a mut self,
        _event: &'a mut HookEvent,
        _scope: EpochScope,
        _received_at: OffsetDateTime,
        _reader: &'a dyn CompactionReader,
    ) -> BoxFut<'a, Result<CompactionRoute, DispatchError>> {
        Box::pin(async { Err(DispatchError::SeamUnavailable) })
    }
}

/// Dormant local transcript service. Never substitutes an unguarded path open.
pub struct UnboundCompactionReader;

impl CompactionReader for UnboundCompactionReader {
    fn scan<'a>(
        &'a self,
        _event: &'a HookEvent,
        _query: BoundaryQuery,
    ) -> BoxFut<'a, Result<Option<BoundaryScan>, DispatchError>> {
        Box::pin(async { Err(DispatchError::SeamUnavailable) })
    }
}

/// Scan reverse-ordered lines from the owner-provided guarded handle. This is
/// path-free, stops at the known baseline or older timestamp, and adds no scan cap.
pub fn scan_boundary_records(
    _lines: impl IntoIterator<Item = std::io::Result<Vec<u8>>>,
    _query: BoundaryQuery,
) -> Result<Option<BoundaryScan>, DispatchError> {
    Err(DispatchError::SeamUnavailable)
}
