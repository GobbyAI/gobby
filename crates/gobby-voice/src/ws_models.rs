//! Model preparation and idle retirement for the native Voice WebSocket.

use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use gobby_core::family::ConfigEpoch;
use serde_json::{Map, Value, json};
use tokio::sync::watch;
use tokio::task::{JoinHandle, spawn_blocking};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::engine::shared::{FIRST_RETRY, MAX_RETRY};
use crate::engine::{SpeechEngine, SpeechSettings};
use crate::http::{configured_status, speech_capabilities};
use crate::stt::{SttEngine, WhisperSettings};

type SelectSpeech = dyn Fn(&ConfigEpoch) -> Option<Arc<dyn SpeechEngine>> + Send + Sync;

#[derive(Clone, Copy, Default, Eq, PartialEq)]
enum Phase {
    #[default]
    Idle,
    Loading,
    Ready,
    Error {
        retry_at: Instant,
        next_delay: Duration,
    },
}

impl Phase {
    fn label(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Loading => "loading",
            Self::Ready => "ready",
            Self::Error { .. } => "error",
        }
    }

    fn delay(self) -> Option<Duration> {
        match self {
            Self::Idle => Some(FIRST_RETRY),
            Self::Error {
                retry_at,
                next_delay,
            } if Instant::now() >= retry_at => Some(next_delay),
            _ => None,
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
    stt_settings: Option<(String, bool)>,
    tts_settings: Option<SpeechSettings>,
    stt: Option<ModelJob<Phase>>,
    tts: Option<ModelJob<Phase>>,
    stt_unloading: Option<ModelJob<bool>>,
    tts_unloading: Option<ModelJob<bool>>,
    cancel_tts_unload: CancellationToken,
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
        let stt_settings = stt_settings(&epoch);
        let tts_settings = tts_settings(&epoch);
        let configured_stt = stt_settings.is_some();
        let configured_tts = tts_settings.is_some();
        let (stt, mut tts) = {
            let state = self.state();
            (
                if state.stt_settings == stt_settings {
                    phase(&state.stt)
                } else {
                    Phase::Idle
                },
                if state.tts_settings == tts_settings {
                    phase(&state.tts)
                } else {
                    Phase::Idle
                },
            )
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
        if configured_tts && let Some(engine) = (self.speech)(&epoch) {
            if tts != Phase::Idle && engine.has_ready_snapshot() {
                tts = Phase::Ready;
            }
            if !matches!(tts, Phase::Error { .. }) {
                fields.insert("tts_available".into(), json!(true));
                fields.insert("tts_reason".into(), json!(""));
                if fields.get("tts_provider") == Some(&json!("local")) {
                    fields.insert("tts_capabilities".into(), speech_capabilities(true));
                }
            }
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
        let current_stt = stt_settings(&epoch);
        let current_tts = tts_settings(&epoch);
        let mut state = self.state();
        if state.stt_settings != current_stt {
            state.stt = None;
            state.stt_settings = current_stt.clone();
        }
        if state.tts_settings != current_tts {
            state.tts = None;
            state.tts_settings = current_tts.clone();
        }
        if current_stt.is_some()
            && want_stt.unwrap_or(true)
            && let Some(delay) = phase(&state.stt).delay()
            && let Some(stt) = self.stt.clone()
        {
            let values = Arc::clone(&epoch.active_values);
            state.stt = Some(start_warmup(
                self.config.clone(),
                move |next| stt_settings(next) != current_stt,
                state.stt_unloading.as_ref().map(|job| job.state.clone()),
                delay,
                async move {
                    let probe = Arc::clone(&stt);
                    let ready = spawn_blocking(move || probe.is_available())
                        .await
                        .unwrap_or(false)
                        && stt
                            .warm_model(WhisperSettings::from_values(&values))
                            .await
                            .is_ok();
                    ready.then_some(()).ok_or(None)
                },
            ));
        }
        if current_tts.is_some()
            && want_tts.unwrap_or(true)
            && let Some(delay) = phase(&state.tts).delay()
            && let Some(engine) = (self.speech)(&epoch)
        {
            state.cancel_tts_unload.cancel();
            state.tts = Some(start_warmup(
                self.config.clone(),
                move |next| tts_settings(next) != current_tts,
                state.tts_unloading.as_ref().map(|job| job.state.clone()),
                delay,
                async move {
                    engine
                        .ready()
                        .await
                        .map_err(|_| engine.readiness_retry_at())
                },
            ));
        }
    }

    pub fn unload(&self) {
        let epoch = self.config.borrow().clone();
        let mut state = self.state();
        state.stt = None;
        state.tts = None;
        if let Some(stt) = self.stt.clone() {
            retire(&mut state.stt_unloading, async move {
                let _ = spawn_blocking(move || stt.unload_model()).await;
            });
        }
        if let Some(tts) = (self.speech)(&epoch)
            && (!retirement_active(&state.tts_unloading) || state.cancel_tts_unload.is_cancelled())
        {
            let previous = state.tts_unloading.take();
            let cancel = CancellationToken::new();
            state.cancel_tts_unload = cancel.clone();
            retire(&mut state.tts_unloading, async move {
                // A cancellation can arrive after the owner starts eviction.
                // Keep the previous task alive until its transition settles.
                if let Some(mut previous) = previous {
                    let _ = previous.state.wait_for(|done| *done).await;
                }
                tts.retire_idle_with_cancel(&cancel).await;
            });
        }
    }

    fn state(&self) -> MutexGuard<'_, ModelState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn retire(job: &mut Option<ModelJob<bool>>, unload: impl Future<Output = ()> + Send + 'static) {
    if retirement_active(job) {
        return;
    }
    let (done, state) = watch::channel(false);
    let task = tokio::spawn(async move {
        unload.await;
        done.send_replace(true);
    });
    *job = Some(ModelJob { state, task });
}

fn retirement_active(job: &Option<ModelJob<bool>>) -> bool {
    job.as_ref()
        .is_some_and(|job| !*job.state.borrow() && !job.task.is_finished())
}

fn stt_settings(epoch: &ConfigEpoch) -> Option<(String, bool)> {
    let values = &epoch.active_values;
    let settings = WhisperSettings::from_values(values);
    WhisperSettings::enabled(values).then(|| (settings.model.to_owned(), settings.use_gpu))
}

fn tts_settings(epoch: &ConfigEpoch) -> Option<SpeechSettings> {
    let settings = SpeechSettings::from_epoch(epoch);
    settings.enabled().then_some(settings)
}

fn phase(job: &Option<ModelJob<Phase>>) -> Phase {
    job.as_ref().map_or(Phase::Idle, |job| *job.state.borrow())
}

fn warmup_error(scope: bool, phase: Phase, error: &str) -> &str {
    if scope && matches!(phase, Phase::Error { .. }) {
        error
    } else {
        ""
    }
}

fn start_warmup(
    mut config: watch::Receiver<ConfigEpoch>,
    mut changed: impl FnMut(&ConfigEpoch) -> bool + Send + 'static,
    after_unload: Option<watch::Receiver<bool>>,
    delay: Duration,
    warmup: impl Future<Output = Result<(), Option<Instant>>> + Send + 'static,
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
            _ = config.wait_for(&mut changed) => { phase.send_replace(Phase::Idle); },
            ready = warmup => {
                phase.send_replace(match ready {
                    Ok(()) => Phase::Ready,
                    Err(retry_at) => Phase::Error {
                        retry_at: retry_at.unwrap_or_else(|| Instant::now() + delay),
                        next_delay: (delay * 2).min(MAX_RETRY),
                    },
                });
            }
        }
    });
    ModelJob { state, task }
}

#[cfg(test)]
mod tests;
