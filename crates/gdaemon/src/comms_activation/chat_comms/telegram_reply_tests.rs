use std::sync::Mutex;

use chrono::Utc;
use gobby_comms::model::Direction;
use gobby_core::family::websocket::{WsFrame, WsSender};
use serde_json::json;

use super::*;
use crate::comms_activation::chat_transport::ChatReplyTransport;

const SESSION: Uuid = Uuid::from_u128(3);
const REPLY_SESSION: Uuid = Uuid::from_u128(4);

#[derive(Clone, Copy)]
enum SpeechResult {
    Audio,
    Unavailable,
    Failed,
}

struct Script {
    speech: SpeechResult,
    send_voice_ok: bool,
    mirrored: bool,
    calls: Mutex<Vec<Value>>,
}

impl Script {
    fn record(&self, call: Value) {
        self.calls.lock().unwrap().push(call);
    }
}

impl TelegramReplySpeech for Script {
    fn synthesize_ogg<'a>(
        &'a self,
        text: &'a str,
    ) -> BoxFut<'a, Result<Option<Vec<u8>>, TelegramReplySpeechError>> {
        Box::pin(async move {
            self.record(json!(["speech", text]));
            match self.speech {
                SpeechResult::Audio => Ok(Some(b"scripted audio".to_vec())),
                SpeechResult::Unavailable => Ok(None),
                SpeechResult::Failed => Err(TelegramReplySpeechError),
            }
        })
    }
}

impl TelegramVoiceDelivery for Script {
    fn send_voice_note<'a>(
        &'a self,
        channel: &'a ChannelConfig,
        note: TelegramVoiceNote<'a>,
    ) -> BoxFut<'a, Result<(), PlatformError>> {
        Box::pin(async move {
            assert_eq!(channel.name, "voice-fixture");
            assert_eq!(note.bytes, b"scripted audio");
            self.record(json!([
                "voice",
                note.caption,
                note.session,
                note.filename,
                note.content_type,
                note.metadata,
            ]));
            self.send_voice_ok.then_some(()).ok_or(PlatformError)
        })
    }
}

impl ChatComms for Script {
    fn attached_destination(
        &self,
        _: Uuid,
        session: Uuid,
    ) -> BoxFut<'_, Result<Option<String>, StoreError>> {
        Box::pin(async move {
            assert_eq!(session, REPLY_SESSION);
            Ok(self.mirrored.then(|| "topic:-10042:7".into()))
        })
    }

    fn send_reply<'a>(
        &'a self,
        _: &'a ChannelConfig,
        text: &'a str,
        session: Option<Uuid>,
        metadata: Map<String, Value>,
    ) -> BoxFut<'a, Result<(), PlatformError>> {
        Box::pin(async move {
            self.record(json!(["text", text, session, metadata]));
            Ok(())
        })
    }

    fn send_typing<'a>(&'a self, _: &'a ResponderContext) -> BoxFut<'a, Result<(), PlatformError>> {
        Box::pin(async { Ok(()) })
    }

    fn list_messages(&self, _: MessageQuery) -> BoxFut<'_, Result<Vec<CommsMessage>, StoreError>> {
        Box::pin(async { Ok(vec![]) })
    }
}

fn context(channel_type: &str, enabled: Value) -> ResponderContext {
    let channel = ChannelConfig {
        id: Uuid::from_u128(1),
        channel_type: channel_type.into(),
        name: "voice-fixture".into(),
        enabled: true,
        config_json: Map::new(),
        webhook_secret: None,
    };
    let message = CommsMessage {
        id: Uuid::from_u128(2),
        channel_id: channel.id,
        direction: Direction::Inbound,
        content: "Question".into(),
        created_at: Utc::now(),
        identity_id: None,
        content_type: "text".into(),
        platform_message_id: None,
        platform_thread_id: Some("7".into()),
        session_id: Some(SESSION),
        status: "received".into(),
        error: None,
        metadata_json: json!({}),
    };
    ResponderContext {
        channel,
        message,
        conversation_id: "-10042".into(),
        sender_id: "42".into(),
        is_group: true,
        responder_config: Map::from_iter([("tts_enabled".into(), enabled)]),
    }
}

async fn send(transport: &ChatReplyTransport, frame: Value) {
    transport
        .send(WsFrame::Text(frame.to_string()))
        .await
        .unwrap();
}

async fn reply(transport: &ChatReplyTransport, final_frame: Value) {
    send(
        transport,
        json!({"type": "session_info", "db_session_id": REPLY_SESSION}),
    )
    .await;
    send(transport, final_frame.clone()).await;
    send(transport, final_frame).await;
}

fn text_reply(content: &str) -> Value {
    json!([
        "text", content, REPLY_SESSION,
        {"platform_destination": "-10042", "thread_id": "7"},
    ])
}

fn voice_reply(thread: Option<&str>) -> Value {
    let mut metadata = json!({"platform_destination": "-10042", "voice_note": true});
    if let Some(thread) = thread {
        metadata["thread_id"] = json!(thread);
    }
    json!([
        "voice",
        "Answer",
        REPLY_SESSION,
        "reply.ogg",
        "audio/ogg",
        metadata
    ])
}

impl Script {
    fn transport(self: &Arc<Self>, context: ResponderContext) -> ChatReplyTransport {
        ChatReplyTransport::new(self.clone(), context).with_telegram_voice(Some(Arc::new(
            TelegramReplyVoice::new(self.clone(), self.clone()),
        )))
    }
}

#[tokio::test]
async fn telegram_voice_note_or_one_text_fallback() {
    let synth = json!(["speech", "Answer"]);
    for (thread, speech, send_voice_ok, expected) in [
        (
            Some("7"),
            SpeechResult::Audio,
            true,
            vec![synth.clone(), voice_reply(Some("7"))],
        ),
        (
            None,
            SpeechResult::Audio,
            true,
            vec![synth.clone(), voice_reply(None)],
        ),
        (
            Some("7"),
            SpeechResult::Audio,
            false,
            vec![synth.clone(), voice_reply(Some("7")), text_reply("Answer")],
        ),
        (
            Some("7"),
            SpeechResult::Unavailable,
            true,
            vec![synth.clone(), text_reply("Answer")],
        ),
        (
            Some("7"),
            SpeechResult::Failed,
            true,
            vec![synth, text_reply("Answer")],
        ),
    ] {
        let script = Arc::new(Script {
            speech,
            send_voice_ok,
            mirrored: false,
            calls: Mutex::default(),
        });
        let mut context = context("telegram", json!(true));
        context.message.platform_thread_id = thread.map(str::to_owned);
        let transport = script.transport(context);
        reply(
            &transport,
            json!({"type": "chat_stream", "content": "Answer", "done": true}),
        )
        .await;
        assert_eq!(*script.calls.lock().unwrap(), expected);
    }
}

#[tokio::test]
async fn speech_requires_an_enabled_unmirrored_completed_telegram_reply() {
    let done = json!({"type": "chat_stream", "content": "Answer", "done": true});
    for (channel, enabled, mirrored, frame, expected) in [
        (
            "telegram",
            json!("true"),
            false,
            done.clone(),
            vec![text_reply("Answer")],
        ),
        (
            "telegram",
            json!(false),
            false,
            done.clone(),
            vec![text_reply("Answer")],
        ),
        (
            "slack",
            json!(true),
            false,
            done.clone(),
            vec![text_reply("Answer")],
        ),
        ("telegram", json!(true), true, done, vec![]),
        (
            "telegram",
            json!(true),
            false,
            json!({"type": "error", "message": "private detail"}),
            vec![text_reply("The agent could not answer this message.")],
        ),
        (
            "telegram",
            json!(true),
            false,
            json!({"type": "chat_stream", "content": "Partial", "done": false}),
            vec![],
        ),
        (
            "telegram",
            json!(true),
            false,
            json!({"type": "chat_stream", "content": "Partial", "done": true, "interrupted": true}),
            vec![],
        ),
        (
            "telegram",
            json!(true),
            false,
            json!({"type": "chat_stream", "content": " ", "done": true}),
            vec![],
        ),
    ] {
        let script = Arc::new(Script {
            speech: SpeechResult::Audio,
            send_voice_ok: true,
            mirrored,
            calls: Mutex::default(),
        });
        reply(&script.transport(context(channel, enabled)), frame).await;
        assert_eq!(*script.calls.lock().unwrap(), expected, "{channel}");
    }
}
