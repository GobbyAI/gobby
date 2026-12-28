//! Dormant adapter from active Voice configuration to AI audio status.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use gobby_ai::AiState;
use gobby_ai::llm::status::{
    OpenAiAudioStatus, VoiceAudioStatus, WhisperAudioStatus, WhisperAvailability, llm_status,
};
use gobby_core::bootstrap::{RouteBackend, RunMode};
use gobby_core::family::{Extensions, FamilyContext};
use gobby_core::postgres_pool::Pool;
use gobby_runtime::config::{ActiveState, active_state};
use gobby_voice::VoiceSttProbe;
use gobby_voice::audio_config::{AudioConfig, AudioConfigError, WhisperAvailability as Readiness};
use gobby_voice::stt::{SttEngine, daemon_whisper_engine, whisper_engine};
use serde_json::Value;

/// Bind native Voice readiness and the shared daemon STT engine.
pub fn bind_voice_probe(
    services: &mut Extensions,
    mode: RunMode,
    backend: RouteBackend,
    home: &Path,
    search_path: &[PathBuf],
) {
    if backend == RouteBackend::Native && matches!(mode, RunMode::Hub | RunMode::Standalone) {
        services.insert(VoiceSttProbe::new(home, search_path));
        if let Ok(engine) = daemon_whisper_engine(home, search_path) {
            services.insert(Arc::<dyn SttEngine>::from(engine));
        }
    }
}

/// Project AI status with the Voice readiness service selected in the family context.
pub fn composed_llm_status(
    ctx: &FamilyContext,
    ai: &AiState,
    active: Option<&ActiveState>,
) -> Result<Value, AudioConfigError> {
    let voice = match ctx.extension::<VoiceSttProbe>() {
        Some(probe) => project_voice_audio_status(active, &|| probe.is_available())?,
        None => VoiceAudioStatus::default(),
    };
    Ok(llm_status(ai, &voice))
}

/// Read Voice audio status for the active deployment. The local availability
/// probe is invoked only when Voice and STT are enabled.
pub async fn active_voice_audio_status(
    pool: &Pool,
    deployment_token: &str,
    home: &Path,
    search_path: &[PathBuf],
) -> Result<VoiceAudioStatus, AudioConfigError> {
    let active = active_state(pool, deployment_token)
        .await
        .map_err(|_| AudioConfigError::Unavailable)?;
    let (home, search_path) = (home.to_owned(), search_path.to_owned());
    probed_voice_audio_status(active.as_ref(), move || {
        whisper_engine(&home, &search_path).is_ok_and(|engine| engine.is_available())
    })
    .await
}

/// Project Voice audio status. The probe searches the file system, so it runs off the
/// async executor, and only when Voice and STT are enabled.
pub async fn probed_voice_audio_status(
    active: Option<&ActiveState>,
    probe: impl Fn() -> bool + Send + 'static,
) -> Result<VoiceAudioStatus, AudioConfigError> {
    let lookup = {
        let asked = std::cell::Cell::new(false);
        let status = project_voice_audio_status(active, &|| {
            asked.set(true);
            false
        })?;
        if !asked.get() {
            return Ok(status);
        }
        tokio::task::spawn_blocking(probe)
    };
    let available = lookup.await.map_err(|_| AudioConfigError::Unavailable)?;
    project_voice_audio_status(active, &|| available)
}

fn project_voice_audio_status(
    active: Option<&ActiveState>,
    probe: &dyn Fn() -> bool,
) -> Result<VoiceAudioStatus, AudioConfigError> {
    let Some(active) = active else {
        return Ok(VoiceAudioStatus::default());
    };
    let Some(config) = AudioConfig::from_active(active)? else {
        return Ok(VoiceAudioStatus::default());
    };
    let availability = match config.whisper_availability(Some(probe)) {
        Readiness::VoiceDisabled => WhisperAvailability::VoiceDisabled,
        Readiness::SttDisabled => WhisperAvailability::SttDisabled,
        Readiness::RuntimeUnavailable => WhisperAvailability::RuntimeUnavailable,
        Readiness::Available => WhisperAvailability::Available,
    };
    Ok(VoiceAudioStatus {
        whisper: Some(WhisperAudioStatus {
            model: config.whisper_model,
            device: config.whisper_device,
            compute_type: config.whisper_compute_type,
            availability,
        }),
        openai_compatible: config
            .compatible
            .into_iter()
            .map(|endpoint| OpenAiAudioStatus {
                provider: endpoint.provider,
                url: endpoint.url,
                model: endpoint.model,
                transcription_enabled: endpoint.transcription_enabled,
                translation_enabled: endpoint.translation_enabled,
                timeout_seconds: endpoint.timeout_seconds,
            })
            .collect(),
    })
}
