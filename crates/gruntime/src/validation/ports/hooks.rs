//! `gobby.config.hooks.HookTimeoutConfig` validators, using the ingress context-limit floor.

use gobby_ingress::adapters::context_delivery::{
    MAX_CONTEXT_LABEL_CHARS, minimum_additional_context_limit,
};
use num_bigint::BigInt;

use super::Port;
use crate::json::Json;
use crate::pystr::{casefold, strip};

pub(super) fn lookup(name: &str) -> Option<Port> {
    match name {
        "gobby.config.hooks.HookTimeoutConfig.require_context_limit_floor" => {
            Some(require_context_limit_floor)
        }
        "gobby.config.hooks.HookTimeoutConfig.normalize_additional_context_limits" => {
            Some(normalize_additional_context_limits)
        }
        _ => None,
    }
}

fn check_context_limit_floor(limit: &Json) -> Result<(), String> {
    let Json::Int(digits) = limit else {
        return Ok(());
    };
    let minimum = minimum_additional_context_limit();
    if digits
        .parse::<BigInt>()
        .is_ok_and(|value| value < BigInt::from(minimum))
    {
        return Err(format!(
            "additional context limit {digits} is below the minimum {minimum}, derived from \
             the {MAX_CONTEXT_LABEL_CHARS}-character context label bound"
        ));
    }
    Ok(())
}

fn require_context_limit_floor(limit: &Json) -> Result<Json, String> {
    check_context_limit_floor(limit)?;
    Ok(limit.clone())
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
        check_context_limit_floor(limit)?;
        if normalized.iter().any(|(seen, _)| *seen == key) {
            return Err(format!("duplicate provider key after normalization: {key}"));
        }
        normalized.push((key, limit.clone()));
    }
    Ok(Json::Object(normalized))
}
