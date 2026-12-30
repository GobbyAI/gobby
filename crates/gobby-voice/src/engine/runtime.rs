use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use gobby_core::family::ConfigEpoch;
use serde_json::{Map, Value};
use tokio::sync::{oneshot, watch};
use tokio::time::sleep;

use super::{EngineError, LocalSpeechPaths, SpeechEngine, shared::SharedSpeech};
use crate::crane::{CraneSettings, expand_home};

#[cfg(all(test, unix))]
mod tests;

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct SpeechSettings {
    enabled: bool,
    tts_enabled: bool,
    pub(crate) provider: String,
    crane: CraneSettings,
}

impl SpeechSettings {
    pub(crate) fn enabled(&self) -> bool {
        self.enabled && self.tts_enabled
    }

    pub(crate) fn read(values: &Map<String, Value>, enabled: bool, tts_enabled: bool) -> Self {
        let read = |key| values.get(key).and_then(Value::as_str);
        let provider = read("voice.tts_provider").unwrap_or("crane");
        let url = if provider == "crane" {
            read("voice.tts_crane_url").unwrap_or("http://127.0.0.1:8080")
        } else {
            ""
        };
        Self {
            enabled,
            tts_enabled,
            provider: provider.to_owned(),
            crane: CraneSettings::new(
                url,
                PathBuf::from(
                    read("voice.tts_reference_audio").unwrap_or("~/.gobby/voice/reference.wav"),
                ),
                read("voice.tts_reference_text").unwrap_or_default(),
            ),
        }
    }

    pub(crate) fn from_epoch(epoch: &ConfigEpoch) -> Self {
        let values = &epoch.active_values;
        let switch = |key, default| values.get(key).and_then(Value::as_bool).unwrap_or(default);
        Self::read(
            values,
            switch("voice.enabled", false),
            switch("voice.tts_enabled", true),
        )
    }

    pub(crate) fn refusal(&self, paths: Option<&LocalSpeechPaths>) -> Option<String> {
        if !self.enabled {
            return Some("Voice not enabled in config".into());
        }
        if !self.tts_enabled {
            return Some("TTS disabled in config".into());
        }
        match self.provider.as_str() {
            "crane" if self.crane.reference_text.trim().is_empty() => {
                Some("Crane requires a nonempty reference transcript".into())
            }
            "local" if paths.is_none_or(|paths| !paths.provisioned()) => {
                Some(EngineError::LocalUnprovisioned.to_string())
            }
            "local" if self.crane.reference_text.trim().is_empty() => {
                Some("Local speech requires a nonempty reference transcript".into())
            }
            "crane" | "local" => None,
            provider => Some(format!("Unknown TTS provider: {provider}")),
        }
    }
}

#[derive(Clone)]
pub(crate) enum SpeechStatus {
    Downloadable,
    Refused(String),
    Warming,
    Ready,
    Failed(String),
}

struct Selected {
    settings: SpeechSettings,
    engine: Option<Arc<dyn SpeechEngine>>,
    status: SpeechStatus,
}

const FIRST_RETRY: Duration = Duration::from_secs(60);
const MAX_RETRY: Duration = Duration::from_secs(600);

struct RetryDelay(Duration);

impl RetryDelay {
    fn new() -> Self {
        Self(FIRST_RETRY)
    }

    fn after_failure(&mut self) -> Duration {
        let delay = self.0;
        self.0 = (delay * 2).min(MAX_RETRY);
        delay
    }

    fn reset(&mut self) {
        *self = Self::new();
    }
}

/// The daemon's native TTS selection and warmup for its active configuration.
pub struct SpeechRuntime {
    paths: LocalSpeechPaths,
    current: RwLock<Option<Selected>>,
    #[cfg(test)]
    pub(super) completed_warmups: std::sync::atomic::AtomicUsize,
}

impl SpeechRuntime {
    /// Accepts only the daemon's managed paths.
    pub fn new(paths: LocalSpeechPaths) -> Self {
        Self {
            paths,
            current: RwLock::default(),
            #[cfg(test)]
            completed_warmups: Default::default(),
        }
    }

    /// Returns the engine selected for the supplied active config epoch.
    pub fn engine(&self, epoch: &ConfigEpoch) -> Option<Arc<dyn SpeechEngine>> {
        let settings = SpeechSettings::from_epoch(epoch);
        let current = self.current.read().ok()?;
        let selected = current
            .as_ref()
            .filter(|active| active.settings == settings)?;
        selected.engine.clone()
    }

    pub(crate) fn status(&self, settings: &SpeechSettings) -> Option<SpeechStatus> {
        let current = self.current.read().ok()?;
        let selected = current
            .as_ref()
            .filter(|active| &active.settings == settings)?;
        if matches!(selected.status, SpeechStatus::Downloadable)
            && selected
                .engine
                .as_ref()
                .is_some_and(|engine| engine.started_on_demand())
        {
            return Some(SpeechStatus::Ready);
        }
        Some(selected.status.clone())
    }

    /// Warms the chosen engine, follows TTS configuration changes and unloads on exit.
    pub async fn run(
        &self,
        mut config: watch::Receiver<ConfigEpoch>,
        mut shutdown: oneshot::Receiver<()>,
    ) {
        let mut backoff = RetryDelay::new();
        loop {
            let epoch = config.borrow_and_update().clone();
            let settings = SpeechSettings::from_epoch(&epoch);
            let (engine, mut retry) = if let Some(engine) = self.engine(&epoch) {
                (Some(engine), false)
            } else {
                let selected = self.select(settings.clone());
                let engine = selected.engine.clone();
                let retry = matches!(
                    &selected.status,
                    SpeechStatus::Refused(reason) if reason == &EngineError::LocalUnprovisioned.to_string()
                );
                self.replace(Some(selected)).await;
                (engine, retry)
            };
            if let Some(engine) = engine {
                let ready = tokio::select! {
                    biased;
                    _ = &mut shutdown => break,
                    changed = config.wait_for(|current| SpeechSettings::from_epoch(current) != settings) => {
                        if changed.is_err() {
                            break;
                        }
                        backoff.reset();
                        continue;
                    }
                    ready = engine.ready() => ready,
                };
                retry = ready.is_err();
                if let Ok(mut current) = self.current.write()
                    && let Some(selected) = current.as_mut()
                {
                    selected.status = match ready {
                        Ok(()) => SpeechStatus::Ready,
                        Err(EngineError::LocalModelPending) => SpeechStatus::Downloadable,
                        Err(EngineError::InvalidReference)
                            if selected.settings.provider == "crane" =>
                        {
                            SpeechStatus::Failed(
                                "Crane requires a readable, nonempty WAV reference".into(),
                            )
                        }
                        Err(error) => SpeechStatus::Failed(error.to_string()),
                    };
                }
                #[cfg(test)]
                self.completed_warmups
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            if retry {
                tokio::select! {
                    biased;
                    _ = &mut shutdown => break,
                    changed = config.wait_for(|current| SpeechSettings::from_epoch(current) != settings) => {
                        if changed.is_err() { break; }
                        backoff.reset();
                    }
                    _ = sleep(backoff.after_failure()) => {}
                }
            } else {
                backoff.reset();
                tokio::select! {
                    _ = &mut shutdown => break,
                    changed = config.wait_for(|current| SpeechSettings::from_epoch(current) != settings) => {
                        if changed.is_err() { break; }
                    }
                }
            }
        }
        self.replace(None).await;
    }

    fn select(&self, settings: SpeechSettings) -> Selected {
        let mut selected = Selected {
            settings,
            engine: None,
            status: SpeechStatus::Warming,
        };
        if let Some(reason) = selected.settings.refusal(Some(&self.paths)) {
            selected.status = SpeechStatus::Refused(reason);
            return selected;
        }
        let mut crane = selected.settings.crane.clone();
        if selected.settings.provider == "local" {
            crane.reference_audio = expand_home(&crane.reference_audio)
                .and_then(|path| std::path::absolute(path).ok())
                .unwrap_or(crane.reference_audio);
        }
        match self.paths.select(&selected.settings.provider, crane) {
            Ok(engine) => selected.engine = Some(Arc::new(SharedSpeech::new(engine.into()))),
            Err(error) => selected.status = SpeechStatus::Refused(error.to_string()),
        }
        selected
    }

    async fn replace(&self, selected: Option<Selected>) {
        let former = self
            .current
            .write()
            .ok()
            .and_then(|mut current| current.take());
        if let Some(engine) = former.and_then(|selected| selected.engine) {
            engine.unload().await;
        }
        if let Ok(mut current) = self.current.write() {
            *current = selected;
        }
    }
}
