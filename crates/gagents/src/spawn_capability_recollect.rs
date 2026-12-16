//! One-shot recollection before a spawn compatibility refusal.

use crate::spawn_model_compatibility::SpawnModelIncompatibility;

/// Return an initial acceptance immediately. On refusal, ask the collector to
/// refresh once. A reported attempt triggers a fresh compatibility check even
/// if the collector did not publish a new catalog.
pub async fn check_spawn_model_after_recollect<'a>(
    mut check: impl AsyncFnMut() -> Result<(), SpawnModelIncompatibility<'a>>,
    recollect: impl AsyncFnOnce() -> bool,
) -> Result<(), SpawnModelIncompatibility<'a>> {
    let Err(initial_refusal) = check().await else {
        return Ok(());
    };
    if !recollect().await {
        return Err(initial_refusal);
    }
    check().await
}
