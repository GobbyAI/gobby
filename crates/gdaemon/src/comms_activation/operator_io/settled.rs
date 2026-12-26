//! Agent-menu presses settled but not yet committed, each kept with the selection it settled
//! under, so its commit writes through that selection and never selects by id again.
//!
//! An entry lives exactly as long as its own inbound row is in flight: its commit takes it,
//! and the inbound batch releases every row it settled when it ends, however it ends. The
//! table is bounded by the rows in flight, never by evicting a press already admitted.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};

use super::{ActiveChannel, FenceCapture, Uuid};

/// The selection a press settled under, and the lease.
type Admitted = (ActiveChannel, FenceCapture);

#[derive(Default)]
pub(super) struct Settled(Mutex<HashMap<Uuid, Admitted>>);

impl Settled {
    /// Keeps both for the press `row` until its commit or its batch's end.
    pub(super) fn keep(&self, row: Uuid, selected: ActiveChannel, lease: FenceCapture) {
        self.lock().insert(row, (selected, lease));
    }

    /// Takes what the press `row` settled under, if its batch still holds it.
    pub(super) fn take(&self, row: Uuid) -> Option<Admitted> {
        self.lock().remove(&row)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<Uuid, Admitted>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}
