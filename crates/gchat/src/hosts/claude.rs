//! claude is unavailable until its provider host is installed.
mod context;
mod delivery;
mod events;

pub(super) struct Host;
impl super::ProviderHost for Host {}
