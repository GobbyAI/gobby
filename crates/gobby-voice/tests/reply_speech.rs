//! Reply speech over a scripted local speech engine; no model files.

#![cfg(unix)]

use std::fmt::Write as _;
use std::num::NonZeroUsize;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command as ProcessCommand, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use futures_util::StreamExt;
use gobby_core::child::{ChildSpec, OwnerLoss};
use gobby_voice::attached::ReplySpeech;
use gobby_voice::crane::CraneSettings;
use gobby_voice::engine::{LocalSpeechPaths, SpeechEngine};
use gobby_voice::local_engine::{EngineLimits, LocalEngine};
use gobby_voice::reply_speech::{EngineSpeech, ReplyAudio, SpeechOutcome, SpeechVoice};
use gobby_voice_wire::{
    Command, Event, FailureClass, MAX_FRAME_BYTES, PROTOCOL_VERSION, read_command, write_command,
    write_event,
};
use tempfile::TempDir;
use tokio::sync::Mutex;
use tokio::time::{advance, pause, resume, sleep, timeout};

const RATE: u32 = 24_000;
const TEST_BOUND: Duration = Duration::from_secs(8);
const STARTUP: Duration = Duration::from_secs(2);
const FIRST_PCM: &[u8] = &[1, 0];
const SECOND_PCM: &[u8] = &[2, 0];
const REFERENCE_WAV: &str = "fixture-reference.wav";
const REFERENCE_TEXT: &str = "fixture reference transcript";
const HANG: &str = "exec /bin/sleep 30\n";

#[derive(Debug, PartialEq, Eq)]
enum Heard {
    Audio(u32, Vec<u8>),
    Finish(SpeechOutcome),
}

#[derive(Clone, Default)]
struct Sink(Arc<StdMutex<Vec<Heard>>>);

impl Sink {
    fn heard(&self) -> Vec<Heard> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }

    async fn wait_for(&self, count: usize) {
        let reached = timeout(TEST_BOUND, async {
            while self.0.lock().unwrap().len() < count {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(
            reached.is_ok(),
            "expected {count} sink events, heard {:?}",
            self.0.lock().unwrap()
        );
    }
}

impl ReplyAudio for Sink {
    fn audio(&mut self, sample_rate: u32, pcm: &[u8]) {
        self.0
            .lock()
            .unwrap()
            .push(Heard::Audio(sample_rate, pcm.to_vec()));
    }

    fn finish(&mut self, outcome: SpeechOutcome) {
        self.0.lock().unwrap().push(Heard::Finish(outcome));
    }
}

struct FakeEngine {
    dir: TempDir,
    script: String,
}

impl FakeEngine {
    fn new(body: &str) -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
            script: format!("printf '%s' \"$$\" > child.pid\n{body}"),
        }
    }

    fn speech_paths(&self, executable: bool, weights: bool) -> LocalSpeechPaths {
        let path = self.dir.path().join("fake-gvoice");
        if executable {
            let script = format!(
                "#!/bin/sh\ncd \"$(dirname \"$0\")\" || exit 1\nprintf 'start\\n' >> starts\n{}",
                self.script
            );
            std::fs::write(&path, script).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let models = self.dir.path().join("models");
        std::fs::create_dir(&models).unwrap();
        if weights {
            std::fs::write(models.join("model.safetensors"), b"fake weights").unwrap();
        }
        LocalSpeechPaths::new(path, models)
    }

    async fn start(&self) -> Arc<Mutex<LocalEngine>> {
        self.start_with(NonZeroUsize::MIN).await
    }

    async fn start_with(&self, queue_capacity: NonZeroUsize) -> Arc<Mutex<LocalEngine>> {
        let spec = ChildSpec::new("/bin/sh", self.dir.path()).args(["-c", self.script.as_str()]);
        let engine = timeout(
            TEST_BOUND,
            LocalEngine::start(
                spec,
                OwnerLoss::Survive,
                EngineLimits {
                    startup: STARTUP,
                    reply: TEST_BOUND,
                    shutdown: Duration::from_millis(500),
                    reap: STARTUP,
                    queue_capacity,
                },
            ),
        )
        .await
        .expect("startup must settle")
        .expect("child sent Ready");
        Arc::new(Mutex::new(engine))
    }

    fn child_running(&self) -> bool {
        let pid = std::fs::read_to_string(self.dir.path().join("child.pid")).unwrap();
        ProcessCommand::new("/bin/kill")
            .args(["-0", &pid])
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success()
    }

    async fn wait_reaped(&self) {
        timeout(TEST_BOUND, async {
            while self.child_running() {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("child must be reaped");
    }

    async fn command(&self, name: &str) -> Option<Command> {
        let bytes = std::fs::read(self.dir.path().join(name)).unwrap();
        read_command(&mut bytes.as_slice()).await.unwrap()
    }

    async fn join(&self, engine: Arc<Mutex<LocalEngine>>) {
        let engine = Arc::into_inner(engine)
            .expect("speech released the engine")
            .into_inner();
        assert_eq!(
            timeout(TEST_BOUND, engine.shutdown()).await.unwrap(),
            Ok(())
        );
        assert_eq!(
            self.command("shutdown.frame").await,
            Some(Command::Shutdown)
        );
    }
}

fn speak(id: u64, text: &str) -> Command {
    Command::Speak {
        id,
        text: text.into(),
        reference_wav: REFERENCE_WAV.into(),
        reference_text: REFERENCE_TEXT.into(),
    }
}

async fn send_frame(event: Event) -> String {
    let mut encoded = Vec::new();
    write_event(&mut encoded, &event).await.unwrap();
    let mut escaped = String::new();
    for byte in encoded {
        write!(escaped, "\\{byte:03o}").unwrap();
    }
    format!("printf '{escaped}'\n")
}

async fn read_frame(command: &Command, name: &str) -> String {
    let mut bytes = Vec::new();
    write_command(&mut bytes, command).await.unwrap();
    format!("/bin/dd bs=1 count={} >{name} 2>/dev/null\n", bytes.len())
}

async fn ready() -> String {
    send_frame(Event::Ready {
        protocol: PROTOCOL_VERSION,
        sample_rate: RATE,
    })
    .await
}

async fn spoken(id: u64, text: &str, name: &str, pcm: &[u8]) -> String {
    read_frame(&speak(id, text), name).await
        + &send_frame(Event::Pcm {
            id,
            samples: pcm.to_vec(),
        })
        .await
        + &send_frame(Event::Done { id }).await
}

async fn shutdown() -> String {
    read_frame(&Command::Shutdown, "shutdown.frame").await
}

fn voice() -> Arc<SpeechVoice> {
    Arc::new(SpeechVoice {
        reference_wav: REFERENCE_WAV.into(),
        reference_text: REFERENCE_TEXT.into(),
        max_chunk_chars: 180,
    })
}

fn speech(engine: &Arc<Mutex<LocalEngine>>, sink: &Sink) -> EngineSpeech {
    EngineSpeech::new(engine.clone(), voice(), Box::new(sink.clone()))
}

async fn flush(speech: &mut EngineSpeech) -> Result<(), String> {
    timeout(TEST_BOUND, speech.flush())
        .await
        .expect("flush must settle")
        .map_err(|error| error.to_string())
}

fn selection_settings() -> CraneSettings {
    CraneSettings::new("http://127.0.0.1:1", REFERENCE_WAV, REFERENCE_TEXT)
}

const LOCAL_UNPROVISIONED: Option<&str> = Some("Local speech engine is not provisioned");

fn local_refusal(executable: bool, weights: bool) -> Option<String> {
    let fake = FakeEngine::new("exit 1\n");
    let paths = fake.speech_paths(executable, weights);
    let error = paths.select("local", selection_settings()).err();
    assert!(!fake.dir.path().join("starts").exists());
    error.map(|error| error.to_string())
}

#[test]
fn selected_local_speech_refuses_missing_executable() {
    assert_eq!(local_refusal(false, true).as_deref(), LOCAL_UNPROVISIONED);
}

#[test]
fn selected_local_speech_refuses_missing_weights() {
    assert_eq!(local_refusal(true, false).as_deref(), LOCAL_UNPROVISIONED);
}

#[test]
fn selected_local_speech_refuses_both_paths_missing() {
    assert_eq!(local_refusal(false, false).as_deref(), LOCAL_UNPROVISIONED);
}

#[test]
fn selected_local_speech_refuses_an_empty_reference_transcript() {
    let fake = FakeEngine::new("exit 1\n");
    let paths = fake.speech_paths(true, true);
    let settings = CraneSettings::new("http://127.0.0.1:1", REFERENCE_WAV, " \t");

    let result = paths.select("local", settings);

    assert!(
        result.is_err(),
        "local cloning requires a nonempty transcript"
    );
    assert!(!fake.dir.path().join("starts").exists());
}

async fn expect_local_pcm(engine: &dyn SpeechEngine, sentence: &str, pcm: &[u8]) {
    let mut chunks = timeout(TEST_BOUND, engine.synthesize(sentence))
        .await
        .expect("synthesis starts within the test bound")
        .expect("fake engine accepts synthesis");
    let chunk = timeout(TEST_BOUND, chunks.next())
        .await
        .expect("first PCM arrives within the test bound")
        .expect("fake engine sends PCM")
        .expect("PCM obeys the stream contract");
    assert_eq!(chunk.sample_rate, RATE);
    assert_eq!(chunk.pcm.as_ref(), pcm);
    assert!(timeout(TEST_BOUND, chunks.next()).await.unwrap().is_none());
}

#[tokio::test]
async fn selected_local_speech_starts_once_and_streams_pcm() {
    let script = ready().await
        + &spoken(1, "First sentence.", "one.frame", FIRST_PCM).await
        + &spoken(2, "Second sentence.", "two.frame", SECOND_PCM).await
        + &shutdown().await;
    let fake = FakeEngine::new(&script);
    let paths = fake.speech_paths(true, true);
    let engine = paths
        .select("local", selection_settings())
        .expect("both local paths select the fake speech engine");
    expect_local_pcm(&*engine, "First sentence.", FIRST_PCM).await;
    expect_local_pcm(&*engine, "Second sentence.", SECOND_PCM).await;
    assert_eq!(
        fake.command("one.frame").await,
        Some(speak(1, "First sentence."))
    );
    assert_eq!(
        fake.command("two.frame").await,
        Some(speak(2, "Second sentence."))
    );
    assert_eq!(
        std::fs::read_to_string(fake.dir.path().join("starts")).unwrap(),
        "start\n"
    );
    timeout(TEST_BOUND, engine.unload()).await.unwrap();
    fake.wait_reaped().await;
}

#[tokio::test]
async fn selected_local_speech_cancels_one_reply_and_reuses_the_child() {
    let starts = cancel_during_reply([Event::Failed {
        id: 1,
        class: FailureClass::Cancelled,
    }])
    .await;
    assert_eq!(starts, "start\n");
}

#[tokio::test]
async fn selected_local_speech_discards_pcm_racing_with_cancel() {
    let starts = cancel_during_reply([
        Event::Pcm {
            id: 1,
            samples: FIRST_PCM.to_vec(),
        },
        Event::Done { id: 1 },
    ])
    .await;
    assert_eq!(starts, "start\n");
}

async fn cancel_during_reply(terminal: impl IntoIterator<Item = Event>) -> String {
    let cancel = Command::Cancel { id: 1 };
    let mut after_cancel = String::new();
    for event in terminal {
        after_cancel.push_str(&send_frame(event).await);
    }
    let script = ready().await
        + &read_frame(&speak(1, "First sentence."), "one.frame").await
        + &send_frame(Event::Pcm {
            id: 1,
            samples: FIRST_PCM.to_vec(),
        })
        .await
        + &read_frame(&cancel, "cancel.frame").await
        + &after_cancel
        + &spoken(2, "Next sentence.", "two.frame", SECOND_PCM).await
        + &shutdown().await;
    let fake = FakeEngine::new(&script);
    let engine = fake
        .speech_paths(true, true)
        .select("local", selection_settings())
        .expect("fixture paths select local speech");
    let mut first = engine.synthesize("First sentence.").await.unwrap();
    let chunk = timeout(TEST_BOUND, first.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(chunk.pcm.as_ref(), FIRST_PCM);

    drop(first);
    expect_local_pcm(&*engine, "Next sentence.", SECOND_PCM).await;

    assert_eq!(fake.command("cancel.frame").await, Some(cancel));
    assert_eq!(
        fake.command("two.frame").await,
        Some(speak(2, "Next sentence."))
    );
    timeout(TEST_BOUND, engine.unload()).await.unwrap();
    fake.wait_reaped().await;
    std::fs::read_to_string(fake.dir.path().join("starts")).unwrap()
}

#[tokio::test]
async fn selected_local_speech_reaps_and_restarts_after_unacknowledged_cancel() {
    let cancel = Command::Cancel { id: 1 };
    let usable_child = spoken(1, "Next sentence.", "two.frame", SECOND_PCM).await;
    let script = ready().await
        + "if [ -f first-start ]; then\n"
        + &usable_child
        + &shutdown().await
        + "exit 0\nfi\n: > first-start\n"
        + &read_frame(&speak(1, "First sentence."), "one.frame").await
        + &send_frame(Event::Pcm {
            id: 1,
            samples: FIRST_PCM.to_vec(),
        })
        .await
        + &read_frame(&cancel, "cancel.frame").await
        + HANG;
    let fake = FakeEngine::new(&script);
    let engine = fake
        .speech_paths(true, true)
        .select("local", selection_settings())
        .expect("fixture paths select local speech");
    let mut first = engine.synthesize("First sentence.").await.unwrap();
    let chunk = timeout(TEST_BOUND, first.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(chunk.pcm.as_ref(), FIRST_PCM);
    let first_pid = std::fs::read_to_string(fake.dir.path().join("child.pid")).unwrap();

    drop(first);
    expect_local_pcm(&*engine, "Next sentence.", SECOND_PCM).await;

    assert_ne!(
        std::fs::read_to_string(fake.dir.path().join("child.pid")).unwrap(),
        first_pid
    );
    let still_running = ProcessCommand::new("/bin/kill")
        .args(["-0", &first_pid])
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .success();
    assert!(!still_running, "the unresponsive child must be reaped");
    assert_eq!(
        std::fs::read_to_string(fake.dir.path().join("starts")).unwrap(),
        "start\nstart\n"
    );
    timeout(TEST_BOUND, engine.unload()).await.unwrap();
    fake.wait_reaped().await;
}

#[tokio::test]
async fn selected_local_speech_reuses_the_child_after_a_synthesis_failure() {
    let script = ready().await
        + &read_frame(&speak(1, "First sentence."), "one.frame").await
        + &send_frame(Event::Failed {
            id: 1,
            class: FailureClass::Synthesis,
        })
        .await
        + &spoken(2, "Next sentence.", "two.frame", SECOND_PCM).await
        + &shutdown().await;
    let fake = FakeEngine::new(&script);
    let engine = fake
        .speech_paths(true, true)
        .select("local", selection_settings())
        .expect("fixture paths select local speech");
    let mut first = engine.synthesize("First sentence.").await.unwrap();
    let result = timeout(TEST_BOUND, first.next()).await.unwrap().unwrap();
    assert!(
        result.is_err(),
        "the first reply reports the synthesis failure"
    );
    assert!(timeout(TEST_BOUND, first.next()).await.unwrap().is_none());

    expect_local_pcm(&*engine, "Next sentence.", SECOND_PCM).await;

    assert_eq!(
        fake.command("two.frame").await,
        Some(speak(2, "Next sentence."))
    );
    assert_eq!(
        std::fs::read_to_string(fake.dir.path().join("starts")).unwrap(),
        "start\n"
    );
    timeout(TEST_BOUND, engine.unload()).await.unwrap();
    fake.wait_reaped().await;
}

#[tokio::test]
async fn selected_local_speech_bounds_a_stalled_listener() {
    let cancel = Command::Cancel { id: 1 };
    let pcm = send_frame(Event::Pcm {
        id: 1,
        samples: FIRST_PCM.to_vec(),
    })
    .await;
    // Send more chunks than both bounded PCM queues can hold while the first
    // stream is open with no active reader. The child waits for explicit cancel.
    let script = ready().await
        + &read_frame(&speak(1, "First sentence."), "one.frame").await
        + &pcm.repeat(8)
        + &read_frame(&cancel, "cancel.frame").await
        + &send_frame(Event::Failed {
            id: 1,
            class: FailureClass::Cancelled,
        })
        .await
        + &spoken(2, "Next sentence.", "two.frame", SECOND_PCM).await
        + &shutdown().await;
    let fake = FakeEngine::new(&script);
    let engine = fake
        .speech_paths(true, true)
        .select("local", selection_settings())
        .expect("fixture paths select local speech");
    let mut stalled = engine.synthesize("First sentence.").await.unwrap();
    let chunk = timeout(TEST_BOUND, stalled.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(chunk.pcm.as_ref(), FIRST_PCM);

    for _ in 0..121 {
        advance_clock(Duration::from_secs(1)).await;
    }
    let observed = wait_for_command(&fake.dir.path().join("cancel.frame")).await;
    assert_eq!(observed, cancel, "backpressure must trigger cancel");

    expect_local_pcm(&*engine, "Next sentence.", SECOND_PCM).await;
    assert_eq!(
        fake.command("two.frame").await,
        Some(speak(2, "Next sentence."))
    );
    let terminal = timeout(TEST_BOUND, async {
        loop {
            match stalled.next().await {
                Some(Ok(chunk)) => assert_eq!(chunk.pcm.as_ref(), FIRST_PCM),
                terminal => break terminal,
            }
        }
    })
    .await
    .unwrap();
    assert!(
        matches!(terminal, Some(Err(_))),
        "truncated speech must report a terminal stream error"
    );
    assert!(timeout(TEST_BOUND, stalled.next()).await.unwrap().is_none());
    drop(stalled);
    timeout(TEST_BOUND, engine.unload()).await.unwrap();
    fake.wait_reaped().await;
}

async fn advance_clock(duration: Duration) {
    pause();
    advance(duration).await;
    resume();
}

#[tokio::test]
async fn selected_local_speech_refuses_unverified_cached_weights_before_spawn() {
    let fake = FakeEngine::new(&(ready().await + &shutdown().await));
    let paths = fake.speech_paths(true, true);
    assert_eq!(cached_warmup(&fake, paths).await, (true, false));
}

#[tokio::test]
async fn selected_local_speech_refuses_a_cached_weight_symlink_before_spawn() {
    let fake = FakeEngine::new(&(ready().await + &shutdown().await));
    let paths = fake.speech_paths(true, false);
    let outside_model = fake.dir.path().join("outside-model");
    std::fs::write(&outside_model, b"fixture outside cache").unwrap();
    std::os::unix::fs::symlink(&outside_model, paths.model_dir.join("model.safetensors")).unwrap();
    assert_eq!(cached_warmup(&fake, paths).await, (true, false));
}

async fn cached_warmup(fake: &FakeEngine, paths: LocalSpeechPaths) -> (bool, bool) {
    let refused = match paths.select("local", selection_settings()) {
        Ok(engine) => {
            let ready = timeout(TEST_BOUND, engine.ready()).await;
            timeout(TEST_BOUND, engine.unload())
                .await
                .expect("fixture engine unloads after the readiness probe");
            ready.expect("readiness probe completed").is_err()
        }
        Err(_) => true,
    };
    (refused, fake.dir.path().join("starts").exists())
}

#[tokio::test]
async fn selected_local_speech_unload_reaps_a_child_blocked_mid_speak_write() {
    // Consume only the frame header. Keep stdin open without reading the body.
    // The child exits on its own just after the unload bound, allowing RED to
    // reap it too without calling an external kill command.
    let script = ready().await
        + "/bin/dd bs=1 count=5 > speak.header 2>/dev/null || exit 1\n"
        + ": > speak.blocked\nexec /bin/sleep 10\n";
    let fake = FakeEngine::new(&script);
    let engine = fake
        .speech_paths(true, true)
        .select("local", selection_settings())
        .expect("fixture paths select local speech");
    let sentence = "x".repeat(MAX_FRAME_BYTES * 3 / 4);
    let stream = engine.synthesize(&sentence).await.unwrap();
    let blocked = fake.dir.path().join("speak.blocked");
    wait_for_fixture(async || blocked.exists().then_some(()))
        .await
        .expect("child started reading the Speak frame");
    let header = std::fs::read(fake.dir.path().join("speak.header")).unwrap();
    assert_eq!(header.len(), 5);
    let length = u32::from_be_bytes(header[..4].try_into().unwrap()) as usize;
    assert!((sentence.len()..=MAX_FRAME_BYTES).contains(&length));

    let unloaded = timeout(TEST_BOUND, engine.unload()).await;
    if unloaded.is_err() {
        timeout(TEST_BOUND, engine.unload())
            .await
            .expect("the fixture exits and the supervisor reaps it");
    }
    fake.wait_reaped().await;
    drop(stream);
    unloaded.expect("unload must interrupt the blocked Speak write and reap the child");
}

async fn wait_for_command(path: &Path) -> Command {
    wait_for_fixture(async || {
        let bytes = std::fs::read(path).ok()?;
        read_command(&mut bytes.as_slice()).await.ok().flatten()
    })
    .await
    .expect("backpressure must trigger cancel within the test bound")
}

async fn wait_for_fixture<T>(
    mut observe: impl AsyncFnMut() -> Option<T>,
) -> Result<T, tokio::time::error::Elapsed> {
    timeout(TEST_BOUND, async {
        loop {
            if let Some(observation) = observe().await {
                return observation;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
}

#[tokio::test]
async fn selected_local_speech_keeps_a_slow_active_listener() {
    let mut chunks = String::new();
    for sample in 1..=12_u8 {
        chunks.push_str(
            &send_frame(Event::Pcm {
                id: 1,
                samples: vec![sample, 0],
            })
            .await,
        );
    }
    let script = ready().await
        + &read_frame(&speak(1, "First sentence."), "one.frame").await
        + &chunks
        + &send_frame(Event::Done { id: 1 }).await
        + &shutdown().await;
    let fake = FakeEngine::new(&script);
    let engine = fake
        .speech_paths(true, true)
        .select("local", selection_settings())
        .expect("fixture paths select local speech");
    let mut stream = engine.synthesize("First sentence.").await.unwrap();
    for sample in 1..=12_u8 {
        let chunk = timeout(TEST_BOUND, stream.next())
            .await
            .expect("an active reader receives PCM within the test bound")
            .expect("the engine sends every chunk")
            .expect("the stall budget resets while the reader progresses");
        assert_eq!(chunk.pcm.as_ref(), &[sample, 0]);
        advance_clock(Duration::from_secs(30)).await;
    }
    assert!(timeout(TEST_BOUND, stream.next()).await.unwrap().is_none());
    timeout(TEST_BOUND, engine.unload()).await.unwrap();
    fake.wait_reaped().await;
    assert_eq!(
        fake.command("shutdown.frame").await,
        Some(Command::Shutdown)
    );
}

#[tokio::test]
async fn sentences_stream_to_the_sink_in_order() {
    let script = ready().await
        + &spoken(1, "First sentence.", "one.frame", FIRST_PCM).await
        + &spoken(2, "Second sentence.", "two.frame", SECOND_PCM).await
        + &shutdown().await;
    let fake = FakeEngine::new(&script);
    let engine = fake.start().await;
    let sink = Sink::default();
    let mut speech = speech(&engine, &sink);

    // A finished sentence is spoken while the reply is still streaming.
    speech.feed("First sentence. Sec").unwrap();
    sink.wait_for(1).await;
    assert_eq!(sink.heard(), [Heard::Audio(RATE, FIRST_PCM.to_vec())]);

    speech.feed("ond sentence. ").unwrap();
    assert_eq!(flush(&mut speech).await, Ok(()));
    assert_eq!(
        sink.heard(),
        [
            Heard::Audio(RATE, SECOND_PCM.to_vec()),
            Heard::Finish(SpeechOutcome::Finished),
        ]
    );
    drop(speech);
    assert_eq!(
        fake.command("one.frame").await,
        Some(speak(1, "First sentence."))
    );
    assert_eq!(
        fake.command("two.frame").await,
        Some(speak(2, "Second sentence."))
    );
    fake.join(engine).await;
}

#[tokio::test]
async fn inline_wrapper_tags_are_never_spoken() {
    // Python #18343: the closing tag lands alone in the flush buffer.
    let script = ready().await
        + &spoken(1, "The plan is simple.", "one.frame", FIRST_PCM).await
        + &shutdown().await;
    let fake = FakeEngine::new(&script);
    let engine = fake.start().await;
    let sink = Sink::default();
    let mut speech = speech(&engine, &sink);

    speech.feed("<proposed_plan>The plan is simple. ").unwrap();
    speech.feed("</proposed_plan>").unwrap();
    assert_eq!(flush(&mut speech).await, Ok(()));
    assert_eq!(
        sink.heard(),
        [
            Heard::Audio(RATE, FIRST_PCM.to_vec()),
            Heard::Finish(SpeechOutcome::Finished),
        ]
    );
    drop(speech);
    fake.join(engine).await;
}

#[tokio::test]
async fn failure_skips_later_sentences_and_reports_once() {
    // Python tts_error: only the first sentence reaches synthesis.
    let script = ready().await
        + &read_frame(&speak(1, "First sentence."), "one.frame").await
        + &send_frame(Event::Failed {
            id: 1,
            class: FailureClass::InvalidReference,
        })
        .await
        + &spoken(2, "Next sentence.", "two.frame", SECOND_PCM).await
        + &shutdown().await;
    let fake = FakeEngine::new(&script);
    let engine = fake.start().await;
    let sink = Sink::default();
    let mut failed_reply = speech(&engine, &sink);

    failed_reply
        .feed("First sentence. Second sentence. ")
        .unwrap();
    let error = flush(&mut failed_reply).await.expect_err("speech failed");
    assert!(
        !error.contains(REFERENCE_WAV) && !error.contains(REFERENCE_TEXT),
        "failure text must not carry the reference: {error}"
    );
    assert_eq!(sink.heard(), [Heard::Finish(SpeechOutcome::Failed)]);
    drop(failed_reply);
    let next_sink = Sink::default();
    let mut next = speech(&engine, &next_sink);
    next.feed("Next sentence. ").unwrap();
    flush(&mut next).await.unwrap();
    assert_eq!(
        next_sink.heard(),
        [
            Heard::Audio(RATE, SECOND_PCM.to_vec()),
            Heard::Finish(SpeechOutcome::Finished),
        ]
    );
    drop(next);
    fake.join(engine).await;
    fake.wait_reaped().await;
    assert_eq!(
        fake.command("one.frame").await,
        Some(speak(1, "First sentence."))
    );
    assert_eq!(
        fake.command("two.frame").await,
        Some(speak(2, "Next sentence."))
    );
}

#[tokio::test]
async fn dropped_speech_stops_audio_and_leaves_no_stale_pcm() {
    let script = ready().await
        + &read_frame(&speak(1, "First sentence."), "one.frame").await
        + &send_frame(Event::Pcm {
            id: 1,
            samples: FIRST_PCM.to_vec(),
        })
        .await
        + HANG;
    let fake = FakeEngine::new(&script);
    let engine = fake.start().await;
    let sink = Sink::default();
    let mut dropped = speech(&engine, &sink);
    dropped.feed("First sentence. Second sentence. ").unwrap();
    sink.wait_for(1).await;
    drop(dropped);
    fake.wait_reaped().await;

    let next_sink = Sink::default();
    let mut next = speech(&engine, &next_sink);
    next.feed("Next sentence. ").unwrap();
    assert!(flush(&mut next).await.is_err());
    assert_eq!(next_sink.heard(), [Heard::Finish(SpeechOutcome::Failed)]);
    // The dropped reply heard nothing after its first chunk, and no outcome.
    assert_eq!(sink.heard(), [Heard::Audio(RATE, FIRST_PCM.to_vec())]);
}

#[tokio::test]
async fn queued_sentences_are_never_refused() {
    // Coordinator ruling d64d04ab: like Python's queue, a reply's sentences
    // take no cap, even while the engine has not read its first request.
    let script = ready().await + HANG;
    let fake = FakeEngine::new(&script);
    let engine = fake.start().await;
    let sink = Sink::default();
    let mut speech = speech(&engine, &sink);
    for index in 0..5000 {
        assert!(
            speech.feed(&format!("Sentence {index}. ")).is_ok(),
            "sentence {index} was refused"
        );
    }
    drop(speech);
    assert!(sink.heard().is_empty());
}

#[tokio::test]
async fn request_ids_stay_fresh_across_replies_on_one_engine() {
    // LocalEngine::speak takes a fresh ID for each request to its child.
    let script = ready().await
        + &spoken(1, "First sentence.", "one.frame", FIRST_PCM).await
        + &spoken(2, "Second sentence.", "two.frame", SECOND_PCM).await
        + &shutdown().await;
    let fake = FakeEngine::new(&script);
    let engine = fake.start().await;
    for (text, pcm) in [
        ("First sentence. ", FIRST_PCM),
        ("Second sentence. ", SECOND_PCM),
    ] {
        let sink = Sink::default();
        let mut reply = speech(&engine, &sink);
        reply.feed(text).unwrap();
        assert_eq!(flush(&mut reply).await, Ok(()));
        assert_eq!(
            sink.heard(),
            [
                Heard::Audio(RATE, pcm.to_vec()),
                Heard::Finish(SpeechOutcome::Finished),
            ]
        );
    }
    assert_eq!(
        fake.command("two.frame").await,
        Some(speak(2, "Second sentence."))
    );
    fake.join(engine).await;
}

/// How long the held callback waits for the drop to report back. A fenced
/// drop cannot report while the callback runs, so it waits this out.
const HOLD: Duration = Duration::from_secs(1);

/// Holds its first audio callback until the drop reports back or `HOLD`
/// passes, and records every callback that began after the drop returned.
struct HeldSink {
    entered: std::sync::mpsc::Sender<()>,
    release: Option<std::sync::mpsc::Receiver<()>>,
    dropped: Arc<AtomicBool>,
    late: Arc<StdMutex<Vec<Heard>>>,
}

impl HeldSink {
    fn note(&self, heard: Heard) {
        if self.dropped.load(Ordering::SeqCst) {
            self.late.lock().unwrap().push(heard);
        }
    }
}

impl ReplyAudio for HeldSink {
    fn audio(&mut self, sample_rate: u32, pcm: &[u8]) {
        self.note(Heard::Audio(sample_rate, pcm.to_vec()));
        if let Some(release) = self.release.take() {
            self.entered.send(()).unwrap();
            let _ = release.recv_timeout(HOLD);
        }
    }

    fn finish(&mut self, outcome: SpeechOutcome) {
        self.note(Heard::Finish(outcome));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn drop_fences_an_audio_callback_already_running() {
    // The second chunk is buffered while the sink holds the first, so an
    // unfenced worker would deliver it after the drop returned.
    let script = ready().await
        + &read_frame(&speak(1, "First sentence."), "one.frame").await
        + &send_frame(Event::Pcm {
            id: 1,
            samples: FIRST_PCM.to_vec(),
        })
        .await
        + &send_frame(Event::Pcm {
            id: 1,
            samples: SECOND_PCM.to_vec(),
        })
        .await
        + HANG;
    let fake = FakeEngine::new(&script);
    // Room for both chunks, so the second is buffered while the first is held.
    let engine = fake.start_with(NonZeroUsize::new(2).unwrap()).await;
    let (entered_tx, entered) = std::sync::mpsc::channel();
    let (release, release_rx) = std::sync::mpsc::channel();
    let dropped = Arc::new(AtomicBool::new(false));
    let late = Arc::new(StdMutex::new(Vec::new()));
    let sink = HeldSink {
        entered: entered_tx,
        release: Some(release_rx),
        dropped: Arc::clone(&dropped),
        late: Arc::clone(&late),
    };
    let mut speech = EngineSpeech::new(engine.clone(), voice(), Box::new(sink));
    speech.feed("First sentence. ").unwrap();

    let dropper = {
        let dropped = Arc::clone(&dropped);
        std::thread::spawn(move || {
            entered.recv_timeout(TEST_BOUND).unwrap();
            drop(speech);
            dropped.store(true, Ordering::SeqCst);
            // Unfenced, this frees the held callback while the worker still runs.
            let _ = release.send(());
        })
    };
    timeout(
        TEST_BOUND,
        tokio::task::spawn_blocking(move || dropper.join()),
    )
    .await
    .expect("drop must settle")
    .unwrap()
    .unwrap();
    // The aborted worker releases its engine reply, which stops the child;
    // any late callback has run by then.
    fake.wait_reaped().await;
    assert_eq!(*late.lock().unwrap(), []);
}
