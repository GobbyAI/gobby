//! Windows, and any other platform without a socket-owner reader: no observation.
//!
//! The Windows reader needs the IP helper's extended TCP owner tables, which no crate in
//! this build binds; until one does, every peer here proves nothing (ruling 31).

use gobby_core::admission::ProcessStart;

use super::AcceptedTuple;

pub(super) fn socket_owners(_tuple: AcceptedTuple) -> Option<Vec<u32>> {
    None
}

pub(super) fn start(_pid: u32) -> Option<ProcessStart> {
    None
}

pub(super) fn real_uid(_pid: u32) -> Option<u32> {
    None
}

pub(super) fn own_uid() -> u32 {
    u32::MAX
}

pub(super) fn effective_uid(_pid: u32) -> Option<u32> {
    None
}

pub(super) fn own_euid() -> u32 {
    u32::MAX
}
