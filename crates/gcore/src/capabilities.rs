//! Agent capability vocabulary and permission predicates.

pub const ALL_CAPABILITIES: &str = "*";
pub const MERGE_BASE_COMMITS: &str = "";

pub fn holds_capability(_held: &[String], _required: &str) -> bool {
    false
}

pub fn capabilities_contain(_held: &[String], _required: &[String]) -> bool {
    false
}
