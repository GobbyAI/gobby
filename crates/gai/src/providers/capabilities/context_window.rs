use std::collections::BTreeMap;

use gobby_core::casefold::casefold;
use gobby_core::postgres_pool::Pool;

use super::coverage::ModelIdentity;

// Select the first matching provider row in snapshot order before checking its
// window. A later matching alias must not override that row's metadata fallback.
const RESOLVE: &str = "
    SELECT
        (SELECT CASE WHEN context_length > 0 THEN context_length END
         FROM provider_model_capabilities
         WHERE provider = $1 AND (canonical_model = $2 OR aliases ? $2)
         ORDER BY is_default DESC, display_name, canonical_model
         LIMIT 1),
        COALESCE(
            (SELECT context_length FROM model_metadata
             WHERE model = $3 AND context_length > 0),
            (SELECT context_length FROM model_metadata
             WHERE model = $4 AND context_length > 0)
        )";

pub(in crate::providers) enum ContextWindow {
    Matrix(i32),
    Registry(i32),
}

/// Read the best known window when neither the transcript nor the session
/// reports one. Alias keys are normalized provider/model pairs from AI config.
pub async fn resolve_context_window(
    pool: &Pool,
    aliases: &BTreeMap<ModelIdentity, String>,
    provider: &str,
    model: &str,
) -> Option<i32> {
    match resolve_context(pool, aliases, provider, model).await? {
        ContextWindow::Matrix(value) | ContextWindow::Registry(value) => Some(value),
    }
}

pub(in crate::providers) async fn resolve_context(
    pool: &Pool,
    aliases: &BTreeMap<ModelIdentity, String>,
    provider: &str,
    model: &str,
) -> Option<ContextWindow> {
    let alias_key = (casefold(provider.trim()), casefold(model.trim()));
    let target = aliases.get(&alias_key).map(|id| metadata_identity(id));
    let exact = metadata_identity(model);
    let client = pool.get().await.ok()?;
    let row = client
        .query_one(RESOLVE, &[&provider, &model, &exact, &target])
        .await
        .ok()?;
    let matrix = row.try_get::<_, Option<i32>>(0).ok()?;
    if let Some(value) = matrix {
        return Some(ContextWindow::Matrix(value));
    }
    row.try_get::<_, Option<i32>>(1)
        .ok()?
        .map(ContextWindow::Registry)
}

fn metadata_identity(model: &str) -> &str {
    const VENDORS: &[&str] = &[
        "anthropic",
        "openai",
        "moonshotai",
        "z-ai",
        "minimax",
        "qwen",
        "google",
    ];
    let model = model.trim();
    let model = model
        .strip_prefix("endpoint:")
        .and_then(|body| body.split_once('/'))
        .map(|(_, model)| model.trim())
        .filter(|model| !model.is_empty())
        .unwrap_or(model);
    if let Some((prefix, rest)) = model.split_once('/')
        && VENDORS
            .iter()
            .any(|vendor| vendor.eq_ignore_ascii_case(prefix))
    {
        return rest;
    }
    model
}
