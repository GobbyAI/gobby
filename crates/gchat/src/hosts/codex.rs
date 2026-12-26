//! codex is unavailable until its provider host is installed.
pub(super) struct Host;
impl super::ProviderHost for Host {}

#[cfg(all(test, unix))]
#[path = "codex/tests.rs"]
mod tests;
