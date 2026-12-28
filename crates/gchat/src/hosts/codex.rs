//! The default chat registry has no configured Codex host.

use super::ProviderHost;

pub(super) struct Unavailable;
impl ProviderHost for Unavailable {}

mod implementation;

pub use implementation::Host;
