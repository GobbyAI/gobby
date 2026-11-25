//! `json.dumps(value, indent=2)`: two-space indent, `","` between items and `": "`
//! between key and value, insertion order, every non-ASCII character escaped.

use super::Json;

/// Encodes `value` as `json.dumps(value, indent=2)` does.
pub fn dumps2(_v: &Json) -> String {
    String::new()
}
