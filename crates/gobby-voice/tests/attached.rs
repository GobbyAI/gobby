use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gobby_core::route_family::BoxFut;
use gobby_core::voice::{AttachedVoice, VoiceError};
use gobby_voice::attached::{AttachedSpeech, ReplySpeech};
use serde_json::{Map, Value, json};
use tokio::time::timeout;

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
            if self.session == "flush hold" {
                std::future::pending::<()>().await;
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

#[tokio::test]
async fn disable_returns_after_a_flushing_reply_is_retired() {
    // Voice mode off broadcasts idle next, so no speech may outlive it.
    let (voice, effects) = observer();
    let voice = Arc::new(voice);
    voice.set_mode("flush hold", true);
    let flushing = tokio::spawn({
        let voice = Arc::clone(&voice);
        async move { observe(&voice, "flush hold", "reply", "spoken", true).await }
    });
    while !effects
        .lock()
        .unwrap()
        .contains(&Effect::Flush("flush hold".into()))
    {
        tokio::task::yield_now().await;
    }
    voice.disable("flush hold").await;
    assert!(!voice.is_voice_mode("flush hold"));
    assert_eq!(
        effects.lock().unwrap().last(),
        Some(&Effect::Retire("flush hold".into()))
    );
    assert!(flushing.await.unwrap().is_ok());
}

/// How long a held retirement waits before finishing on its own.
const HOLD: Duration = Duration::from_secs(1);
const TEST_BOUND: Duration = Duration::from_secs(8);

/// Speech whose retirement stalls, as a reply speech does while its sink
/// callback runs.
struct HeldRetirement {
    entered: std::sync::mpsc::Sender<()>,
    hold: Arc<Mutex<std::sync::mpsc::Receiver<()>>>,
    retired: Arc<AtomicBool>,
}

impl ReplySpeech for HeldRetirement {
    fn feed(&mut self, _text: &str) -> Result<(), VoiceError> {
        Ok(())
    }

    fn flush(&mut self) -> BoxFut<'_, Result<(), VoiceError>> {
        Box::pin(async { Ok(()) })
    }
}

impl Drop for HeldRetirement {
    fn drop(&mut self) {
        let _ = self.entered.send(());
        let _ = self.hold.lock().unwrap().recv_timeout(HOLD);
        self.retired.store(true, Ordering::SeqCst);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn overlapping_cancellations_wait_for_a_retirement_in_progress() {
    // Each cancellation broadcasts idle on return, so a second one must not
    // return while the first is still retiring that session's speech.
    let (entered_tx, entered) = std::sync::mpsc::channel();
    let (release, hold) = std::sync::mpsc::channel();
    let hold = Arc::new(Mutex::new(hold));
    let retired = Arc::new(AtomicBool::new(false));
    let voice = Arc::new(AttachedSpeech::new({
        let retired = Arc::clone(&retired);
        let entered = Mutex::new(entered_tx);
        move |_session, _reply| {
            Some(Box::new(HeldRetirement {
                entered: entered.lock().unwrap().clone(),
                hold: Arc::clone(&hold),
                retired: Arc::clone(&retired),
            }))
        }
    }));
    voice.set_mode("session", true);
    observe(&voice, "session", "reply", "partial", false)
        .await
        .unwrap();

    let first = tokio::spawn({
        let voice = Arc::clone(&voice);
        async move { voice.disable("session").await }
    });
    timeout(
        TEST_BOUND,
        tokio::task::spawn_blocking(move || entered.recv_timeout(TEST_BOUND)),
    )
    .await
    .expect("retirement must start")
    .unwrap()
    .unwrap();
    timeout(TEST_BOUND, voice.stop("session"))
        .await
        .expect("stop must settle");
    let settled_after_retirement = retired.load(Ordering::SeqCst);
    let _ = release.send(());
    first.await.unwrap();
    assert!(
        settled_after_retirement,
        "stop returned while the speech was still retiring"
    );
}

#[tokio::test]
async fn a_dropped_disable_still_retires_before_another_cancellation_returns() {
    // A handler future can be dropped mid-disable; its retirement must still
    // finish before any other cancellation announces idle.
    let (voice, effects) = observer();
    let voice = Arc::new(voice);
    voice.set_mode("flush hold", true);
    let flushing = tokio::spawn({
        let voice = Arc::clone(&voice);
        async move { observe(&voice, "flush hold", "reply", "spoken", true).await }
    });
    while !effects
        .lock()
        .unwrap()
        .contains(&Effect::Flush("flush hold".into()))
    {
        tokio::task::yield_now().await;
    }
    // Poll disable once: it cancels, then waits on the flushing reply. Drop it there.
    tokio::select! {
        biased;
        () = voice.disable("flush hold") => panic!("the flushing reply holds its lock"),
        () = std::future::ready(()) => {}
    }
    voice.stop("flush hold").await;
    assert_eq!(
        effects.lock().unwrap().last(),
        Some(&Effect::Retire("flush hold".into()))
    );
    assert!(flushing.await.unwrap().is_ok());
}
