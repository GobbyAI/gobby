//! The serve-owned edit trigger for the native code-index family.

use std::collections::BTreeMap;

use gobby_codeindex::jobs::native::FAMILY;
use gobby_codeindex::jobs::trigger::EditTrigger;
use gobby_core::bootstrap::{RouteBackend, RunMode};
use gobby_core::family::Extensions;
use gobby_core::route_family::RouteFamily;

use crate::front_door::{FrontDoorState, registry::activation_plan};

/// Share one trigger with the notifier only where the native periodic tick can consume it.
pub(super) fn install_for_native(
    extensions: &mut Extensions,
    mode: RunMode,
    families: &[&'static dyn RouteFamily<FrontDoorState>],
    routes: &BTreeMap<String, RouteBackend>,
) {
    if mode != RunMode::Node
        && activation_plan(families, routes)
            .iter()
            .any(|entry| entry.family.name() == FAMILY && entry.backend == RouteBackend::Native)
    {
        extensions.insert(EditTrigger::new());
    }
}

#[cfg(test)]
#[path = "code_index_edit/tests.rs"]
mod tests;
