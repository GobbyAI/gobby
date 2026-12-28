use std::time::Duration;

use futures_util::{StreamExt as _, stream};
use gobby_core::family::websocket::WsConnectionId;
use gobby_core::family::{ConfigEpoch, ContextParts, config_channel};
use gobby_core::route_family::BoxFut;
use gobby_voice::attached::AttachedSpeech;
use gobby_voice::engine::{EngineError, SpeechEngine, SpeechStream};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tokio::time::timeout;

use super::*;
use crate::front_door::routes::FAMILIES;
use crate::voice_speech::attached_speech;
use crate::websocket::broker::BroadcastBroker;

fn installed(backend: Option<RouteBackend>) -> Extensions {
    let mut extensions = Extensions::new();
    extensions.insert(BroadcastBroker::default());
    let routes = backend
        .map(|backend| ("voice".to_owned(), backend))
        .into_iter()
        .collect();
    install_for_native(&mut extensions, FAMILIES, &routes, Path::new("unused-home"))
        .expect("speech installation");
    extensions
}

#[test]
fn only_a_native_voice_route_installs_speech() {
    for backend in [None, Some(RouteBackend::Proxy), Some(RouteBackend::Compare)] {
        let extensions = installed(backend);
        assert!(extensions.get::<SpeechRuntime>().is_none(), "{backend:?}");
        assert!(extensions.get::<AttachedSpeech>().is_none(), "{backend:?}");
    }
    let native = installed(Some(RouteBackend::Native));
    assert!(native.get::<SpeechRuntime>().is_some());
    assert!(
        native.get::<AttachedSpeech>().is_some(),
        "native Voice shares one speech object"
    );
}

/// Records each text it is given and answers without audio.
struct RecordingEngine(UnboundedSender<String>);

impl SpeechEngine for RecordingEngine {
    fn ready(&self) -> BoxFut<'_, Result<(), EngineError>> {
        Box::pin(async { Ok(()) })
    }

    fn synthesize<'a>(&'a self, text: &'a str) -> BoxFut<'a, Result<SpeechStream, EngineError>> {
        self.0.send(text.to_owned()).expect("the test reads texts");
        Box::pin(async { Ok(stream::empty().boxed()) })
    }

    fn unload(&self) -> BoxFut<'_, ()> {
        Box::pin(async {})
    }
}

#[tokio::test]
async fn replies_reach_the_engine_in_chunks_of_the_configured_length() {
    let mut epoch = ConfigEpoch::unpublished();
    assert_eq!(max_chunk_chars(&epoch), 180);
    epoch.active_values = Arc::new(
        [("voice.tts_clause_max_chars".to_owned(), Value::from(80))]
            .into_iter()
            .collect(),
    );

    let (spoken, mut texts) = unbounded_channel();
    let engine: Arc<dyn SpeechEngine> = Arc::new(RecordingEngine(spoken));
    let attached = attached_speech(BroadcastBroker::default(), move || {
        Some(ReplyEngine {
            engine: Arc::clone(&engine),
            max_chunk_chars: max_chunk_chars(&epoch),
        })
    });
    attached
        .set_speech(WsConnectionId::new(1), "session", true)
        .await;
    // 149 characters: one chunk by default, two at 80.
    let reply = format!("{}.", ["spoken word"; 12].join(" ") + " plus");
    attached
        .speak_final_reply("session", "reply", &reply)
        .await
        .expect("reply speech");

    drop(attached);
    let mut lengths = Vec::new();
    while let Some(text) = texts.recv().await {
        lengths.push(text.chars().count());
    }
    assert_eq!(lengths.len(), 2, "{lengths:?}");
    assert!(lengths.iter().all(|length| *length <= 80), "{lengths:?}");
}

/// Starts a reply whose audio never comes.
struct SilentEngine(UnboundedSender<()>);

impl SpeechEngine for SilentEngine {
    fn ready(&self) -> BoxFut<'_, Result<(), EngineError>> {
        Box::pin(async { Ok(()) })
    }

    fn synthesize<'a>(&'a self, _text: &'a str) -> BoxFut<'a, Result<SpeechStream, EngineError>> {
        self.0.send(()).expect("the test waits for the synthesis");
        Box::pin(async { Ok(stream::pending().boxed()) })
    }

    fn unload(&self) -> BoxFut<'_, ()> {
        Box::pin(async {})
    }
}

#[tokio::test]
async fn stopping_the_daemon_ends_a_reply_in_progress() {
    let (started, mut synthesis) = unbounded_channel();
    let engine: Arc<dyn SpeechEngine> = Arc::new(SilentEngine(started));
    let attached = attached_speech(BroadcastBroker::default(), move || {
        Some(Arc::clone(&engine))
    });
    let mut extensions = Extensions::new();
    extensions.insert_shared(Arc::clone(&attached));
    extensions.insert(SpeechRuntime::new(LocalSpeechPaths::new(
        "unused-gvoice".into(),
        "unused-models".into(),
    )));
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let ctx = FamilyContext::new(ContextParts {
        publisher: FamilyContext::unconfigured().publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: None,
        config,
        home: Default::default(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions,
    });
    let task = SpeechTask::start(&ctx).expect("native speech runs");
    attached
        .set_speech(WsConnectionId::new(1), "session", true)
        .await;
    let speaker = Arc::clone(&attached);
    let spoken = tokio::spawn(async move {
        speaker
            .speak_final_reply("session", "reply", "One spoken sentence.")
            .await
    });
    timeout(Duration::from_secs(5), synthesis.recv())
        .await
        .expect("the reply reaches the engine")
        .expect("one synthesis");

    task.stop().await;

    timeout(Duration::from_secs(5), spoken)
        .await
        .expect("the stop ends the reply")
        .expect("reply task")
        .expect("reply speech");
}
