use serde_json::Value;
use unicase::UniCase;

use crate::envelope::python_strip;

use super::context_delivery::{
    ADDITIONAL_CONTEXT_LIMIT, INLINE_CONTEXT_HEADROOM, minimum_additional_context_limit,
};

pub fn additional_context_limit(
    provider: Option<&str>,
    overrides: &Value,
    global: &Value,
) -> usize {
    let minimum = minimum_additional_context_limit();
    let valid = |value: &Value| {
        usize::try_from(value.as_u64()?)
            .ok()
            .filter(|limit| *limit >= minimum)
    };
    provider
        .map(python_strip)
        .filter(|source| !source.is_empty())
        .and_then(|source| overrides.get(UniCase::new(source).to_folded_case()))
        .and_then(valid)
        .or_else(|| valid(global))
        .unwrap_or(ADDITIONAL_CONTEXT_LIMIT)
}

pub fn inline_context_budget(limit: usize) -> usize {
    limit.saturating_sub(INLINE_CONTEXT_HEADROOM)
}
