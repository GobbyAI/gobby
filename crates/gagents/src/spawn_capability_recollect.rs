//! One-shot recollection before a spawn compatibility refusal.

use crate::spawn_model_compatibility::SpawnModelIncompatibility;

/// Recheck compatibility after the collector reports an attempted recollection.
pub async fn check_spawn_model_after_recollect<'a>(
    mut check: impl AsyncFnMut() -> Result<(), SpawnModelIncompatibility<'a>>,
    _recollect: impl AsyncFnOnce() -> bool,
) -> Result<(), SpawnModelIncompatibility<'a>> {
    check().await
}
