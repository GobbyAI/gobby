//! acp is unavailable until its provider host is installed.
pub(super) struct Host;
impl super::ProviderHost for Host {}

#[cfg(all(test, unix))]
pub(super) fn permission_reply(
    _input: crate::turn_hooks::ToolInput,
) -> gobby_core::acp::PreToolDecision {
    gobby_core::acp::PreToolDecision::Deny { reason: None }
}

#[cfg(all(test, unix))]
pub(super) mod tests;
