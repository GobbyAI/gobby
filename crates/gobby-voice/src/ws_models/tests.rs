use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use gobby_core::route_family::BoxFut;
use serde_json::json;

use super::*;
use crate::VoiceService;
use crate::engine::{EngineError, SpeechStream};
use crate::stt::{SttError, TranscribeRequest, Transcription, WhisperSettings};

#[derive(Default)]
struct Probe {
    warmed: AtomicUsize,
    unloaded: AtomicUsize,
    synthesized: AtomicUsize,
}

impl SttEngine for Probe {
    fn is_available(&self) -> bool {
        true
    }

    fn warm_model<'a>(&'a self, settings: WhisperSettings<'a>) -> BoxFut<'a, Result<(), SttError>> {
        Box::pin(async move {
            assert_eq!(settings.model, "base");
            self.warmed.fetch_add(1, Ordering::SeqCst);
            Ok(())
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
            Ok(())
        })
    }

    fn synthesize<'a>(&'a self, _text: &'a str) -> BoxFut<'a, Result<SpeechStream, EngineError>> {
        Box::pin(async move {
            self.synthesized.fetch_add(1, Ordering::SeqCst);
            let stream: SpeechStream = Box::pin(futures_util::stream::empty());
            Ok(stream)
        })
    }

    fn unload(&self) -> BoxFut<'_, ()> {
        Box::pin(async move {
            self.unloaded.fetch_add(1, Ordering::SeqCst);
        })
    }
}

async fn until(predicate: impl Fn() -> bool) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while !predicate() {
            tokio::task::yield_now().await;
        }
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
