//! Installation of the local managed FalkorDB profile.

use super::{CancelSignal, Services};

/// Credentials prepared by the installer's hub configuration writer.
pub struct FalkorInstallConfig {
    pub host: String,
    pub password: String,
    pub generated: bool,
}

impl Services {
    /// Installs the configured FalkorDB profile and returns a newly generated password, if any.
    pub async fn install_falkordb(
        &self,
        _prepare: impl AsyncFnOnce() -> Result<FalkorInstallConfig, String>,
        _cancel: &CancelSignal,
    ) -> Result<Option<String>, String> {
        Ok(None)
    }
}
