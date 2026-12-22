//! Agent-menu presses settled but not yet committed, each kept with the selection it settled
//! under, so its commit writes through that selection and never selects by id again.
//!
//! An entry lives exactly as long as its own inbound row is in flight: its commit takes it,
//! and the inbound batch releases every row it settled when it ends, however it ends. The
//! table is bounded by the rows in flight, never by evicting a press already admitted.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};

use super::{ActiveChannel, Uuid};

#[derive(Default)]
pub(super) struct Settled(Mutex<HashMap<Uuid, ActiveChannel>>);

impl Settled {
    /// Keeps `selected` for the press `row` until its commit or its batch's end.
    pub(super) fn keep(&self, row: Uuid, selected: ActiveChannel) {
        self.lock().insert(row, selected);
    }

    /// Takes the selection the press `row` settled under, if its batch still holds it.
    pub(super) fn take(&self, row: Uuid) -> Option<ActiveChannel> {
        self.lock().remove(&row)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<Uuid, ActiveChannel>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}
