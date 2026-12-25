//! The serve-owned edit trigger for the native code-index family.

use gobby_core::family::Extensions;

pub(super) fn install(_extensions: &mut Extensions) {}

#[cfg(test)]
#[path = "code_index_edit/tests.rs"]
mod tests;
