use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use gobby_core::route_family::BoxFut;
use serde_json::json;

use super::*;
use crate::VoiceService;
use crate::engine::shared::SharedSpeech;
use crate::engine::{EngineError, SpeechStream};
use crate::stt::{SttError, TranscribeRequest, Transcription, WhisperSettings};

#[derive(Default)]
struct Probe {
    warmed: AtomicUsize,
    unloaded: AtomicUsize,
    synthesized: AtomicUsize,
    fails: AtomicBool,
    hold_stream: AtomicBool,
}

impl SttEngine for Probe {
    fn is_available(&self) -> bool {
        true
    }

    fn warm_model<'a>(&'a self, settings: WhisperSettings<'a>) -> BoxFut<'a, Result<(), SttError>> {
        Box::pin(async move {
            assert_eq!(settings.model, "base");
            self.warmed.fetch_add(1, Ordering::SeqCst);
            if self.fails.load(Ordering::SeqCst) {
                Err(SttError::Unavailable)
            } else {
                Ok(())
            }
        })
    }

    fn unload_model(&self) {
        self.unloaded.fetch_add(1, Ordering::SeqCst);
    }

    fn transcribe<'a>(
        &'a self,
        _request: TranscribeRequest<'a>,
    ) -> BoxFut<'a, Result<Transcription, SttError>> {
        Box::pin(async { Err(SttError::Unavailable) })
    }
}

impl SpeechEngine for Probe {
    fn ready(&self) -> BoxFut<'_, Result<(), EngineError>> {
        Box::pin(async move {
            self.warmed.fetch_add(1, Ordering::SeqCst);
            if self.fails.load(Ordering::SeqCst) {
                Err(EngineError::Unavailable)
            } else {
                Ok(())
            }
        })
    }

    fn synthesize<'a>(&'a self, _text: &'a str) -> BoxFut<'a, Result<SpeechStream, EngineError>> {
        Box::pin(async move {
            self.synthesized.fetch_add(1, Ordering::SeqCst);
            let stream: SpeechStream = if self.hold_stream.load(Ordering::SeqCst) {
                Box::pin(futures_util::stream::pending())
            } else {
                Box::pin(futures_util::stream::empty())
            };
            Ok(stream)
        })
    }

    fn unload(&self) -> BoxFut<'_, ()> {
        Box::pin(async move {
            self.unloaded.fetch_add(1, Ordering::SeqCst);
        })
    }
}

fn config() -> ConfigEpoch {
    ConfigEpoch {
        revision: 1,
        active_values: Arc::new(Map::from_iter([
            ("voice.enabled".into(), json!(true)),
            ("voice.stt_enabled".into(), json!(true)),
            ("voice.tts_enabled".into(), json!(true)),
        ])),
    }
}

#[tokio::test(start_paused = true)]
async fn failed_models_retry_independently_only_after_backoff() {
    let (_publisher, config) = watch::channel(config());
    let stt = Arc::new(Probe::default());
    let tts = Arc::new(Probe::default());
    stt.fails.store(true, Ordering::SeqCst);
    tts.fails.store(true, Ordering::SeqCst);
    let selected = Arc::clone(&tts);
    let models = VoiceModelRuntime::new(config, Some(stt.clone()), move |_| Some(selected.clone()));
    models.prepare(Some(true), Some(false));
    until(|| models.status(None, None)["stt_warmup_status"] == "error").await;
    tokio::time::advance(Duration::from_secs(30)).await;
    models.prepare(None, None);
    assert_eq!(models.status(None, None)["stt_warmup_status"], "error");
    until(|| models.status(None, None)["tts_warmup_status"] == "error").await;
    assert_eq!(stt.warmed.load(Ordering::SeqCst), 1);
    assert_eq!(tts.warmed.load(Ordering::SeqCst), 1);
    tokio::time::advance(Duration::from_secs(30)).await;
    models.prepare(None, None);
    until(|| stt.warmed.load(Ordering::SeqCst) == 2).await;
    assert_eq!(tts.warmed.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn unrelated_config_keeps_both_ready_models_and_stt_change_keeps_tts() {
    let (publisher, config) = watch::channel(config());
    let stt = Arc::new(Probe::default());
    let tts = Arc::new(Probe::default());
    let selected = Arc::clone(&tts);
    let models = VoiceModelRuntime::new(config, Some(stt), move |_| Some(selected.clone()));
    models.prepare(None, None);
    until(|| models.status(None, None)["voice_ready"] == true).await;
    publisher.send_modify(|epoch| {
        epoch.revision += 1;
        Arc::make_mut(&mut epoch.active_values).insert("unrelated.enabled".into(), json!(true));
    });
    assert_eq!(models.status(None, None)["voice_ready"], true);
    publisher.send_modify(|epoch| {
        epoch.revision += 1;
        Arc::make_mut(&mut epoch.active_values).insert("voice.whisper_device".into(), json!("cpu"));
    });
    let status = models.status(None, None);
    assert_eq!(status["stt_warmup_status"], "idle");
    assert_eq!(status["tts_warmup_status"], "ready");
}

#[tokio::test]
async fn last_web_release_waits_for_an_active_shared_stream_and_rewarms() {
    let (_publisher, config) = watch::channel(config());
    let stt = Arc::new(Probe::default());
    let tts = Arc::new(Probe::default());
    tts.hold_stream.store(true, Ordering::SeqCst);
    let engine = Arc::new(SharedSpeech::new(tts.clone()));
    let terminal = VoiceService::new(None, Some(engine.clone()));
    let reply = terminal
        .synthesize_stream("Active terminal reply")
        .await
        .expect("stream");
    {
        let mut retirement = std::pin::pin!(engine.retire_idle());
        assert!(futures_util::poll!(&mut retirement).is_pending());
        let concurrent = terminal.synthesize_stream("Concurrent non-web reply");
        tokio::pin!(concurrent);
        assert!(matches!(
            futures_util::poll!(&mut concurrent),
            std::task::Poll::Ready(Ok(_))
        ));
    }
    let engine: Arc<dyn SpeechEngine> = engine.clone();
    let models = VoiceModelRuntime::new(config, Some(stt.clone()), move |_| Some(engine.clone()));
    models.unload();
    until(|| stt.unloaded.load(Ordering::SeqCst) == 1).await;
    tokio::task::yield_now().await;
    assert_eq!(tts.unloaded.load(Ordering::SeqCst), 0);
    models.prepare(Some(true), Some(false));
    until(|| models.status(Some(true), Some(false))["voice_ready"] == true).await;
    drop(reply);
    until(|| tts.unloaded.load(Ordering::SeqCst) == 1).await;
    tts.hold_stream.store(false, Ordering::SeqCst);
    models.prepare(Some(false), Some(true));
    until(|| models.status(Some(false), Some(true))["voice_ready"] == true).await;
    drop(
        terminal
            .synthesize_stream("Later terminal reply")
            .await
            .expect("stream after rewarm"),
    );
}

#[tokio::test]
async fn forced_engine_replacement_closes_the_old_handle_during_retirement() {
    let probe = Arc::new(Probe::default());
    probe.hold_stream.store(true, Ordering::SeqCst);
    let engine = SharedSpeech::new(probe.clone());
    let reply = engine.synthesize("Existing reply").await.expect("stream");
    let mut retirement = std::pin::pin!(engine.retire_idle());
    assert!(futures_util::poll!(&mut retirement).is_pending());
    engine.unload().await;
    assert_eq!(probe.unloaded.load(Ordering::SeqCst), 1);
    let mut ready = std::pin::pin!(engine.ready());
    assert!(matches!(
        futures_util::poll!(&mut ready),
        std::task::Poll::Ready(Err(EngineError::Unavailable))
    ));
    let mut stale = std::pin::pin!(engine.synthesize("Stale handle"));
    assert!(matches!(
        futures_util::poll!(&mut stale),
        std::task::Poll::Ready(Err(EngineError::Unavailable))
    ));
    drop(reply);
    retirement.await;
    assert_eq!(probe.unloaded.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn websocket_prepare_shares_the_selected_engines_readiness_backoff() {
    let (_publisher, config) = watch::channel(config());
    let tts = Arc::new(Probe::default());
    tts.fails.store(true, Ordering::SeqCst);
    let engine: Arc<dyn SpeechEngine> = Arc::new(SharedSpeech::new(tts.clone()));
    assert_eq!(engine.ready().await, Err(EngineError::Unavailable));
    let models = VoiceModelRuntime::new(config, None, move |_| Some(engine.clone()));
    tokio::time::advance(Duration::from_secs(30)).await;
    models.prepare(Some(false), Some(true));
    until(|| models.status(Some(false), Some(true))["tts_warmup_status"] == "error").await;
    assert_eq!(tts.warmed.load(Ordering::SeqCst), 1);
    tokio::time::advance(Duration::from_secs(30)).await;
    tts.fails.store(false, Ordering::SeqCst);
    models.prepare(Some(false), Some(true));
    until(|| models.status(Some(false), Some(true))["voice_ready"] == true).await;
    assert_eq!(tts.warmed.load(Ordering::SeqCst), 2);
}

#[tokio::test(start_paused = true)]
async fn websocket_status_observes_recovery_by_the_selected_engine_owner() {
    let (_publisher, config) = watch::channel(config());
    let tts = Arc::new(Probe::default());
    tts.fails.store(true, Ordering::SeqCst);
    let engine: Arc<dyn SpeechEngine> = Arc::new(SharedSpeech::new(tts.clone()));
    let selected = engine.clone();
    let models = VoiceModelRuntime::new(config, None, move |_| Some(selected.clone()));
    models.prepare(Some(false), Some(true));
    until(|| models.status(Some(false), Some(true))["tts_warmup_status"] == "error").await;
    tokio::time::advance(Duration::from_secs(60)).await;
    tts.fails.store(false, Ordering::SeqCst);
    engine.ready().await.expect("readiness recovered at owner");
    let snapshot = models.status(Some(false), Some(true));
    assert_eq!(snapshot["voice_ready"], true);
    assert_eq!(snapshot["tts_warmup_status"], "ready");
    assert_eq!(snapshot["tts_warmup_error"], "");
}

#[tokio::test]
async fn returning_web_prepare_cancels_pending_tts_retirement() {
    let (_publisher, config) = watch::channel(config());
    let stt = Arc::new(Probe::default());
    let tts = Arc::new(Probe::default());
    tts.hold_stream.store(true, Ordering::SeqCst);
    let engine: Arc<dyn SpeechEngine> = Arc::new(SharedSpeech::new(tts.clone()));
    let reply = engine
        .synthesize("Active non-web reply")
        .await
        .expect("stream");
    let models = VoiceModelRuntime::new(config, Some(stt.clone()), move |_| Some(engine.clone()));
    models.unload();
    until(|| stt.unloaded.load(Ordering::SeqCst) == 1).await;
    let mut old_retirement = models
        .state()
        .tts_unloading
        .as_ref()
        .expect("pending TTS retirement")
        .state
        .clone();
    models.prepare(Some(false), Some(true));
    until(|| models.status(Some(false), Some(true))["voice_ready"] == true).await;
    assert_eq!(tts.unloaded.load(Ordering::SeqCst), 0);
    drop(reply);
    old_retirement
        .wait_for(|done| *done)
        .await
        .expect("old retirement resolved");
    assert_eq!(tts.unloaded.load(Ordering::SeqCst), 0);
    models.unload();
    until(|| tts.unloaded.load(Ordering::SeqCst) == 1).await;
}

#[tokio::test]
async fn a_second_idle_release_is_kept_when_a_cancelled_retirement_has_not_settled() {
    let (_publisher, config) = watch::channel(config());
    let tts = Arc::new(Probe::default());
    tts.hold_stream.store(true, Ordering::SeqCst);
    let engine: Arc<dyn SpeechEngine> = Arc::new(SharedSpeech::new(tts.clone()));
    let reply = engine
        .synthesize("Active external reply")
        .await
        .expect("stream");
    let models = VoiceModelRuntime::new(config, None, move |_| Some(engine.clone()));
    models.unload();
    models.prepare(Some(false), Some(true));
    // No yield occurs between returning demand and the next release.
    models.unload();
    assert_eq!(tts.unloaded.load(Ordering::SeqCst), 0);
    drop(reply);
    let mut removal = models
        .state()
        .tts_unloading
        .as_ref()
        .expect("latest release")
        .state
        .clone();
    tokio::time::timeout(Duration::from_secs(2), removal.wait_for(|done| *done))
        .await
        .expect("release completed")
        .expect("release outcome");
    assert_eq!(tts.unloaded.load(Ordering::SeqCst), 1);
}

async fn until(predicate: impl Fn() -> bool) {
    tokio::time::timeout(Duration::from_secs(2), async {
        // A paused clock may not advance while a task keeps yielding.
        for _ in 0..100_000 {
            if predicate() {
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("scripted model state changed before the poll limit");
    })
    .await
    .expect("scripted model state changed");
}

#[tokio::test]
async fn warmup_is_scoped_and_deduplicated_and_idle_models_can_be_used_again() {
    let (_publisher, config) = watch::channel(ConfigEpoch {
        revision: 1,
        active_values: Arc::new(Map::from_iter([
            ("voice.enabled".into(), json!(true)),
            ("voice.stt_enabled".into(), json!(true)),
            ("voice.tts_enabled".into(), json!(true)),
            ("voice.whisper_model_size".into(), json!("base")),
        ])),
    });
    let stt = Arc::new(Probe::default());
    let speech = Arc::new(Probe::default());
    let engine: Arc<dyn SpeechEngine> = speech.clone();
    let terminal = VoiceService::new(None, Some(Arc::clone(&engine)));
    let telegram = VoiceService::new(None, Some(Arc::clone(&engine)));
    let models = VoiceModelRuntime::new(config, Some(stt.clone()), move |_| {
        Some(Arc::clone(&engine))
    });

    assert_eq!(models.status(Some(true), Some(false))["voice_ready"], false);
    models.prepare(Some(true), Some(false));
    models.prepare(Some(true), Some(false));
    until(|| models.status(Some(true), Some(false))["voice_ready"] == true).await;
    assert_eq!(stt.warmed.load(Ordering::SeqCst), 1);
    assert_eq!(speech.warmed.load(Ordering::SeqCst), 0);
    assert_eq!(models.status(None, None)["voice_ready"], false);

    models.prepare(Some(false), Some(true));
    models.prepare(Some(false), Some(true));
    until(|| models.status(None, None)["voice_ready"] == true).await;
    assert_eq!(speech.warmed.load(Ordering::SeqCst), 1);

    models.unload();
    until(|| {
        stt.unloaded.load(Ordering::SeqCst) == 1 && speech.unloaded.load(Ordering::SeqCst) == 1
    })
    .await;
    assert_eq!(models.status(None, None)["voice_ready"], false);
    drop(
        terminal
            .synthesize_stream("Terminal reply")
            .await
            .expect("terminal"),
    );
    drop(
        telegram
            .synthesize_stream("Telegram reply")
            .await
            .expect("Telegram"),
    );
    assert_eq!(speech.synthesized.load(Ordering::SeqCst), 2);
    models.prepare(None, None);
    until(|| models.status(None, None)["voice_ready"] == true).await;
    assert_eq!(stt.warmed.load(Ordering::SeqCst), 2);
    assert_eq!(speech.warmed.load(Ordering::SeqCst), 2);
}
