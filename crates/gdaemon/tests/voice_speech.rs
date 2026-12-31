//! Attached-session speech over the public front-door socket, with a scripted engine.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures_util::{SinkExt, StreamExt, sink, stream};
use gobby_core::api_key_format;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::websocket::{WsConnection, WsConnectionId, WsHandlerError};
use gobby_core::family::{ConfigEpoch, ContextParts, Extensions, FamilyContext, config_channel};
use gobby_core::route_family::BoxFut;
use gobby_core::voice::{AttachedVoice, VoiceError};
use gobby_daemon::front_door::auth::{AuthState, KeyIdentity, KeyResolver, ResolveFuture};
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::routes::{FAMILIES, RouteTable};
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_daemon::voice_speech::attached_speech;
use gobby_daemon::websocket::broker::{BroadcastBroker, ConnectionId};
use gobby_daemon::websocket::subscriptions::EntryMode;
use gobby_daemon::websocket::transport::NativeWs;
use gobby_voice::attached::AttachedSpeech;
use gobby_voice::engine::{EngineError, SpeechChunk, SpeechEngine, SpeechStream};
use gobby_voice::ws::{VoiceDestination, VoiceTarget, VoiceWsHost, VoiceWsHostPort};
use serde_json::{Map, Value, json};
use tokio::net::{TcpSocket, TcpStream};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::task::JoinHandle;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};

use super::native_ws_transport::{serve_front_door_on, within};

const SESSION: &str = "session";
const CONVERSATION: &str = "conversation";
const SAMPLE_RATE: u32 = 24_000;
/// More than the loopback buffers hold, so a peer that does not read blocks its writer.
const LARGE_PCM: usize = 8 * 1024 * 1024;

type Chunks = UnboundedSender<Result<SpeechChunk, EngineError>>;

/// Hands each synthesis to the test, which feeds its audio and ends it by dropping the sender.
struct ScriptedEngine(UnboundedSender<Chunks>);

impl SpeechEngine for ScriptedEngine {
    fn ready(&self) -> BoxFut<'_, Result<(), EngineError>> {
        Box::pin(async { Ok(()) })
    }

    fn synthesize<'a>(&'a self, _text: &'a str) -> BoxFut<'a, Result<SpeechStream, EngineError>> {
        let (chunks, received) = unbounded_channel();
        self.0.send(chunks).expect("the test takes each synthesis");
        Box::pin(async move {
            Ok(stream::unfold(received, |mut received| async move {
                received.recv().await.map(|chunk| (chunk, received))
            })
            .boxed())
        })
    }

    fn unload(&self) -> BoxFut<'_, ()> {
        Box::pin(async {})
    }
}

/// Admits every connection to the one conversation and its session.
struct Host;

impl VoiceWsHost for Host {
    fn resolve<'a>(
        &'a self,
        _connection: &'a WsConnection,
        _conversation_id: Option<&'a str>,
    ) -> BoxFut<'a, Option<VoiceTarget>> {
        Box::pin(async {
            Some(VoiceTarget {
                conversation_id: CONVERSATION.into(),
                project_id: "project".into(),
                session_id: SESSION.into(),
                attached_session_id: None,
            })
        })
    }

    fn status(&self, _want_stt: Option<bool>, _want_tts: Option<bool>) -> Map<String, Value> {
        Map::new()
    }

    fn prepare(&self, _want_stt: Option<bool>, _want_tts: Option<bool>) {}

    fn max_message_bytes(&self) -> usize {
        64 * 1024
    }

    fn submit_transcript<'a>(
        &'a self,
        _connection: &'a WsConnection,
        _target: &'a VoiceTarget,
        _destination: VoiceDestination<'a>,
        _request_id: &'a str,
        _text: &'a str,
    ) -> BoxFut<'a, Result<(), WsHandlerError>> {
        Box::pin(async { Err(WsHandlerError) })
    }

    fn unload_if_idle(&self) {}

    fn broadcast_to_conversation<'a>(
        &'a self,
        _target: &'a VoiceTarget,
        _frame: Value,
    ) -> BoxFut<'a, ()> {
        Box::pin(async {})
    }
}

struct FixtureKey(String);

impl KeyResolver for FixtureKey {
    fn resolve<'a>(&'a self, hash: &'a str) -> ResolveFuture<'a> {
        let identity = (self.0 == hash).then(|| KeyIdentity {
            user_id: uuid::Uuid::from_u128(1).to_string(),
            machine_id: uuid::Uuid::from_u128(2).to_string(),
            key_id: "fixture-key".to_owned(),
        });
        Box::pin(async move { Ok(identity) })
    }
}

/// The daemon's speech object over a scripted engine.
struct Speech {
    attached: Arc<AttachedSpeech>,
    broker: BroadcastBroker,
    syntheses: UnboundedReceiver<Chunks>,
}

impl Speech {
    fn new() -> Self {
        let broker = BroadcastBroker::default();
        let (started, syntheses) = unbounded_channel();
        let engine: Arc<dyn SpeechEngine> = Arc::new(ScriptedEngine(started));
        Self {
            attached: attached_speech(broker.clone(), move || Some(Arc::clone(&engine))),
            broker,
            syntheses,
        }
    }

    /// Speak a reply and return its audio input with the running reply.
    async fn reply(&mut self, id: &'static str) -> (Audio, JoinHandle<Result<(), VoiceError>>) {
        let attached = Arc::clone(&self.attached);
        let spoken = tokio::spawn(async move {
            attached
                .speak_final_reply(SESSION, id, "One spoken sentence.")
                .await
        });
        let chunks = within("the reply reaches the engine", self.syntheses.recv())
            .await
            .expect("the shared speech object uses its engine");
        (Audio(chunks), spoken)
    }
}

struct Audio(Chunks);

impl Audio {
    fn send(&self, pcm: &[u8]) {
        self.0
            .send(Ok(SpeechChunk {
                pcm: Bytes::copy_from_slice(pcm),
                sample_rate: SAMPLE_RATE,
            }))
            .expect("the reply is still speaking");
    }
}

/// The public front door with the native Voice family over one speech object.
struct Door {
    speech: Speech,
    address: SocketAddr,
    key: String,
}

impl Door {
    async fn open() -> Self {
        let speech = Speech::new();
        let mut extensions = Extensions::new();
        extensions.insert_shared(Arc::clone(&speech.attached));
        extensions.insert(VoiceWsHostPort(Arc::new(Host)));
        let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
        let context = Arc::new(FamilyContext::new(ContextParts {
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
        }));
        let key = api_key_format::encode(&[37; 32]);
        let auth = AuthState::new(
            "fixture-speech".into(),
            Some(Arc::new(FixtureKey(api_key_format::hash(&key)))),
            Default::default(),
        )
        .expect("fixture auth");
        let settings = serde_json::from_value(json!({
            "max_message_size": 64 * 1024,
            "ping_interval": 30,
            "ping_timeout": 10,
        }))
        .expect("fixture socket settings");
        let backend = SocketAddr::from(([127, 0, 0, 1], 1));
        let mut state = FrontDoorState::new(backend, BackendState::Down, Arc::new(auth));
        state.native_ws = NativeWs::new(
            speech.broker.clone(),
            "fixture-speech".into(),
            None,
            backend,
        )
        .with_leg_free(Some(settings));
        state.context = context;
        let routes = BTreeMap::from([("voice".to_owned(), RouteBackend::Native)]);
        let table = RouteTable::new(FAMILIES, &routes, &state);
        let address =
            serve_front_door_on(FrontDoor::new(state, table), ([127, 0, 0, 1], 0).into()).await;
        Self {
            speech,
            address,
            key,
        }
    }

    /// Connect a client that hears the session.
    async fn listener(&self) -> Client {
        let socket = TcpSocket::new_v4().expect("client socket");
        socket
            .set_recv_buffer_size(16 * 1024)
            .expect("bounded client buffer");
        let stream = socket.connect(self.address).await.expect("client connects");
        let mut request = format!("ws://{}/ws", self.address)
            .into_client_request()
            .expect("client request");
        request.headers_mut().insert(
            "authorization",
            format!("Bearer {}", self.key).parse().expect("header"),
        );
        let (socket, _) = tokio_tungstenite::client_async(request, stream)
            .await
            .expect("admitted upgrade");
        let mut client = Client(socket);
        assert_eq!(client.json().await["type"], "connection_established");
        client.speech(true).await;
        client
    }
}

struct Client(WebSocketStream<TcpStream>);

impl Client {
    async fn next(&mut self) -> Message {
        within("the next client frame", async {
            loop {
                match self.0.next().await.expect("open socket").expect("frame") {
                    Message::Ping(_) | Message::Pong(_) => {}
                    frame => return frame,
                }
            }
        })
        .await
    }

    async fn json(&mut self) -> Value {
        let frame = self.next().await;
        serde_json::from_str(frame.to_text().expect("a text frame")).expect("a JSON frame")
    }

    async fn send(&mut self, frame: Value) {
        self.0
            .send(Message::text(frame.to_string()))
            .await
            .expect("client frame");
    }

    async fn speech(&mut self, enabled: bool) {
        self.send(json!({
            "type": "voice_mode_toggle",
            "conversation_id": CONVERSATION,
            "enabled": enabled,
        }))
        .await;
        if !enabled {
            let idle = self.json().await;
            assert_eq!(idle["type"], "tts_status", "{idle}");
            assert_eq!(idle["status"], "idle", "{idle}");
        }
        let status = self.json().await;
        let expected = if enabled {
            "voice_mode_on"
        } else {
            "voice_mode_off"
        };
        assert_eq!(status["status"], expected, "{status}");
    }

    /// Nothing else was queued: the answer to this request is the next frame. The
    /// round trip also lets earlier write receipts arrive on this one-thread runtime.
    async fn hears_nothing_more(&mut self) {
        self.send(json!({
            "type": "voice_status_request",
            "conversation_id": CONVERSATION,
            "request_id": "marker",
        }))
        .await;
        let status = self.json().await;
        assert_eq!(status["request_id"], "marker", "{status}");
    }

    /// The next two frames are one chunk's metadata, then its PCM.
    async fn hears(&mut self, reply: &str, index: u64, pcm: &[u8]) -> u64 {
        let metadata = self.json().await;
        let generation = metadata["subscription_generation"]
            .as_u64()
            .expect("a subscription generation");
        assert_eq!(
            metadata,
            json!({
                "type": "tts_audio",
                "conversation_id": SESSION,
                "session_id": SESSION,
                "sample_rate": SAMPLE_RATE,
                "format": "pcm_s16le",
                "chunk_index": index,
                "reply_id": reply,
                "subscription_generation": generation,
            })
        );
        let Message::Binary(audio) = self.next().await else {
            panic!("metadata is followed by its PCM");
        };
        assert!(audio == pcm, "chunk {index} carries its own PCM");
        generation
    }

    async fn leave(mut self, broker: &BroadcastBroker, remaining: usize) {
        self.0.close(None).await.expect("client close");
        within("the daemon sees the close", async {
            while broker.connection_count() != remaining {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
    }
}

async fn ended(spoken: JoinHandle<Result<(), VoiceError>>) {
    within("the reply ends", spoken)
        .await
        .expect("reply task")
        .expect("reply speech");
}

#[tokio::test]
async fn leg_free_voice_prepares_refuses_missing_audio_and_stops_speech() {
    let mut door = Door::open().await;
    let mut client = door.listener().await;
    client
        .send(json!({"type":"voice_prepare","conversation_id":CONVERSATION,"tts_enabled":true}))
        .await;
    assert_eq!(
        client.json().await,
        json!({"type":"voice_status","conversation_id":CONVERSATION,"status":"preparing"})
    );

    client
        .send(json!({"type":"voice_audio","conversation_id":CONVERSATION,"request_id":"empty"}))
        .await;
    let refused = client.json().await;
    assert_eq!(refused["type"], "voice_status");
    assert_eq!(refused["conversation_id"], CONVERSATION);
    assert_eq!(refused["request_id"], "empty");
    assert_eq!(refused["status"], "error");
    assert_eq!(refused["error"], "No audio data provided");

    let (audio, spoken) = door.speech.reply("stopped-over-ws").await;
    audio.send(&[1, 0]);
    client.hears("stopped-over-ws", 0, &[1, 0]).await;
    client
        .send(json!({"type":"tts_stop","conversation_id":CONVERSATION}))
        .await;
    ended(spoken).await;
    drop(audio);
    client.hears_nothing_more().await;
}

#[tokio::test]
async fn audio_reaches_the_socket_as_ordered_pairs() {
    let mut door = Door::open().await;
    let mut client = door.listener().await;
    let (audio, spoken) = door.speech.reply("reply-1").await;

    audio.send(&[1, 0]);
    let generation = client.hears("reply-1", 0, &[1, 0]).await;
    client.hears_nothing_more().await;
    // Only an acknowledged first pair lets the second one out.
    audio.send(&[2, 0, 3, 0]);
    assert_eq!(client.hears("reply-1", 1, &[2, 0, 3, 0]).await, generation);

    drop(audio);
    ended(spoken).await;
    client.hears_nothing_more().await;
}

#[tokio::test]
async fn a_failed_audio_write_retires_only_its_listener() {
    let mut speech = Speech::new();
    let refusing = sink::unfold((), |(), frame: Message| async move {
        if frame.is_binary() { Err(()) } else { Ok(()) }
    });
    let (heard, mut frames) = unbounded_channel();
    let hearing = sink::unfold(heard, |heard, frame: Message| async move {
        heard.send(frame).expect("the test reads each frame");
        Ok::<_, Infallible>(heard)
    });
    let _refusing = speech
        .broker
        .register(
            ConnectionId::new(1),
            EntryMode::Direct,
            false,
            refusing,
            || {},
        )
        .expect("first connection");
    let _hearing = speech
        .broker
        .register(
            ConnectionId::new(2),
            EntryMode::Direct,
            false,
            hearing,
            || {},
        )
        .expect("second connection");
    for id in [1, 2] {
        speech
            .attached
            .set_speech(WsConnectionId::new(id), SESSION, true)
            .await;
    }
    for (reply_id, pcm) in [("reply-1", [1, 0]), ("reply-2", [2, 0])] {
        let (audio, spoken) = speech.reply(reply_id).await;
        audio.send(&pcm);
        let metadata = within("metadata", frames.recv()).await.expect("metadata");
        let metadata: Value =
            serde_json::from_str(metadata.to_text().expect("text metadata")).unwrap();
        assert_eq!(metadata["reply_id"], reply_id);
        let binary = within("PCM", frames.recv()).await.expect("PCM");
        assert_eq!(binary.into_data().as_ref(), pcm);
        drop(audio);
        ended(spoken).await;
    }

    assert!(speech.attached.is_voice_mode(SESSION));
    assert_eq!(
        speech.attached.disconnect(WsConnectionId::new(1)).await,
        None
    );
    assert_eq!(
        speech
            .attached
            .disconnect(WsConnectionId::new(2))
            .await
            .as_deref(),
        Some(SESSION),
        "the refused connection no longer listens"
    );
}

#[tokio::test]
async fn sockets_on_one_session_stop_and_close_independently() {
    let mut door = Door::open().await;
    let mut leaving = door.listener().await;
    let mut staying = door.listener().await;
    let (audio, spoken) = door.speech.reply("reply-1").await;

    audio.send(&[1, 0]);
    for client in [&mut leaving, &mut staying] {
        client.hears("reply-1", 0, &[1, 0]).await;
        client.hears_nothing_more().await;
    }
    leaving.speech(false).await;
    audio.send(&[2, 0]);
    staying.hears("reply-1", 1, &[2, 0]).await;
    staying.hears_nothing_more().await;
    leaving.hears_nothing_more().await;

    leaving.leave(&door.speech.broker, 1).await;
    audio.send(&[3, 0]);
    staying.hears("reply-1", 2, &[3, 0]).await;
    drop(audio);
    ended(spoken).await;
    assert!(door.speech.attached.is_voice_mode(SESSION));
}

#[tokio::test]
async fn a_returning_listener_hears_nothing_of_the_reply_it_left() {
    let mut door = Door::open().await;
    let mut returning = door.listener().await;
    let mut staying = door.listener().await;
    let (audio, spoken) = door.speech.reply("reply-1").await;

    audio.send(&[1, 0]);
    let left = returning.hears("reply-1", 0, &[1, 0]).await;
    staying.hears("reply-1", 0, &[1, 0]).await;
    staying.hears_nothing_more().await;
    // A new subscription on the same socket is a new generation.
    returning.speech(false).await;
    returning.speech(true).await;
    audio.send(&[2, 0]);
    staying.hears("reply-1", 1, &[2, 0]).await;
    staying.hears_nothing_more().await;
    returning.hears_nothing_more().await;

    // So is a new socket.
    returning.leave(&door.speech.broker, 1).await;
    let mut returning = door.listener().await;
    audio.send(&[3, 0]);
    staying.hears("reply-1", 2, &[3, 0]).await;
    staying.hears_nothing_more().await;
    returning.hears_nothing_more().await;
    drop(audio);
    ended(spoken).await;

    let (audio, spoken) = door.speech.reply("reply-2").await;
    audio.send(&[4, 0]);
    assert_ne!(returning.hears("reply-2", 0, &[4, 0]).await, left);
    staying.hears("reply-2", 0, &[4, 0]).await;
    drop(audio);
    ended(spoken).await;
}

#[tokio::test]
async fn a_slow_socket_falls_behind_without_holding_up_another() {
    let mut door = Door::open().await;
    let mut slow = door.listener().await;
    let mut fast = door.listener().await;
    let (audio, spoken) = door.speech.reply("reply-1").await;

    let large = vec![5; LARGE_PCM];
    audio.send(&large);
    fast.hears("reply-1", 0, &large).await;
    fast.hears_nothing_more().await;
    // The slow client has read nothing, so its first pair is still being written.
    audio.send(&[2, 0]);
    fast.hears("reply-1", 1, &[2, 0]).await;
    drop(audio);
    ended(spoken).await;

    slow.hears("reply-1", 0, &large).await;
    let status = slow.json().await;
    assert_eq!(status["type"], "tts_status", "{status}");
    assert_eq!(status["status"], "error");
    assert_eq!(status["error"], "Speech listener fell behind");
    assert_eq!(status["reply_id"], "reply-1");
    slow.hears_nothing_more().await;
}
