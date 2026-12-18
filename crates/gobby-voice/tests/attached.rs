use std::sync::{Arc, Mutex};

use gobby_core::route_family::BoxFut;
use gobby_core::voice::{AttachedVoice, VoiceError};
use gobby_voice::attached::{AttachedSpeech, ReplySpeech};
use serde_json::{Map, Value, json};

#[derive(Debug, PartialEq, Eq)]
enum Effect {
    Start(String),
    Feed(String, String),
    Flush(String),
    Retire(String),
}

type Effects = Arc<Mutex<Vec<Effect>>>;

struct Speech {
    session: String,
    effects: Effects,
}

impl ReplySpeech for Speech {
    fn feed(&mut self, text: &str) -> Result<(), VoiceError> {
        self.effects
            .lock()
            .unwrap()
            .push(Effect::Feed(self.session.clone(), text.to_owned()));
        if text == "feed fault" {
            return Err(VoiceError::Failed("feed".into()));
        }
        Ok(())
    }

    fn flush(&mut self) -> BoxFut<'_, Result<(), VoiceError>> {
        Box::pin(async {
            self.effects
                .lock()
                .unwrap()
                .push(Effect::Flush(self.session.clone()));
            if self.session == "flush fault" {
                return Err(VoiceError::Failed("flush".into()));
            }
            Ok(())
        })
    }
}

impl Drop for Speech {
    fn drop(&mut self) {
        self.effects
            .lock()
            .unwrap()
            .push(Effect::Retire(self.session.clone()));
    }
}

fn observer() -> (AttachedSpeech, Effects) {
    let effects = Effects::default();
    let observer = AttachedSpeech::new({
        let effects = effects.clone();
        move |session, _reply| {
            effects.lock().unwrap().push(Effect::Start(session.into()));
            Some(Box::new(Speech {
                session: session.into(),
                effects: effects.clone(),
            }))
        }
    });
    (observer, effects)
}

fn assistant(id: &str, text: &str) -> Map<String, Value> {
    json!({"id": id, "role": "assistant", "content": text})
        .as_object()
        .unwrap()
        .clone()
}

async fn observe(
    voice: &AttachedSpeech,
    session: &str,
    id: &str,
    text: &str,
    complete: bool,
) -> Result<(), VoiceError> {
    voice
        .feed_attached_session(session, &assistant(id, text), complete)
        .await
}

#[tokio::test]
async fn offsets_and_flush_are_best_effort() {
    let (voice, effects) = observer();
    voice.set_mode("first", true);
    voice.set_mode("second", true);
    assert!(voice.is_voice_mode("first"));
    observe(&voice, "first", "shared", "é", false)
        .await
        .unwrap();
    observe(&voice, "second", "shared", "other", true)
        .await
        .unwrap();
    observe(&voice, "first", "shared", "é 😀", true)
        .await
        .unwrap();
    assert_eq!(
        *effects.lock().unwrap(),
        [
            Effect::Start("first".into()),
            Effect::Feed("first".into(), "é".into()),
            Effect::Start("second".into()),
            Effect::Feed("second".into(), "other".into()),
            Effect::Flush("second".into()),
            Effect::Retire("second".into()),
            Effect::Feed("first".into(), " 😀".into()),
            Effect::Flush("first".into()),
            Effect::Retire("first".into()),
        ]
    );
}

#[tokio::test]
async fn partial_feed_failure_preserves_advanced_offset() {
    let (voice, effects) = observer();
    voice.set_mode("one", true);
    assert!(
        observe(&voice, "one", "reply", "feed fault", false)
            .await
            .is_err()
    );
    observe(&voice, "one", "reply", "feed fault recovered", true)
        .await
        .unwrap();
    assert_eq!(
        *effects.lock().unwrap(),
        [
            Effect::Start("one".into()),
            Effect::Feed("one".into(), "feed fault".into()),
            Effect::Feed("one".into(), " recovered".into()),
            Effect::Flush("one".into()),
            Effect::Retire("one".into()),
        ]
    );
}

#[tokio::test]
async fn failed_flush_retires_reply_and_offsets() {
    let (voice, effects) = observer();
    voice.set_mode("flush fault", true);
    assert!(
        observe(&voice, "flush fault", "old", "spoken", true)
            .await
            .is_err()
    );
    observe(&voice, "flush fault", "old", "spoken", true)
        .await
        .unwrap();
    observe(&voice, "flush fault", "new", "fresh", false)
        .await
        .unwrap();
    assert_eq!(
        *effects.lock().unwrap(),
        [
            Effect::Start("flush fault".into()),
            Effect::Feed("flush fault".into(), "spoken".into()),
            Effect::Flush("flush fault".into()),
            Effect::Retire("flush fault".into()),
            Effect::Start("flush fault".into()),
            Effect::Feed("flush fault".into(), "fresh".into()),
        ]
    );
}

#[tokio::test]
async fn failed_feed_on_complete_retires_reply_and_offsets() {
    let (voice, effects) = observer();
    voice.set_mode("one", true);
    assert!(
        observe(&voice, "one", "old", "feed fault", true)
            .await
            .is_err()
    );
    observe(&voice, "one", "old", "feed fault", true)
        .await
        .unwrap();
    observe(&voice, "one", "new", "fresh", true).await.unwrap();
    assert_eq!(
        *effects.lock().unwrap(),
        [
            Effect::Start("one".into()),
            Effect::Feed("one".into(), "feed fault".into()),
            Effect::Retire("one".into()),
            Effect::Start("one".into()),
            Effect::Feed("one".into(), "fresh".into()),
            Effect::Flush("one".into()),
            Effect::Retire("one".into()),
        ]
    );
}

#[tokio::test]
async fn voice_off_never_speaks() {
    let (voice, effects) = observer();
    observe(&voice, "off", "first", "unspoken", true)
        .await
        .unwrap();
    voice.set_mode("on", true);
    for rejected in [
        json!({"id": "reply", "role": "user", "content": "no"}),
        json!({"role": "assistant", "content": "no"}),
        json!({"id": "reply", "role": "assistant", "content": []}),
    ] {
        voice
            .feed_attached_session("on", rejected.as_object().unwrap(), true)
            .await
            .unwrap();
    }
    assert!(effects.lock().unwrap().is_empty());
    observe(&voice, "on", "first", "spoken", true)
        .await
        .unwrap();
    assert!(
        effects
            .lock()
            .unwrap()
            .contains(&Effect::Feed("on".into(), "spoken".into()))
    );
}

#[tokio::test]
async fn release_and_stop_only_retire_the_resolved_session() {
    let (voice, effects) = observer();
    voice.set_mode("first", true);
    voice.set_mode("second", true);
    observe(&voice, "first", "reply", "left", false)
        .await
        .unwrap();
    observe(&voice, "second", "reply", "right", false)
        .await
        .unwrap();
    voice.release("first");
    assert!(!voice.is_voice_mode("first"));
    assert!(voice.is_voice_mode("second"));
    assert_eq!(
        effects.lock().unwrap().last(),
        Some(&Effect::Retire("first".into()))
    );
    voice.stop("second").await;
    assert!(voice.is_voice_mode("second"));
    assert_eq!(
        effects.lock().unwrap().last(),
        Some(&Effect::Retire("second".into()))
    );
    observe(&voice, "second", "reply", "right again", true)
        .await
        .unwrap();
    assert_eq!(
        effects.lock().unwrap().as_slice(),
        [
            Effect::Start("first".into()),
            Effect::Feed("first".into(), "left".into()),
            Effect::Start("second".into()),
            Effect::Feed("second".into(), "right".into()),
            Effect::Retire("first".into()),
            Effect::Retire("second".into()),
            Effect::Start("second".into()),
            Effect::Feed("second".into(), " again".into()),
            Effect::Flush("second".into()),
            Effect::Retire("second".into()),
        ]
    );
}

#[tokio::test]
async fn speech_factory_receives_session_and_reply_ids() {
    let started = Arc::new(Mutex::new(Vec::new()));
    let voice = AttachedSpeech::new({
        let started = started.clone();
        move |session, reply| {
            started
                .lock()
                .unwrap()
                .push((session.to_owned(), reply.to_owned()));
            None
        }
    });
    voice.set_mode("session", true);
    observe(&voice, "session", "reply-1", "spoken", true)
        .await
        .unwrap();
    assert_eq!(
        *started.lock().unwrap(),
        [("session".to_owned(), "reply-1".to_owned())]
    );
}
