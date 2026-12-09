//! YAML export for the JSON-shaped config tree.

use gobby_core::pyyaml::{self, KeyOrder};

use crate::json::Json;

/// Emit the bytes of PyYAML's sorted, block-style safe dump.
pub fn safe_dump(value: &Json) -> String {
    pyyaml::safe_dump(value, KeyOrder::Sorted)
}
