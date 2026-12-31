//! Hub release target state shared by channel and machine projections.

use std::{ops::AsyncFnOnce, sync::Mutex};

use semver::Version;
use tokio::sync::Mutex as AsyncMutex;

#[cfg(test)]
mod tests;

/// The last successfully resolved target release.
#[derive(Default)]
pub struct ReleaseTargetCache {
    current: Mutex<Option<Version>>,
    refreshing: AsyncMutex<()>,
}

impl ReleaseTargetCache {
    /// Read the last target while a refresh may be in progress.
    pub fn current(&self) -> Option<Version> {
        self.current
            .lock()
            .expect("release target mutex poisoned")
            .clone()
    }

    /// Serialize refreshes. The resolver must authenticate the release manifest
    /// and apply hub contract compatibility before returning a target. A complete
    /// resolution with no compatible release clears the cache, while an error
    /// keeps the prior result.
    pub async fn refresh<E>(
        &self,
        resolve: impl AsyncFnOnce() -> Result<Option<Version>, E>,
    ) -> Result<Option<Version>, E> {
        let _refresh = self.refreshing.lock().await;
        let selected = resolve().await?;
        *self.current.lock().expect("release target mutex poisoned") = selected.clone();
        Ok(selected)
    }
}
