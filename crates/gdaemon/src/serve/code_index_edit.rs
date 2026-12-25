//! The serve-owned edit trigger for the native code-index family.

use gobby_codeindex::jobs::trigger::EditTrigger;
use gobby_core::family::Extensions;

/// The native tick and the future hub-local edit notifier read this same allocation.
pub(super) fn install(extensions: &mut Extensions) {
    extensions.insert(EditTrigger::new());
}

#[cfg(test)]
fn install_for_native(
    extensions: &mut Extensions,
    _mode: gobby_core::bootstrap::RunMode,
    _families: &[&'static dyn gobby_core::route_family::RouteFamily<crate::front_door::FrontDoorState>],
    _routes: &std::collections::BTreeMap<String, gobby_core::bootstrap::RouteBackend>,
) {
    install(extensions);
}

#[cfg(test)]
#[path = "code_index_edit/tests.rs"]
mod tests;
