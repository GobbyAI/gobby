//! A hand-off recipient's adoption of its pre-claim edits (`adopt_unclaimed_edits`,
//! src/gobby/workflows/task_claim_state.py:824-870 at fa7fa2a83f). Not ported yet: the
//! recipient keeps every pending record.

use std::collections::BTreeMap;

use gobby_core::postgres_pool::{Pool, Transaction};
use uuid::Uuid;

use super::{CheckoutProbe, TransferError};
use crate::write::WriteError;

/// One path's content as the checkout holds it now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fingerprint {
    /// The content hash of a regular file or a link target.
    Present(String),
    Absent,
    /// The path exists but its content could not be read.
    Unreadable,
}

/// One checkout's answer for a set of paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FingerprintRead {
    /// Per-path facts; a path left out counts as unreadable.
    Observed(BTreeMap<String, Fingerprint>),
    /// No observation at all: the checkout could not be inspected.
    Unavailable,
}

/// What the recipient's ledger held before any lock, with the probe's answers.
pub(super) struct Observed;

pub(super) async fn observe(
    _pool: &Pool,
    _recipient: Option<Uuid>,
    _task_id: &str,
    _probe: Option<&dyn CheckoutProbe>,
) -> Result<Observed, WriteError> {
    Ok(Observed)
}

pub(super) async fn adopt(
    _tx: &Transaction<'_>,
    _recipient: Uuid,
    _task_id: &str,
    _observed: &Observed,
) -> Result<(), TransferError> {
    Ok(())
}
