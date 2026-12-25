//! The serve-owned edit trigger for the native code-index family.

use gobby_codeindex::jobs::trigger::EditTrigger;
use gobby_core::family::Extensions;

/// The native tick and the future hub-local edit notifier read this same allocation.
pub(super) fn install(extensions: &mut Extensions) {
    extensions.insert(EditTrigger::new());
}

#[cfg(test)]
#[path = "code_index_edit/tests.rs"]
mod tests;
