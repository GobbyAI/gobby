//! Model preparation and idle retirement for the native Voice WebSocket.

use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use gobby_core::family::ConfigEpoch;
use serde_json::{Map, Value, json};
use tokio::sync::watch;
use tokio::task::{JoinHandle, spawn_blocking};

use crate::engine::SpeechEngine;
use crate::http::{configured_status, speech_capabilities};
use crate::stt::{SttEngine, WhisperSettings};

type SelectSpeech = dyn Fn(&ConfigEpoch) -> Option<Arc<dyn SpeechEngine>> + Send + Sync;

#[derive(Clone, Copy, Default, Eq, PartialEq)]
enum Phase {
    #[default]
    Idle,
    Loading,
    Ready,
    Error,
}

impl Phase {
    fn label(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Loading => "loading",
            Self::Ready => "ready",
            Self::Error => "error",
        }
    }
}

struct ModelJob<T> {
    state: watch::Receiver<T>,
    task: JoinHandle<()>,
}

impl<T> Drop for ModelJob<T> {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[derive(Default)]
struct ModelState {
    epoch: Option<ConfigEpoch>,
    stt: Option<ModelJob<Phase>>,
    tts: Option<ModelJob<Phase>>,
    unloading: Option<ModelJob<bool>>,
}

/// Controls model preparation without giving an individual socket ownership of
/// an engine shared with HTTP, terminals and communications.
pub struct VoiceModelRuntime {
    config: watch::Receiver<ConfigEpoch>,
    stt: Option<Arc<dyn SttEngine>>,
    speech: Box<SelectSpeech>,
    state: Mutex<ModelState>,
}

impl VoiceModelRuntime {
    pub fn new(
        config: watch::Receiver<ConfigEpoch>,
        stt: Option<Arc<dyn SttEngine>>,
        speech: impl Fn(&ConfigEpoch) -> Option<Arc<dyn SpeechEngine>> + Send + Sync + 'static,
    ) -> Self {
        Self {
            config,
            stt,
            speech: Box::new(speech),
            state: Mutex::default(),
        }
    }

    pub fn status(&self, want_stt: Option<bool>, want_tts: Option<bool>) -> Map<String, Value> {
        let epoch = self.config.borrow().clone();
        let values = &epoch.active_values;
        if !values.contains_key("voice.enabled") {
            return Map::from_iter([
                ("enabled".into(), json!(false)),
                ("stt_available".into(), json!(false)),
                ("reason".into(), json!("Voice config not found")),
                ("voice_ready".into(), json!(false)),
                ("voice_loading".into(), json!(false)),
                ("stt_warmup_status".into(), json!("idle")),
                ("tts_warmup_status".into(), json!("idle")),
                ("stt_warmup_error".into(), json!("")),
                ("tts_warmup_error".into(), json!("")),
            ]);
        }
        let Value::Object(mut fields) = configured_status(None, values) else {
            return Map::new();
        };
        let (configured_stt, configured_tts) = configured_models(values);
        let (mut stt, mut tts) = {
            let state = self.state();
            if state.epoch.as_ref() == Some(&epoch) {
                (phase(&state.stt), phase(&state.tts))
            } else {
                (Phase::Idle, Phase::Idle)
            }
        };
        if configured_stt
            && self
                .stt
                .as_ref()
                .is_some_and(|engine| engine.is_available())
        {
            fields.insert("stt_available".into(), json!(true));
            fields.insert("stt_reason".into(), json!(""));
        }
        if configured_tts && (self.speech)(&epoch).is_some() && tts != Phase::Error {
            fields.insert("tts_available".into(), json!(true));
            fields.insert("tts_reason".into(), json!(""));
            if fields.get("tts_provider") == Some(&json!("local")) {
                fields.insert("tts_capabilities".into(), speech_capabilities(true));
            }
        }
        if !configured_stt {
            stt = Phase::Idle;
        }
        if !configured_tts {
            tts = Phase::Idle;
        }
        let scope_stt = configured_stt && want_stt.unwrap_or(true);
        let scope_tts = configured_tts && want_tts.unwrap_or(true);
        fields.remove("transcription_enabled");
        fields.remove("translation_enabled");
        fields.extend([
            ("stt_warmup_status".into(), json!(stt.label())),
            ("tts_warmup_status".into(), json!(tts.label())),
            (
                "stt_warmup_error".into(),
                json!(warmup_error(scope_stt, stt, "Speech-to-text warmup failed")),
            ),
            (
                "tts_warmup_error".into(),
                json!(warmup_error(scope_tts, tts, "Text-to-speech warmup failed")),
            ),
            (
                "voice_ready".into(),
                json!(
                    (scope_stt || scope_tts)
                        && (!scope_stt || stt == Phase::Ready)
                        && (!scope_tts || tts == Phase::Ready)
                ),
            ),
            (
                "voice_loading".into(),
                json!((scope_stt && stt == Phase::Loading) || (scope_tts && tts == Phase::Loading)),
            ),
        ]);
        fields
    }

    pub fn prepare(&self, want_stt: Option<bool>, want_tts: Option<bool>) {
        let epoch = self.config.borrow().clone();
        let (configured_stt, configured_tts) = configured_models(&epoch.active_values);
        let mut state = self.state();
        if state.epoch.as_ref() != Some(&epoch) {
            state.stt = None;
            state.tts = None;
            state.epoch = Some(epoch.clone());
        }
        let after_unload = state.unloading.as_ref().map(|job| job.state.clone());
        if configured_stt
            && want_stt.unwrap_or(true)
            && needs_warmup(&state.stt)
            && let Some(stt) = self.stt.clone()
        {
            let values = Arc::clone(&epoch.active_values);
            state.stt = Some(start_warmup(
                self.config.clone(),
                epoch.clone(),
                after_unload.clone(),
                async move {
                    let probe = Arc::clone(&stt);
                    spawn_blocking(move || probe.is_available())
                        .await
                        .unwrap_or(false)
                        && stt
                            .warm_model(WhisperSettings::from_values(&values))
                            .await
                            .is_ok()
                },
            ));
        }
        if configured_tts
            && want_tts.unwrap_or(true)
            && needs_warmup(&state.tts)
            && let Some(engine) = (self.speech)(&epoch)
        {
            state.tts = Some(start_warmup(
                self.config.clone(),
                epoch,
                after_unload,
                async move { engine.ready().await.is_ok() },
            ));
        }
    }

    pub fn unload(&self) {
        let epoch = self.config.borrow().clone();
        let mut state = self.state();
        state.stt = None;
        state.tts = None;
        if state
            .unloading
            .as_ref()
            .is_some_and(|job| !job.task.is_finished())
        {
            return;
        }
        let stt = self.stt.clone();
        let tts = (self.speech)(&epoch);
        let (done, finished) = watch::channel(false);
        let task = tokio::spawn(async move {
            if let Some(stt) = stt {
                let _ = spawn_blocking(move || stt.unload_model()).await;
            }
            if let Some(tts) = tts {
                tts.unload().await;
            }
            done.send_replace(true);
        });
        state.unloading = Some(ModelJob {
            state: finished,
            task,
        });
    }

    fn state(&self) -> MutexGuard<'_, ModelState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn configured_models(values: &Map<String, Value>) -> (bool, bool) {
    let enabled = values
        .get("voice.enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let stt = enabled
        && values
            .get("voice.stt_enabled")
            .and_then(Value::as_bool)
            .unwrap_or(true);
    let tts = enabled
        && values
            .get("voice.tts_enabled")
            .and_then(Value::as_bool)
            .unwrap_or(true);
    (stt, tts)
}

fn phase(job: &Option<ModelJob<Phase>>) -> Phase {
    job.as_ref().map_or(Phase::Idle, |job| *job.state.borrow())
}

fn needs_warmup(job: &Option<ModelJob<Phase>>) -> bool {
    matches!(phase(job), Phase::Idle | Phase::Error)
}

fn warmup_error(scope: bool, phase: Phase, error: &str) -> &str {
    if scope && phase == Phase::Error {
        error
    } else {
        ""
    }
}

fn start_warmup(
    mut config: watch::Receiver<ConfigEpoch>,
    epoch: ConfigEpoch,
    after_unload: Option<watch::Receiver<bool>>,
    warmup: impl Future<Output = bool> + Send + 'static,
) -> ModelJob<Phase> {
    let (phase, state) = watch::channel(Phase::Loading);
    let task = tokio::spawn(async move {
        let warmup = async move {
            if let Some(mut finished) = after_unload {
                let _ = finished.wait_for(|done| *done).await;
            }
            warmup.await
        };
        tokio::select! {
            biased;
            _ = config.wait_for(|current| current != &epoch) => {},
            ready = warmup => {
                phase.send_replace(if ready { Phase::Ready } else { Phase::Error });
            }
        }
    });
    ModelJob { state, task }
}

#[cfg(test)]
mod tests;
