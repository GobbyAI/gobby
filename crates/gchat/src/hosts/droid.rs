//! droid is unavailable until its provider host is installed.
#[cfg(test)]
mod permissions;
#[cfg(test)]
mod wire;

pub(super) struct Host;
impl super::ProviderHost for Host {}
