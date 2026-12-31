//! The dormant Voice WebSocket port.

use std::any::Any;
use std::collections::HashSet;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig};
use gobby_core::admission::Caller;
use gobby_core::family::ConfigEpoch;
use gobby_core::family::websocket::{
    WsClaim, WsClaimPort, WsConnection, WsConnectionId, WsDisconnectReason, WsFamilyPorts, WsFrame,
    WsHandlerError, WsLifecyclePort, WsSchedule,
};
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value, json};
use tokio::sync::watch;

use crate::VoiceService;
use crate::api::VoiceError;
use crate::attached::AttachedSpeech;
use crate::stt::{SttError, TranscribeRequest, TranscriptionTask, WhisperSettings};

const STT_TIMEOUT: Duration = Duration::from_secs(120);
const NO_AUDIO: &str = "No audio data provided";
const STT_FAILED: &str = "Speech-to-text failed";
const STT_TIMED_OUT: &str = "Speech-to-text timed out";
const RECORDING_INVALID: &str = "The recording is invalid or too large.";
const RECORDING_TOO_SHORT: &str = "Recording too short — try speaking a bit longer.";
const NATIVE_STT_UNAVAILABLE: &str =
    "Native speech-to-text is unavailable. Check ffmpeg and Whisper model availability.";

static CLAIMS: [WsClaim; 6] = [
    claim("voice_audio"),
    claim("voice_mode_toggle"),
    claim("voice_status_request"),
    claim("voice_prepare"),
    claim("tts_stop"),
    // Not in Python: pins this connection's speech to the session it hears.
    claim("tts_pin"),
];

const fn claim(message_type: &'static str) -> WsClaim {
    WsClaim {
        message_type,
        schedule: |_| WsSchedule::OnLoop,
    }
}

/// Selectors for the owner's transcript ingress, which still need its admission.
#[derive(Debug, PartialEq, Eq)]
pub enum VoiceDestination<'a> {
    /// Normal chat via its owning conversation and requested project.
    Conversation {
        /// Project selector from the request, if present.
        project_id: Option<&'a str>,
    },
    /// CLI input via the owner's session-send admission.
    AttachedSession {
        /// Explicit selector from the request, or the matching connection attachment.
        session_id: &'a str,
    },
}

/// The conversation and session resolved by the connection's admission owner.
#[derive(Debug, PartialEq, Eq)]
pub struct VoiceTarget {
    /// Canonical conversation ID, used in responses to the requesting connection.
    pub conversation_id: String,
    /// The resolved project that owns the room or observed session.
    pub project_id: String,
    /// The conversation's resolved speech scope, independent of explicit CLI input routing.
    pub session_id: String,
    /// Attached session read from verified connection metadata by the owner.
    pub attached_session_id: Option<String>,
}

/// A routing target and an optional live admission supplied by its owner.
pub struct VoiceAudioTarget {
    target: VoiceTarget,
    owner: Option<Box<dyn Any + Send + Sync>>,
    defer_speech: bool,
}

impl VoiceAudioTarget {
    pub fn new(target: VoiceTarget) -> Self {
        Self {
            target,
            owner: None,
            defer_speech: false,
        }
    }

    pub fn with_owner<T: Any + Send + Sync>(
        target: VoiceTarget,
        owner: T,
        defer_speech: bool,
    ) -> Self {
        Self {
            target,
            owner: Some(Box::new(owner)),
            defer_speech,
        }
    }

    /// The owner must admit the transcript before pending speech preferences take effect.
    pub fn defers_speech(&self) -> bool {
        self.defer_speech
    }

    pub fn target(&self) -> &VoiceTarget {
        &self.target
    }

    pub fn owner<T: Any>(&self) -> Option<&T> {
        self.owner.as_ref()?.downcast_ref()
    }
}

/// The connection owner and the Voice operations available in this composition.
pub trait VoiceWsHost: Send + Sync {
    /// Whether this caller may control daemon-wide speech model preparation.
    fn permits_model_controls(&self, _connection: &WsConnection) -> bool {
        true
    }

    /// Resolve the conversation and speech scope using verified connection ownership.
    /// The CLI target is handled separately, after transcription.
    fn resolve<'a>(
        &'a self,
        connection: &'a WsConnection,
        conversation_id: Option<&'a str>,
    ) -> BoxFut<'a, Option<VoiceTarget>>;

    /// Capture any owner admission that must survive the transcription await.
    fn resolve_audio<'a>(
        &'a self,
        connection: &'a WsConnection,
        conversation_id: Option<&'a str>,
    ) -> BoxFut<'a, Option<VoiceAudioTarget>> {
        Box::pin(async move {
            self.resolve(connection, conversation_id)
                .await
                .map(VoiceAudioTarget::new)
        })
    }

    /// Read current Voice status for the requested intent without warming up.
    /// Return only public status fields and sanitized reasons.
    fn status(&self, want_stt: Option<bool>, want_tts: Option<bool>) -> Map<String, Value>;

    /// Request idempotent warmup for the selected capabilities.
    fn prepare(&self, want_stt: Option<bool>, want_tts: Option<bool>);

    /// Return the effective frame cap already enforced by the WebSocket transport.
    fn max_message_bytes(&self) -> usize;

    /// Return the active configuration's deadline budget for a transcription.
    fn transcription_timeout(&self) -> Duration {
        STT_TIMEOUT
    }

    /// Submit after the transcription frame through the owner's chat or session-send
    /// ingress. The owner applies normal admission and emits its regular refusal frame
    /// with the existing code and message. Refused CLI sends never fall back to chat.
    fn submit_transcript<'a>(
        &'a self,
        connection: &'a WsConnection,
        target: &'a VoiceTarget,
        destination: VoiceDestination<'a>,
        request_id: &'a str,
        text: &'a str,
    ) -> BoxFut<'a, Result<(), WsHandlerError>>;

    /// Hand the capture back to its owner. `false` acknowledges a reported refusal.
    fn submit_audio<'a>(
        &'a self,
        connection: &'a WsConnection,
        admission: &'a VoiceAudioTarget,
        destination: VoiceDestination<'a>,
        request_id: &'a str,
        text: &'a str,
        _enable_speech: bool,
    ) -> BoxFut<'a, Result<bool, WsHandlerError>> {
        Box::pin(async move {
            self.submit_transcript(
                connection,
                admission.target(),
                destination,
                request_id,
                text,
            )
            .await
            .map(|()| true)
        })
    }

    /// Check for idle Voice resources after an owner event releases speech state.
    fn unload_if_idle(&self);

    /// Send a frame to every connection on the conversation, as Python's
    /// `_broadcast_tts_status` does. A connection that refuses the frame is skipped.
    fn broadcast_to_conversation<'a>(
        &'a self,
        target: &'a VoiceTarget,
        frame: Value,
    ) -> BoxFut<'a, ()>;
}

/// The daemon's Voice WebSocket host, as a `FamilyContext` extension. The newtype gives the
/// unsized `dyn VoiceWsHost` a sized extension key.
pub struct VoiceWsHostPort(pub Arc<dyn VoiceWsHost>);

/// The dormant claim and lifecycle port. Construction never registers it with the front door.
pub struct VoiceWs {
    host: Arc<dyn VoiceWsHost>,
    attached: Arc<AttachedSpeech>,
    service: Option<VoiceService>,
    config: Option<watch::Receiver<ConfigEpoch>>,
    /// An authenticated client can opt into speech before its first chat exists.
    pending_speech: Mutex<HashSet<WsConnectionId>>,
}

impl VoiceWs {
    /// The claim and lifecycle ports the front door registers for a Native Voice family.
    pub fn ports(self: Arc<Self>) -> WsFamilyPorts {
        WsFamilyPorts {
            claims: Some(self.clone()),
            lifecycle: Some(self),
            conversation_ids: None,
        }
    }

    /// Construct Voice's WebSocket handler with a trusted host and optional STT service.
    pub fn new(
        host: Arc<dyn VoiceWsHost>,
        attached: Arc<AttachedSpeech>,
        service: Option<VoiceService>,
    ) -> Self {
        Self {
            host,
            attached,
            service,
            config: None,
            pending_speech: Mutex::new(HashSet::new()),
        }
    }

    pub(crate) fn with_config(mut self, config: watch::Receiver<ConfigEpoch>) -> Self {
        self.config = Some(config);
        self
    }

    /// Release a speech scope after its owner clears, deletes or detaches it.
    /// Returns once that scope's speech is retired.
    pub async fn release_session(&self, session_id: &str) {
        self.attached.disable(session_id).await;
        self.host.unload_if_idle();
    }

    /// Release all reply scopes during family deactivation.
    pub fn drain(&self) {
        self.pending_speech().clear();
        self.attached.drain();
        self.host.unload_if_idle();
    }

    fn pending_speech(&self) -> MutexGuard<'_, HashSet<WsConnectionId>> {
        self.pending_speech
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Tell the whole conversation that speech stopped, after cancelling it.
    async fn speech_idle(&self, target: &VoiceTarget) {
        let frame = json!({
            "type": "tts_status",
            "conversation_id": target.conversation_id,
            "status": "idle",
        });
        self.host.broadcast_to_conversation(target, frame).await;
    }

    async fn handle_admitted(
        &self,
        connection: &WsConnection,
        message_type: &str,
        frame: &Value,
    ) -> Result<(), WsHandlerError> {
        let requested = frame.get("conversation_id").and_then(Value::as_str);
        if message_type == "voice_audio" {
            let admission = self
                .host
                .resolve_audio(connection, requested)
                .await
                .ok_or(WsHandlerError)?;
            let enable = !admission.defers_speech() && self.pending_speech().remove(&connection.id);
            if enable {
                self.attached
                    .set_speech(connection.id, &admission.target().session_id, true)
                    .await;
            }
            return self.audio(connection, &admission, frame).await;
        }
        let resolve_target = match message_type {
            "voice_status_request" => false,
            "voice_prepare" => frame.get("tts_enabled").and_then(Value::as_bool) == Some(true),
            _ => true,
        };
        let target = if resolve_target {
            self.host.resolve(connection, requested).await
        } else {
            None
        };
        let (status, want_stt, want_tts) = match message_type {
            "tts_stop" => {
                let target = target.as_ref().ok_or(WsHandlerError)?;
                self.attached.stop(&target.session_id).await;
                self.speech_idle(target).await;
                return Ok(());
            }
            "voice_status_request" => (
                "snapshot",
                frame.get("want_stt").and_then(Value::as_bool),
                frame.get("want_tts").and_then(Value::as_bool),
            ),
            "voice_prepare" => {
                let want_stt = frame.get("stt_enabled").and_then(Value::as_bool);
                let want_tts = frame.get("tts_enabled").and_then(Value::as_bool);
                // Model preparation is daemon-wide. Only an admitted target
                // can subscribe this connection to that session's speech.
                if want_tts == Some(true) {
                    if let Some(target) = &target {
                        self.pending_speech().remove(&connection.id);
                        self.attached
                            .set_speech(connection.id, &target.session_id, true)
                            .await;
                    } else {
                        self.pending_speech().insert(connection.id);
                    }
                }
                self.host.prepare(want_stt, want_tts);
                ("preparing", want_stt, want_tts)
            }
            "tts_pin" => {
                target.as_ref().ok_or(WsHandlerError)?;
                let pinned = frame
                    .get("pinned")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                self.attached.set_pinned(connection.id, pinned);
                return Ok(());
            }
            "voice_mode_toggle" => {
                if target.is_none() && requested.is_some_and(|id| !id.is_empty()) {
                    return Err(WsHandlerError);
                }
                let enabled = frame
                    .get("enabled")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                self.pending_speech().remove(&connection.id);
                if let Some(target) = &target {
                    self.attached
                        .set_speech(connection.id, &target.session_id, enabled)
                        .await;
                } else if enabled {
                    self.pending_speech().insert(connection.id);
                } else {
                    self.attached.disconnect(connection.id).await;
                }
                if enabled {
                    self.host.prepare(Some(false), Some(true));
                } else {
                    // Speech off is this connection's alone; the others keep
                    // listening, so only it hears idle (named difference).
                    let idle = json!({
                        "type": "tts_status",
                        "conversation_id": target.as_ref().map(|target| target.conversation_id.as_str()).or(requested).unwrap_or_default(),
                        "status": "idle",
                    });
                    send(connection, idle).await?;
                }
                let status = if enabled {
                    "voice_mode_on"
                } else {
                    "voice_mode_off"
                };
                (status, Some(false), Some(enabled))
            }
            _ => return Err(WsHandlerError),
        };
        let mut response = self.status(want_stt, want_tts).await?;
        response.insert("type".into(), json!("voice_status"));
        let conversation = match message_type {
            "voice_status_request" | "voice_prepare" => requested.unwrap_or_default(),
            _ => target
                .as_ref()
                .map(|target| target.conversation_id.as_str())
                .or(requested)
                .unwrap_or_default(),
        };
        response.insert("conversation_id".into(), json!(conversation));
        response.insert("status".into(), json!(status));
        if message_type == "voice_status_request" {
            response.insert("request_id".into(), frame["request_id"].clone());
        }
        send(connection, Value::Object(response)).await
    }

    async fn status(
        &self,
        want_stt: Option<bool>,
        want_tts: Option<bool>,
    ) -> Result<Map<String, Value>, WsHandlerError> {
        let host = Arc::clone(&self.host);
        tokio::task::spawn_blocking(move || host.status(want_stt, want_tts))
            .await
            .map_err(|_| WsHandlerError)
    }

    async fn audio(
        &self,
        connection: &WsConnection,
        admission: &VoiceAudioTarget,
        frame: &Value,
    ) -> Result<(), WsHandlerError> {
        let target = admission.target();
        if !admission.defers_speech() {
            self.attached.stop(&target.session_id).await;
            self.speech_idle(target).await;
        }
        let request_id = frame
            .get("request_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let Some(input) = frame
            .get("audio_data")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            return send(
                connection,
                audio_status(target, request_id, "error", Some(NO_AUDIO)),
            )
            .await;
        };
        let Some(service) = self.service.as_ref() else {
            let snapshot = self.status(Some(true), Some(false)).await?;
            let reason = unavailable_reason(
                snapshot.get("enabled").and_then(Value::as_bool),
                snapshot.get("stt_enabled").and_then(Value::as_bool),
            );
            return send(
                connection,
                audio_status(target, request_id, "error", Some(reason)),
            )
            .await;
        };
        let values = self
            .config
            .as_ref()
            .map(|config| Arc::clone(&config.borrow().active_values));
        if let Some(values) = values
            .as_ref()
            .filter(|values| !WhisperSettings::enabled(values))
        {
            let enabled = values
                .get("voice.enabled")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let stt_enabled = values.get("voice.stt_enabled").and_then(Value::as_bool);
            return send(
                connection,
                audio_status(
                    target,
                    request_id,
                    "error",
                    Some(unavailable_reason(Some(enabled), stt_enabled)),
                ),
            )
            .await;
        }
        send(
            connection,
            audio_status(target, request_id, "transcribing", None),
        )
        .await?;
        let start = Instant::now();
        let Some(deadline) = start.checked_add(self.host.transcription_timeout()) else {
            return send(
                connection,
                audio_status(target, request_id, "error", Some(STT_TIMED_OUT)),
            )
            .await;
        };
        let max_message = connection
            .sender
            .inbound_message_limit()
            .unwrap_or_else(|| self.host.max_message_bytes());
        let Some(bytes) = decode_audio(input, max_message) else {
            return send(
                connection,
                audio_status(target, request_id, "error", Some(RECORDING_INVALID)),
            )
            .await;
        };
        if Instant::now() >= deadline {
            return send(
                connection,
                audio_status(target, request_id, "error", Some(STT_TIMED_OUT)),
            )
            .await;
        }
        let mime_type = frame
            .get("mime_type")
            .and_then(Value::as_str)
            .unwrap_or("audio/webm");
        let settings = values
            .as_deref()
            .map(WhisperSettings::from_values)
            .unwrap_or(WhisperSettings {
                model: "base",
                use_gpu: true,
            });
        let transcription = tokio::time::timeout_at(
            deadline.into(),
            service.transcribe_configured(
                TranscribeRequest {
                    audio: &bytes,
                    mime_type,
                    task: TranscriptionTask::Transcribe,
                    language: None,
                    prompt: None,
                    deadline,
                },
                settings,
            ),
        )
        .await;
        let text = match transcription {
            Ok(Ok(result)) => result.text,
            Ok(Err(VoiceError::Unavailable)) => {
                let reason = service
                    .stt_cache_permissions_reason()
                    .await
                    .unwrap_or(NATIVE_STT_UNAVAILABLE);
                return send(
                    connection,
                    audio_status(target, request_id, "error", Some(reason)),
                )
                .await;
            }
            Err(_) | Ok(Err(VoiceError::Transcription(SttError::Timeout))) => {
                return send(
                    connection,
                    audio_status(target, request_id, "error", Some(STT_TIMED_OUT)),
                )
                .await;
            }
            Ok(Err(VoiceError::Transcription(SttError::TooShort))) => {
                return send(
                    connection,
                    audio_status(target, request_id, "error", Some(RECORDING_TOO_SHORT)),
                )
                .await;
            }
            Ok(Err(_)) => {
                return send(
                    connection,
                    audio_status(target, request_id, "error", Some(STT_FAILED)),
                )
                .await;
            }
        };
        if text.trim().is_empty() {
            return send(connection, audio_status(target, request_id, "empty", None)).await;
        }
        send(
            connection,
            json!({
                "type": "voice_transcription",
                "conversation_id": target.conversation_id,
                "request_id": request_id,
                "text": text,
                "duration_ms": start.elapsed().as_millis() as u64,
            }),
        )
        .await?;
        let destination = destination(target, frame);
        let enable_speech = admission.defers_speech()
            && matches!(destination, VoiceDestination::Conversation { .. })
            && self.pending_speech().contains(&connection.id);
        match self
            .host
            .submit_audio(
                connection,
                admission,
                destination,
                request_id,
                &text,
                enable_speech,
            )
            .await
        {
            Ok(true) if enable_speech => {
                self.pending_speech().remove(&connection.id);
            }
            Ok(_) => {}
            Err(_) => {
                return send(
                    connection,
                    audio_status(target, request_id, "error", Some(STT_FAILED)),
                )
                .await;
            }
        }
        Ok(())
    }
}

impl WsClaimPort for VoiceWs {
    fn claims(&self) -> &'static [WsClaim] {
        &CLAIMS
    }

    fn handle<'a>(
        &'a self,
        connection: &'a WsConnection,
        message_type: &'static str,
        frame: Value,
    ) -> BoxFut<'a, Result<(), WsHandlerError>> {
        Box::pin(async move {
            if matches!(connection.caller, Caller::BrowserConfined(_))
                || !CLAIMS
                    .iter()
                    .any(|claim| claim.message_type == message_type)
                || !frame.is_object()
                || (!matches!(message_type, "voice_audio" | "tts_stop" | "tts_pin")
                    && !self.host.permits_model_controls(connection))
            {
                return Err(WsHandlerError);
            }
            self.handle_admitted(connection, message_type, &frame).await
        })
    }
}

impl WsLifecyclePort for VoiceWs {
    fn disconnected<'a>(
        &'a self,
        connection: &'a WsConnection,
        _reason: WsDisconnectReason,
    ) -> BoxFut<'a, Result<(), WsHandlerError>> {
        Box::pin(async move {
            self.pending_speech().remove(&connection.id);
            // Only this connection's listener leaves; a session that lost its last
            // listener has its speech retired first.
            if !matches!(connection.caller, Caller::BrowserConfined(_))
                && self.attached.disconnect(connection.id).await.is_some()
            {
                self.host.unload_if_idle();
            }
            Ok(())
        })
    }
}

fn nonblank_field<'a>(frame: &'a Value, name: &str) -> Option<&'a str> {
    frame
        .get(name)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
}

fn destination<'a>(target: &'a VoiceTarget, frame: &'a Value) -> VoiceDestination<'a> {
    let session = nonblank_field(frame, "target_session_id")
        .map(str::trim)
        .or_else(|| {
            target.attached_session_id.as_deref().filter(|attached| {
                frame.get("conversation_id").and_then(Value::as_str) == Some(*attached)
            })
        });
    match session {
        Some(session_id) => VoiceDestination::AttachedSession { session_id },
        None => VoiceDestination::Conversation {
            project_id: nonblank_field(frame, "project_id"),
        },
    }
}

async fn send(connection: &WsConnection, frame: Value) -> Result<(), WsHandlerError> {
    connection
        .sender
        .send(WsFrame::Text(frame.to_string()))
        .await
        .map_err(|_| WsHandlerError)
}

fn audio_status(
    target: &VoiceTarget,
    request_id: &str,
    status: &str,
    error: Option<&str>,
) -> Value {
    let mut frame = json!({
        "type": "voice_status",
        "conversation_id": target.conversation_id,
        "status": status,
    });
    if !request_id.is_empty() {
        frame["request_id"] = json!(request_id);
    }
    if let Some(error) = error {
        frame["error"] = json!(error);
    }
    frame
}

fn unavailable_reason(enabled: Option<bool>, stt_enabled: Option<bool>) -> &'static str {
    if enabled == Some(false) {
        "Voice is not enabled. Turn on Voice features in Settings or run gobby install voice on the daemon host."
    } else if stt_enabled == Some(false) {
        "Speech-to-text is disabled in config."
    } else {
        "Speech-to-text requires the faster-whisper package. Run uv sync in the daemon checkout."
    }
}

fn decode_audio(input: &str, frame_limit: usize) -> Option<Vec<u8>> {
    if input.len() > frame_limit || !input.is_ascii() {
        return None;
    }
    // Python's non-strict decoder ignores nonalphabet bytes and stops at the
    // first complete padded group. Keep the transport cap for both allocations.
    let mut encoded = Vec::with_capacity(input.len());
    let mut padding = 0;
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'+' | b'/' => {
                encoded.push(byte);
                padding = 0;
            }
            b'=' if encoded.len() % 4 >= 2 => {
                padding += 1;
                if encoded.len() % 4 + padding == 4 {
                    encoded.resize(encoded.len() + padding, b'=');
                    break;
                }
            }
            _ => (),
        }
    }
    const BASE64: GeneralPurpose = GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        GeneralPurposeConfig::new().with_decode_allow_trailing_bits(true),
    );
    BASE64.decode(encoded).ok()
}
