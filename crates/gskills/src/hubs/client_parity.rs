//! Recorded reply cases for the native skill hub clients.

#[cfg(test)]
use serde_json::Value;

#[cfg(test)]
use crate::hubs::HubSkill;

// Empty projections let the initial parity tests run before adding client behavior.
#[cfg(test)]
fn clawdhub_search_rows(_reply: &str) -> Vec<HubSkill> {
    Vec::new()
}

#[cfg(test)]
fn skillsmp_search_rows(_reply: &Value) -> Vec<HubSkill> {
    Vec::new()
}

#[cfg(test)]
fn github_collection_directory_names(_reply: &Value) -> Vec<&str> {
    Vec::new()
}

#[cfg(test)]
fn github_topic_item_id(_item: &str) -> Result<String, &'static str> {
    Err("invalid GitHub topic item ID")
}

#[cfg(test)]
fn claude_plugins_search_rows(_reply: &Value) -> Vec<HubSkill> {
    Vec::new()
}

#[cfg(test)]
mod tests;
