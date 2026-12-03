//! `gobby.config.hooks.HookTimeoutConfig` validators. The context-limit floor
//! (`_require_context_limit_floor`) lands with its own pair: until then the key rules
//! run without it, and `require_context_limit_floor` stays unported.

use super::Port;
use crate::json::Json;
use crate::pystr::{casefold, strip};

pub(super) fn lookup(name: &str) -> Option<Port> {
    match name {
        "gobby.config.hooks.HookTimeoutConfig.normalize_additional_context_limits" => {
            Some(normalize_additional_context_limits)
        }
        _ => None,
    }
}

/// `HookTimeoutConfig.normalize_additional_context_limits`: provider keys stripped and
/// casefolded, refused when empty or when two become the same.
fn normalize_additional_context_limits(limits: &Json) -> Result<Json, String> {
    let Json::Object(entries) = limits else {
        return Ok(limits.clone());
    };
    let mut normalized: Vec<(String, Json)> = Vec::with_capacity(entries.len());
    for (raw_key, limit) in entries {
        let key = casefold(strip(raw_key));
        if key.is_empty() {
            return Err("provider key must be non-empty".to_string());
        }
        if normalized.iter().any(|(seen, _)| *seen == key) {
            return Err(format!("duplicate provider key after normalization: {key}"));
        }
        normalized.push((key, limit.clone()));
    }
    Ok(Json::Object(normalized))
}
