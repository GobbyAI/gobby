//! Active configuration and readiness for Voice audio providers.

use gobby_runtime::config::ActiveState;

#[cfg(test)]
mod tests;

/// Configuration supplied by the active Voice snapshot.
pub struct AudioConfig {
    /// Voice master switch.
    pub enabled: bool,
    /// Local speech-to-text switch.
    pub stt_enabled: bool,
    /// Configured Whisper model.
    pub whisper_model: String,
    /// Configured Whisper device.
    pub whisper_device: String,
    /// Configured Whisper compute type.
    pub whisper_compute_type: String,
    /// Compatible endpoint metadata in configuration order.
    pub compatible: Vec<CompatibleAudioConfig>,
}

/// Configuration for an OpenAI-compatible audio endpoint.
pub struct CompatibleAudioConfig {
    /// Capability registry provider ID.
    pub provider: String,
    /// API base URL.
    pub url: String,
    /// Audio model name.
    pub model: String,
    /// Expose transcription.
    pub transcription_enabled: bool,
    /// Expose translation.
    pub translation_enabled: bool,
    /// Request timeout in seconds.
    pub timeout_seconds: f64,
}

/// Local Whisper readiness.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WhisperAvailability {
    /// Voice is disabled.
    VoiceDisabled,
    /// Voice is enabled and STT is disabled.
    SttDisabled,
    /// The Whisper runtime is unavailable.
    RuntimeUnavailable,
    /// The Whisper runtime is available.
    Available,
}

/// Compatible endpoint with its resolved credential held privately.
pub struct BoundAudio {
    /// Endpoint metadata from the active configuration.
    pub endpoint: CompatibleAudioConfig,
    api_key: Option<String>,
}

impl BoundAudio {
    /// Borrow the credential when preparing the provider.
    pub fn api_key(&self) -> Option<&str> {
        self.api_key.as_deref()
    }
}

/// Refusal to load or bind Voice audio configuration.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum AudioConfigError {
    /// The active configuration could not be read.
    #[error("active Voice configuration unavailable")]
    Unavailable,
    /// The active audio configuration is malformed.
    #[error("invalid active Voice audio configuration")]
    InvalidConfig,
    /// A credential is missing or could not be resolved.
    #[error("Voice audio credential unavailable")]
    CredentialUnavailable,
    /// The active revision changed during binding.
    #[error("active Voice configuration changed during credential binding")]
    RevisionChanged,
}

impl AudioConfig {
    /// Project Voice settings from the active deployment snapshot.
    pub fn from_active(_active: &ActiveState) -> Result<Option<Self>, AudioConfigError> {
        Ok(None)
    }

    /// Check readiness, invoking the probe only with Voice and STT enabled.
    pub fn whisper_availability(&self, _probe: Option<&dyn Fn() -> bool>) -> WhisperAvailability {
        WhisperAvailability::RuntimeUnavailable
    }
}

#[cfg(test)]
async fn bind_compatible_from(
    _read_active: impl AsyncFnMut() -> Result<Option<ActiveState>, AudioConfigError>,
    _secret: impl AsyncFnMut(&str) -> Result<Option<String>, AudioConfigError>,
) -> Result<Vec<BoundAudio>, AudioConfigError> {
    Err(AudioConfigError::Unavailable)
}
