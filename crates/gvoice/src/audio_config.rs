//! Active configuration and readiness for Voice audio providers.

use gobby_core::postgres_pool::Pool;
use gobby_runtime::config::{ActiveState, active_state};
use gobby_runtime::secret_write::normalize_and_validate_secret_name;
use gobby_runtime::secrets::SecretStore;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value};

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
#[derive(Deserialize)]
pub struct CompatibleAudioConfig {
    /// Capability registry provider ID.
    pub provider: String,
    /// API base URL.
    pub url: String,
    /// Audio model name.
    pub model: String,
    /// Expose transcription.
    #[serde(default = "enabled")]
    pub transcription_enabled: bool,
    /// Expose translation.
    #[serde(default = "enabled")]
    pub translation_enabled: bool,
    /// Request timeout in seconds.
    #[serde(default = "default_timeout")]
    pub timeout_seconds: f64,
    #[serde(default, rename = "api_key", deserialize_with = "secret_reference")]
    secret_name: Option<String>,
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
    pub fn from_active(active: &ActiveState) -> Result<Option<Self>, AudioConfigError> {
        let values = &active.document.active_values;
        if !values.keys().any(|key| key.starts_with("voice.")) {
            return Ok(None);
        }
        Ok(Some(Self {
            enabled: setting(values, "voice.enabled")?.unwrap_or(false),
            stt_enabled: setting(values, "voice.stt_enabled")?.unwrap_or(true),
            whisper_model: setting(values, "voice.whisper_model_size")?
                .unwrap_or_else(|| "base".into()),
            whisper_device: setting(values, "voice.whisper_device")?
                .unwrap_or_else(|| "auto".into()),
            whisper_compute_type: setting(values, "voice.whisper_compute_type")?
                .unwrap_or_else(|| "int8".into()),
            compatible: setting(values, "voice.openai_compatible_audio")?.unwrap_or_default(),
        }))
    }

    /// Check readiness, invoking the probe only with Voice and STT enabled.
    pub fn whisper_availability(&self, probe: Option<&dyn Fn() -> bool>) -> WhisperAvailability {
        if !self.enabled {
            WhisperAvailability::VoiceDisabled
        } else if !self.stt_enabled {
            WhisperAvailability::SttDisabled
        } else if probe.is_some_and(|probe| probe()) {
            WhisperAvailability::Available
        } else {
            WhisperAvailability::RuntimeUnavailable
        }
    }
}

/// Resolve the active compatible endpoints against machine-scoped secrets.
/// Call immediately before constructing providers. A changed active revision
/// invalidates the entire binding, including endpoints without credentials.
pub async fn bind_compatible(
    pool: &Pool,
    deployment_token: &str,
    secrets: &SecretStore,
) -> Result<Vec<BoundAudio>, AudioConfigError> {
    bind_compatible_from(
        async || {
            active_state(pool, deployment_token)
                .await
                .map_err(|_| AudioConfigError::Unavailable)
        },
        async |name| {
            secrets
                .secret(name)
                .await
                .map_err(|_| AudioConfigError::CredentialUnavailable)
        },
    )
    .await
}

async fn bind_compatible_from(
    mut read_active: impl AsyncFnMut() -> Result<Option<ActiveState>, AudioConfigError>,
    mut secret: impl AsyncFnMut(&str) -> Result<Option<String>, AudioConfigError>,
) -> Result<Vec<BoundAudio>, AudioConfigError> {
    let active = read_active().await?.ok_or(AudioConfigError::Unavailable)?;
    let Some(config) = AudioConfig::from_active(&active)? else {
        return Ok(Vec::new());
    };
    let mut bound = Vec::with_capacity(config.compatible.len());
    for mut endpoint in config.compatible {
        let api_key = match endpoint.secret_name.take() {
            Some(name) => Some(
                secret(&name)
                    .await?
                    .ok_or(AudioConfigError::CredentialUnavailable)?,
            ),
            None => None,
        };
        bound.push(BoundAudio { endpoint, api_key });
    }
    if read_active()
        .await?
        .is_none_or(|current| current.revision != active.revision)
    {
        return Err(AudioConfigError::RevisionChanged);
    }
    Ok(bound)
}

fn setting<T: DeserializeOwned>(
    values: &Map<String, Value>,
    key: &str,
) -> Result<Option<T>, AudioConfigError> {
    values
        .get(key)
        .map(T::deserialize)
        .transpose()
        .map_err(|_| AudioConfigError::InvalidConfig)
}

fn secret_reference<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    Option::<String>::deserialize(deserializer)?
        .map(|reference| {
            let invalid = || serde::de::Error::custom("invalid Voice audio secret reference");
            let name = reference.strip_prefix("$secret:").ok_or_else(invalid)?;
            if !name.is_ascii() || name.trim() != name {
                return Err(invalid());
            }
            normalize_and_validate_secret_name(name).map_err(|_| invalid())?;
            Ok(name.to_owned())
        })
        .transpose()
}

fn enabled() -> bool {
    true
}

fn default_timeout() -> f64 {
    120.0
}
