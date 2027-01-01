use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gobby_core::family::websocket::{WsConnectionId, WsFrame, WsSendRefused};
use gobby_core::route_family::BoxFut;
use gobby_core::voice::{AttachedVoice, VoiceError};
use gobby_voice::attached::{AttachedSpeech, ReplySpeech};
use gobby_voice::reply_speech::{ReplyAudio, SpeechOutcome};
use gobby_voice::stream::{FrameReceipt, Listener, ListenerOutcome, ListenerWire};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::timeout;

const TEST_BOUND: Duration = Duration::from_secs(8);
/// How long a check waits for something that must not happen.

#[derive(Clone, Copy, Debug)]
enum Step {
    Chunk,
    Finish,
    Fail,
}

type StepTx = mpsc::UnboundedSender<(Step, oneshot::Sender<()>)>;

/// Scripts each started reply speech one step at a time.
#[derive(Default)]
struct Driver {
    started: Mutex<Vec<(String, String)>>,
    fed: Mutex<Vec<(String, String)>>,
    retired: Mutex<Vec<String>>,
    steps: Mutex<HashMap<String, StepTx>>,
}

impl Driver {
    fn started(&self) -> Vec<(String, String)> {
        self.started.lock().unwrap().clone()
    }

    fn retired(&self) -> Vec<String> {
        self.retired.lock().unwrap().clone()
    }

    /// Run one step of a started reply and wait until it has been applied.
    async fn step(&self, reply: &str, step: Step) {
        let (done, applied) = oneshot::channel();
        let mut done = Some(done);
        let sent = timeout(TEST_BOUND, async {
            loop {
                let steps = self.steps.lock().unwrap().get(reply).cloned();
                if let Some(steps) = steps {
                    match steps.send((step, done.take().unwrap())) {
                        Ok(()) => return,
                        Err(mpsc::error::SendError((_, back))) => done = Some(back),
                    }
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        assert!(sent.is_ok(), "reply {reply} never started");
        timeout(TEST_BOUND, applied)
            .await
            .expect("step must apply")
            .expect("speech kept running");
    }

    /// Wait until the factory has been called `count` times.
    async fn wait_started(&self, count: usize) {
        timeout(TEST_BOUND, async {
            while self.started.lock().unwrap().len() < count {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("speech must start");
    }
}

struct Speech {
    reply: String,
    audio: Box<dyn ReplyAudio>,
    steps: mpsc::UnboundedReceiver<(Step, oneshot::Sender<()>)>,
    driver: Arc<Driver>,
}

impl ReplySpeech for Speech {
    fn feed(&mut self, text: &str) -> Result<(), VoiceError> {
        self.driver
            .fed
            .lock()
            .unwrap()
            .push((self.reply.clone(), text.to_owned()));
        Ok(())
    }

    fn flush(&mut self) -> BoxFut<'_, Result<(), VoiceError>> {
        Box::pin(async {
            while let Some((step, done)) = self.steps.recv().await {
                match step {
                    Step::Chunk => self.audio.audio(24000, &[1, 2]),
                    Step::Finish => self.audio.finish(SpeechOutcome::Finished),
                    Step::Fail => self.audio.finish(SpeechOutcome::Failed),
                }
                let _ = done.send(());
                match step {
                    Step::Chunk => {}
                    Step::Finish => return Ok(()),
                    Step::Fail => return Err(VoiceError::Failed("speech".into())),
                }
            }
            std::future::pending().await
        })
    }
}

impl Drop for Speech {
    fn drop(&mut self) {
        self.driver.retired.lock().unwrap().push(self.reply.clone());
    }
}

#[derive(Default)]
struct WireLog {
    /// (connection, reply id) for each metadata/PCM pair.
    audio: Vec<(u64, String)>,
    conversation_ids: Vec<String>,
    receipts: Vec<FrameReceipt>,
    terminal: Vec<(u64, String, ListenerOutcome)>,
}

#[derive(Clone, Default)]
struct Wire(Arc<Mutex<WireLog>>);

impl ListenerWire for Wire {
    fn send_audio(
        &mut self,
        receipt: FrameReceipt,
        frames: [WsFrame; 2],
    ) -> Result<(), WsSendRefused> {
        let WsFrame::Text(metadata) = &frames[0] else {
            panic!("metadata comes first");
        };
        let metadata: Value = serde_json::from_str(metadata).unwrap();
        let mut log = self.0.lock().unwrap();
        log.audio.push((
            receipt.listener().connection().get(),
            metadata["reply_id"].as_str().unwrap().to_owned(),
        ));
        log.conversation_ids
            .push(metadata["conversation_id"].as_str().unwrap().to_owned());
        log.receipts.push(receipt);
        Ok(())
    }

    fn finish(&mut self, listener: Listener, reply_id: &str, outcome: ListenerOutcome) {
        self.0.lock().unwrap().terminal.push((
            listener.connection().get(),
            reply_id.into(),
            outcome,
        ));
    }
}

impl Wire {
    fn audio(&self) -> Vec<(u64, String)> {
        self.0.lock().unwrap().audio.clone()
    }

    fn terminal(&self) -> Vec<(u64, String, ListenerOutcome)> {
        self.0.lock().unwrap().terminal.clone()
    }

    /// The transport reports every queued pair written.
    fn acknowledge(&self, voice: &AttachedSpeech) {
        let receipts = std::mem::take(&mut self.0.lock().unwrap().receipts);
        for receipt in receipts {
            voice.written(receipt);
        }
    }
}

struct Fixture {
    voice: Arc<AttachedSpeech>,
    driver: Arc<Driver>,
    wire: Wire,
}

impl Fixture {
    fn new() -> Self {
        let driver = Arc::new(Driver::default());
        let wire = Wire::default();
        let voice = Arc::new(AttachedSpeech::new(
            {
                let driver = Arc::clone(&driver);
                move |session, reply, audio| {
                    driver
                        .started
                        .lock()
                        .unwrap()
                        .push((session.to_owned(), reply.to_owned()));
                    let (steps_tx, steps) = mpsc::unbounded_channel();
                    driver
                        .steps
                        .lock()
                        .unwrap()
                        .insert(reply.to_owned(), steps_tx);
                    Some(Box::new(Speech {
                        reply: reply.to_owned(),
                        audio,
                        steps,
                        driver: Arc::clone(&driver),
                    }))
                }
            },
            wire.clone(),
        ));
        Self {
            voice,
            driver,
            wire,
        }
    }

    /// A connection focused on `session` with speech on.
    async fn listen(&self, connection: u64, session: &str) {
        self.voice.focus(id(connection), Some(session));
        self.voice.set_speech(id(connection), session, true).await;
    }

    fn speak(&self, session: &str, reply: &str, text: &str) -> JoinHandle<Result<(), VoiceError>> {
        let voice = Arc::clone(&self.voice);
        let (session, reply, text) = (session.to_owned(), reply.to_owned(), text.to_owned());
        tokio::spawn(async move { voice.speak_final_reply(&session, &reply, &text).await })
    }

    /// Speak one chunk of `reply` and acknowledge its writes.
    async fn chunk(&self, reply: &str) -> Vec<u64> {
        let before = self.wire.audio().len();
        self.driver.step(reply, Step::Chunk).await;
        self.wire.acknowledge(&self.voice);
        self.wire.audio()[before..]
            .iter()
            .map(|(connection, _)| *connection)
            .collect()
    }
}

const fn id(connection: u64) -> WsConnectionId {
    WsConnectionId::new(connection)
}

async fn settled(task: JoinHandle<Result<(), VoiceError>>) -> Result<(), VoiceError> {
    timeout(TEST_BOUND, task)
        .await
        .expect("speech must settle")
        .unwrap()
}

#[tokio::test]
async fn speech_is_off_until_a_listener_turns_it_on() {
    let fixture = Fixture::new();
    fixture.voice.focus(id(1), Some("session"));
    assert!(!fixture.voice.is_voice_mode("session"));
    settled(fixture.speak("session", "unheard", "Nobody is listening."))
        .await
        .unwrap();
    assert!(
        fixture.driver.started().is_empty(),
        "no synthesis with speech off"
    );

    fixture.voice.set_speech(id(1), "session", true).await;
    assert!(fixture.voice.is_voice_mode("session"));
    let speaking = fixture.speak("session", "reply", "Hello there.");
    assert_eq!(fixture.chunk("reply").await, [1]);
    fixture.driver.step("reply", Step::Finish).await;
    settled(speaking).await.unwrap();
    assert_eq!(
        fixture.driver.started(),
        [("session".to_owned(), "reply".to_owned())]
    );
    assert_eq!(
        *fixture.driver.fed.lock().unwrap(),
        [("reply".to_owned(), "Hello there.".to_owned())]
    );
    assert_eq!(
        fixture.wire.terminal(),
        [(1, "reply".to_owned(), ListenerOutcome::Finished)]
    );
}

#[tokio::test]
async fn only_the_final_reply_is_spoken() {
    let fixture = Fixture::new();
    fixture.listen(1, "session").await;
    let message = json!({"id": "streamed", "role": "assistant", "content": "Working on it."});
    for complete in [false, true] {
        let observed =
            fixture
                .voice
                .feed_attached_session("session", message.as_object().unwrap(), complete);
        timeout(TEST_BOUND, observed)
            .await
            .expect("observing must settle")
            .unwrap();
        assert!(
            fixture.driver.started().is_empty(),
            "streamed messages are not spoken"
        );
    }
    let speaking = fixture.speak("session", "final", "Done.");
    fixture.driver.step("final", Step::Finish).await;
    settled(speaking).await.unwrap();
    assert_eq!(
        fixture.driver.started(),
        [("session".to_owned(), "final".to_owned())]
    );
}

#[tokio::test]
async fn voice_mode_follows_enabled_bound_and_pinned_listeners() {
    let fixture = Fixture::new();
    let voice = &fixture.voice;
    fixture.listen(1, "first").await;
    assert!(voice.is_voice_mode("first"));
    assert!(!voice.is_voice_mode("second"));
    voice.focus(id(1), Some("second"));
    assert!(!voice.is_voice_mode("first"), "focused elsewhere");
    assert!(voice.is_voice_mode("second"));
    voice.set_pinned(id(1), true);
    voice.focus(id(1), Some("first"));
    assert!(voice.is_voice_mode("second"), "a pin ignores focus");
    assert!(!voice.is_voice_mode("first"));
    voice.set_speech(id(1), "second", false).await;
    assert!(!voice.is_voice_mode("second"));
}

#[tokio::test]
async fn one_listener_turning_off_keeps_the_others_audio() {
    let fixture = Fixture::new();
    fixture.listen(1, "session").await;
    fixture.listen(2, "session").await;
    let speaking = fixture.speak("session", "reply", "Two people listen.");
    let mut heard = fixture.chunk("reply").await;
    heard.sort_unstable();
    assert_eq!(heard, [1, 2]);

    fixture.voice.set_speech(id(1), "session", false).await;
    assert_eq!(fixture.chunk("reply").await, [2]);
    assert!(fixture.driver.retired().is_empty(), "synthesis continues");
    fixture.driver.step("reply", Step::Finish).await;
    settled(speaking).await.unwrap();
    assert_eq!(
        fixture.wire.terminal(),
        [(2, "reply".to_owned(), ListenerOutcome::Finished)]
    );

    // The last listener turning off retires the reply's speech.
    let speaking = fixture.speak("session", "second", "Only one listens.");
    assert_eq!(fixture.chunk("second").await, [2]);
    timeout(
        TEST_BOUND,
        fixture.voice.set_speech(id(2), "session", false),
    )
    .await
    .expect("turning off must settle");
    assert!(fixture.driver.retired().contains(&"second".to_owned()));
    settled(speaking).await.unwrap();
    assert_eq!(fixture.wire.audio().len(), 4, "no audio after off");
}

/// Listener 1 speaks `current` on session A, then focus moves it to B.
async fn moving(fixture: &Fixture) -> JoinHandle<Result<(), VoiceError>> {
    fixture.listen(1, "session-a").await;
    let current = fixture.speak("session-a", "current", "First reply.");
    assert!(fixture.chunk("current").await.contains(&1));
    fixture.voice.focus(id(1), Some("session-b"));
    assert!(fixture.voice.is_voice_mode("session-a"));
    assert!(
        fixture.voice.is_voice_mode("session-b"),
        "a pending move counts"
    );
    current
}

#[tokio::test]
async fn focus_mid_reply_finishes_it_then_speaks_the_newest_held_reply() {
    let fixture = Fixture::new();
    fixture.listen(2, "session-b").await;
    let current = moving(&fixture).await;

    // Listener 2 hears B's replies as usual; listener 1 keeps hearing A's.
    let older = fixture.speak("session-b", "older", "An older reply.");
    assert_eq!(fixture.chunk("older").await, [2]);
    fixture.driver.step("older", Step::Finish).await;
    settled(older).await.unwrap();
    let newest = fixture.speak("session-b", "newest", "The newest reply.");
    fixture.driver.step("newest", Step::Finish).await;
    settled(newest).await.unwrap();
    assert_eq!(fixture.chunk("current").await, [1]);

    fixture.driver.step("current", Step::Finish).await;
    fixture.driver.wait_started(4).await;
    assert_eq!(
        fixture.driver.started()[3],
        ("session-b".to_owned(), "newest".to_owned()),
        "only the newest held reply is spoken"
    );
    assert_eq!(
        fixture.chunk("newest").await,
        [1],
        "to the moved listener only"
    );
    fixture.driver.step("newest", Step::Finish).await;
    settled(current).await.unwrap();
    assert_eq!(
        fixture.driver.started().len(),
        4,
        "nothing older is replayed"
    );
}

#[tokio::test]
async fn a_failure_during_a_deferred_move_still_speaks_the_held_reply() {
    let fixture = Fixture::new();
    let current = moving(&fixture).await;
    settled(fixture.speak("session-b", "held", "Waiting reply."))
        .await
        .unwrap();
    assert_eq!(
        fixture.driver.started().len(),
        1,
        "held, not synthesized yet"
    );
    fixture.driver.step("current", Step::Fail).await;
    fixture.driver.wait_started(2).await;
    assert_eq!(fixture.chunk("held").await, [1]);
    fixture.driver.step("held", Step::Finish).await;
    assert!(settled(current).await.is_err());
    assert_eq!(
        fixture.wire.terminal(),
        [
            (1, "current".to_owned(), ListenerOutcome::Failed),
            (1, "held".to_owned(), ListenerOutcome::Finished),
        ]
    );
}

#[tokio::test]
async fn tts_stop_drops_the_current_reply_and_replies_held_for_that_session() {
    let fixture = Fixture::new();
    let current = moving(&fixture).await;
    settled(fixture.speak("session-b", "held", "Waiting reply."))
        .await
        .unwrap();
    timeout(TEST_BOUND, fixture.voice.stop("session-b"))
        .await
        .expect("stop must settle");
    fixture.driver.step("current", Step::Finish).await;
    settled(current).await.unwrap();
    assert_eq!(
        fixture.driver.started().len(),
        1,
        "the held reply was dropped"
    );

    // Stopping a session's current reply keeps the listener's speech on.
    let speaking = fixture.speak("session-b", "next", "Next reply.");
    assert_eq!(fixture.chunk("next").await, [1]);
    timeout(TEST_BOUND, fixture.voice.stop("session-b"))
        .await
        .expect("stop must settle");
    assert!(fixture.driver.retired().contains(&"next".to_owned()));
    settled(speaking).await.unwrap();
    assert!(fixture.voice.is_voice_mode("session-b"));
    let audio = fixture.wire.audio().len();
    let after = fixture.speak("session-b", "after", "After the stop.");
    assert_eq!(fixture.chunk("after").await, [1]);
    fixture.driver.step("after", Step::Finish).await;
    settled(after).await.unwrap();
    assert_eq!(fixture.wire.audio().len(), audio + 1);
}

#[tokio::test]
async fn disconnect_mid_reply_retires_only_that_listener() {
    let fixture = Fixture::new();
    fixture.listen(2, "session-a").await;
    let current = moving(&fixture).await;
    settled(fixture.speak("session-b", "held", "Waiting reply."))
        .await
        .unwrap();
    timeout(TEST_BOUND, fixture.voice.disconnect(id(1)))
        .await
        .expect("disconnect must settle");
    assert!(!fixture.voice.is_voice_mode("session-b"));
    assert!(
        fixture.voice.is_voice_mode("session-a"),
        "listener 2 remains"
    );
    assert_eq!(fixture.chunk("current").await, [2]);
    fixture.driver.step("current", Step::Finish).await;
    settled(current).await.unwrap();
    assert_eq!(fixture.driver.started().len(), 1, "no held reply speaks");

    // The last listener disconnecting retires the session's speech.
    let speaking = fixture.speak("session-a", "last", "Last reply.");
    assert_eq!(fixture.chunk("last").await, [2]);
    timeout(TEST_BOUND, fixture.voice.disconnect(id(2)))
        .await
        .expect("disconnect must settle");
    assert!(fixture.driver.retired().contains(&"last".to_owned()));
    settled(speaking).await.unwrap();
    assert!(!fixture.voice.is_voice_mode("session-a"));
}

#[tokio::test]
async fn disable_returns_after_a_speaking_reply_is_retired() {
    // The owner's release broadcasts idle next, so no speech may outlive it.
    let fixture = Fixture::new();
    fixture.listen(1, "session").await;
    let speaking = fixture.speak("session", "reply", "Spoken.");
    assert_eq!(fixture.chunk("reply").await, [1]);
    timeout(TEST_BOUND, fixture.voice.disable("session"))
        .await
        .expect("disable must settle");
    assert_eq!(fixture.driver.retired(), ["reply"]);
    settled(speaking).await.unwrap();
}

/// How long a held retirement waits before finishing on its own.
const HOLD: Duration = Duration::from_secs(1);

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
        Box::pin(std::future::pending())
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
    let started = Arc::new(AtomicBool::new(false));
    let voice = Arc::new(AttachedSpeech::new(
        {
            let retired = Arc::clone(&retired);
            let started = Arc::clone(&started);
            let entered = Mutex::new(entered_tx);
            move |_session, _reply, _audio| {
                started.store(true, Ordering::SeqCst);
                Some(Box::new(HeldRetirement {
                    entered: entered.lock().unwrap().clone(),
                    hold: Arc::clone(&hold),
                    retired: Arc::clone(&retired),
                }))
            }
        },
        Wire::default(),
    ));
    voice.focus(id(1), Some("session"));
    voice.set_speech(id(1), "session", true).await;
    let speaking = tokio::spawn({
        let voice = Arc::clone(&voice);
        async move { voice.speak_final_reply("session", "reply", "partial").await }
    });
    timeout(TEST_BOUND, async {
        while !started.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("speech must start");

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
    settled(speaking).await.unwrap();
}

#[tokio::test]
async fn a_dropped_disable_still_retires_before_another_cancellation_returns() {
    // A handler future can be dropped mid-disable; its retirement must still
    // finish before any other cancellation announces idle.
    let fixture = Fixture::new();
    fixture.listen(1, "session").await;
    let speaking = fixture.speak("session", "reply", "Spoken.");
    assert_eq!(fixture.chunk("reply").await, [1]);
    // Poll disable once: it cancels, then waits on the speaking reply. Drop it there.
    tokio::select! {
        biased;
        () = fixture.voice.disable("session") => panic!("the speaking reply holds its lock"),
        () = std::future::ready(()) => {}
    }
    timeout(TEST_BOUND, fixture.voice.stop("session"))
        .await
        .expect("stop must settle");
    assert_eq!(fixture.driver.retired(), ["reply"]);
    settled(speaking).await.unwrap();
}

/// After `current` ended, the moved listener hears a fresh reply on B at once.
async fn hears_fresh_reply_on_b(fixture: &Fixture, started_before: usize) {
    let fresh = fixture.speak("session-b", "fresh", "A fresh reply.");
    fixture.driver.wait_started(started_before + 1).await;
    assert_eq!(
        fixture.driver.started()[started_before],
        ("session-b".to_owned(), "fresh".to_owned()),
        "the held reply never speaks"
    );
    assert_eq!(
        fixture.chunk("fresh").await,
        [1],
        "the listener is not stuck"
    );
    fixture.driver.step("fresh", Step::Finish).await;
    settled(fresh).await.unwrap();
}

#[tokio::test]
async fn releasing_the_target_session_drops_the_reply_held_for_it() {
    // A cleared or deleted session's reply must not speak after its owner
    // announced idle.
    let fixture = Fixture::new();
    let current = moving(&fixture).await;
    settled(fixture.speak("session-b", "held", "Waiting reply."))
        .await
        .unwrap();
    timeout(TEST_BOUND, fixture.voice.disable("session-b"))
        .await
        .expect("disable must settle");
    fixture.driver.step("current", Step::Finish).await;
    settled(current).await.unwrap();
    assert_eq!(
        fixture.driver.started().len(),
        1,
        "the held reply was dropped"
    );
    hears_fresh_reply_on_b(&fixture, 1).await;
}

#[tokio::test]
async fn deactivation_drops_held_replies() {
    let fixture = Fixture::new();
    let current = moving(&fixture).await;
    settled(fixture.speak("session-b", "held", "Waiting reply."))
        .await
        .unwrap();
    fixture.voice.drain();
    settled(current).await.unwrap();
    assert_eq!(
        fixture.driver.started().len(),
        1,
        "the held reply was dropped"
    );
    assert!(fixture.driver.retired().contains(&"current".to_owned()));
    hears_fresh_reply_on_b(&fixture, 1).await;
}

#[tokio::test]
async fn a_dropped_speaker_abandons_its_due_reply_instead_of_replaying_it_later() {
    // The caller of a reply can be dropped mid-reply; the reply held for the
    // moving listener must neither linger nor speak later as a stale reply.
    let fixture = Fixture::new();
    let current = moving(&fixture).await;
    settled(fixture.speak("session-b", "held", "Waiting reply."))
        .await
        .unwrap();
    current.abort();
    assert!(timeout(TEST_BOUND, current).await.unwrap().is_err());
    assert!(fixture.driver.retired().contains(&"current".to_owned()));
    assert_eq!(
        fixture.driver.started().len(),
        1,
        "the held reply was dropped"
    );
    hears_fresh_reply_on_b(&fixture, 1).await;
}

#[tokio::test]
async fn a_second_final_reply_waits_and_is_then_spoken_in_full() {
    let fixture = Fixture::new();
    fixture.listen(1, "session").await;
    let first = fixture.speak("session", "first", "First reply.");
    assert_eq!(fixture.chunk("first").await, [1]);
    // Drive the second reply inline while the first is held: every poll must
    // leave it pending, with no speech started for it.
    let mut second = std::pin::pin!(fixture.voice.speak_final_reply(
        "session",
        "second",
        "Second reply."
    ));
    for _ in 0..64 {
        tokio::select! {
            biased;
            _ = &mut second => panic!("the second reply finished while the first speaks"),
            () = std::future::ready(()) => {}
        }
    }
    assert_eq!(fixture.driver.started().len(), 1, "one reply at a time");
    let (spoken, ()) = tokio::join!(timeout(TEST_BOUND, second), async {
        fixture.driver.step("first", Step::Finish).await;
        settled(first).await.unwrap();
        fixture.driver.wait_started(2).await;
        assert_eq!(fixture.chunk("second").await, [1]);
        fixture.driver.step("second", Step::Finish).await;
    });
    spoken.expect("speech must settle").unwrap();
    assert_eq!(
        fixture.wire.terminal(),
        [
            (1, "first".to_owned(), ListenerOutcome::Finished),
            (1, "second".to_owned(), ListenerOutcome::Finished),
        ]
    );
}

/// A rendered message as the transcript processor announces it: `content` joins every text.
fn rendered(id: &str, role: &str, blocks: &[Option<&str>]) -> Value {
    let texts: Vec<_> = blocks.iter().copied().flatten().collect();
    let blocks: Vec<_> = blocks
        .iter()
        .map(|text| match text {
            Some(text) => json!({"type": "text", "content": text}),
            None => json!({"type": "tool_chain", "content": null}),
        })
        .collect();
    json!({"id": id, "role": role, "content": texts.join(" "), "content_blocks": blocks})
}

impl Fixture {
    async fn announce(&self, session: &str, message: Value) {
        let message = message.as_object().unwrap();
        self.voice
            .feed_attached_session(session, message, true)
            .await
            .unwrap();
    }

    async fn reply(&self, session: &str, id: &str, text: &str) {
        self.announce(session, rendered(id, "assistant", &[Some(text)]))
            .await;
    }

    /// Runs one more ordinary turn and requires its reply to be the only one started,
    /// so an earlier reply that was wrongly kept shows up before it.
    async fn next_turn_is_the_first_heard(&self, session: &str) {
        self.reply(session, "fresh", "Fresh reply.").await;
        self.voice.finish_turn(session, true);
        self.driver.wait_started(1).await;
        self.driver.step("fresh", Step::Finish).await;
        assert_eq!(
            self.driver.started(),
            [(session.to_owned(), "fresh".to_owned())]
        );
    }

    async fn wait_retired(&self, replies: &[&str]) {
        timeout(TEST_BOUND, async {
            while self.driver.retired().len() < replies.len() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("speech must be dropped");
        assert_eq!(self.driver.retired(), replies);
    }
}

#[tokio::test]
async fn queued_chat_reply_uses_its_conversation_id_and_only_its_session_listeners() {
    let fixture = Fixture::new();
    fixture.listen(1, "chat-session").await;
    fixture.listen(2, "other-session").await;
    fixture.voice.queue_chat_reply(
        "chat-session",
        "web-conversation",
        "chat-reply",
        "Scripted reply.",
    );
    fixture.driver.wait_started(1).await;
    assert_eq!(fixture.chunk("chat-reply").await, [1]);
    assert_eq!(
        fixture.wire.0.lock().unwrap().conversation_ids,
        ["web-conversation"]
    );
    fixture.voice.stop("chat-session").await;
    fixture.wait_retired(&["chat-reply"]).await;
}

#[tokio::test]
async fn a_queued_chat_reply_leaves_the_terminal_reply_for_terminal_stop() {
    let fixture = Fixture::new();
    fixture.listen(1, "session").await;
    fixture
        .reply("session", "terminal", "Held terminal reply.")
        .await;

    fixture
        .voice
        .queue_chat_reply("session", "web-conversation", "chat", "Chat reply.");
    fixture.driver.wait_started(1).await;
    fixture.driver.step("chat", Step::Finish).await;

    fixture.voice.finish_turn("session", true);
    fixture.driver.wait_started(2).await;
    fixture.driver.step("terminal", Step::Finish).await;
    assert_eq!(
        fixture.driver.started(),
        [
            ("session".to_owned(), "chat".to_owned()),
            ("session".to_owned(), "terminal".to_owned()),
        ]
    );
}

#[tokio::test]
async fn a_finished_turn_speaks_only_its_last_text_and_only_once() {
    let fixture = Fixture::new();
    fixture.listen(1, "session").await;
    let turn = [Some("Let me check."), None, Some("All done.")];
    fixture
        .announce("session", rendered("turn", "assistant", &turn))
        .await;
    fixture.voice.finish_turn("session", true);
    fixture.driver.wait_started(1).await;
    fixture.driver.step("turn", Step::Finish).await;
    fixture.voice.finish_turn("session", true);
    fixture.reply("session", "next", "Next reply.").await;
    fixture.voice.finish_turn("session", true);
    fixture.driver.wait_started(2).await;
    fixture.driver.step("next", Step::Finish).await;
    assert_eq!(
        *fixture.driver.fed.lock().unwrap(),
        [
            ("turn".to_owned(), "All done.".to_owned()),
            ("next".to_owned(), "Next reply.".to_owned()),
        ]
    );
}

#[tokio::test]
async fn a_turn_without_text_never_speaks_the_previous_turns_reply() {
    let fixture = Fixture::new();
    fixture.listen(1, "session").await;
    // An interrupted turn has no Stop, so nothing took its message.
    fixture.reply("session", "stale", "Interrupted.").await;
    fixture
        .announce("session", rendered("ask", "user", &[Some("Go on.")]))
        .await;
    fixture
        .announce("session", rendered("tools", "assistant", &[None]))
        .await;
    fixture.voice.finish_turn("session", true);
    fixture.next_turn_is_the_first_heard("session").await;
}

#[tokio::test]
async fn a_failed_flush_speaks_nothing_then_or_later() {
    let fixture = Fixture::new();
    fixture.listen(1, "session").await;
    fixture.reply("session", "unflushed", "Unconfirmed.").await;
    fixture.voice.finish_turn("session", false);
    fixture.voice.finish_turn("session", true);
    fixture.next_turn_is_the_first_heard("session").await;
}

#[tokio::test]
async fn a_reply_from_before_speech_was_turned_on_is_not_spoken() {
    let fixture = Fixture::new();
    fixture.reply("session", "unheard", "Nobody listens.").await;
    fixture.listen(1, "session").await;
    fixture.voice.finish_turn("session", true);
    fixture.next_turn_is_the_first_heard("session").await;
}

#[tokio::test]
async fn releasing_a_session_ends_its_turn_reply_and_forgets_the_next() {
    let fixture = Fixture::new();
    fixture.listen(1, "session").await;
    fixture.reply("session", "speaking", "Still going.").await;
    fixture.voice.finish_turn("session", true);
    fixture.driver.wait_started(1).await;
    fixture.reply("session", "waiting", "Not yet taken.").await;
    fixture.voice.release("session");
    fixture.wait_retired(&["speaking"]).await;
    fixture.voice.finish_turn("session", true);
    fixture.reply("session", "fresh", "Fresh reply.").await;
    fixture.voice.finish_turn("session", true);
    fixture.driver.wait_started(2).await;
    assert_eq!(
        fixture.driver.started()[1],
        ("session".to_owned(), "fresh".to_owned())
    );
}

#[tokio::test]
async fn daemon_stop_ends_a_turn_reply() {
    let fixture = Fixture::new();
    fixture.listen(1, "session").await;
    fixture.reply("session", "speaking", "Still going.").await;
    fixture.voice.finish_turn("session", true);
    fixture.driver.wait_started(1).await;
    fixture.voice.drain();
    fixture.wait_retired(&["speaking"]).await;
}
