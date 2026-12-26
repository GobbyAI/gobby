//! droid is unavailable until its provider host is installed.
#[cfg(test)]
mod permissions;

pub(super) struct Host;
impl super::ProviderHost for Host {}
