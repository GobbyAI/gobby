use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;

use futures_util::StreamExt;
use gobby_voice_wire::{Command, Event, FailureClass, MAX_FRAME_BYTES, read_command};
use tokio::time::{advance, pause, resume, sleep, timeout};

use super::model_tests::{fixture_paths, write_fixture_models};
use super::{CraneSettings, LocalSpeechPaths, SpeechEngine};

#[path = "../../tests/support/reply_child.rs"]
mod reply_child;
use reply_child::{
    FIRST_PCM, FakeEngine, HANG, RATE, REFERENCE_TEXT, REFERENCE_WAV, SECOND_PCM, TEST_BOUND,
    read_frame, ready, send_frame, shutdown, speak, spoken,
};

impl FakeEngine {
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
            write_fixture_models(&models);
        }
        fixture_paths(path, models)
    }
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
    let mut paths = fake.speech_paths(true, true);
    paths = LocalSpeechPaths::new(paths.executable, paths.model_dir);
    std::fs::write(paths.model_dir.join("model.safetensors"), b"fake weights").unwrap();
    assert_eq!(cached_warmup(&fake, paths).await, (true, false));
}

#[tokio::test]
async fn selected_local_speech_refuses_a_cached_weight_symlink_before_spawn() {
    let fake = FakeEngine::new(&(ready().await + &shutdown().await));
    let paths = fake.speech_paths(true, false);
    let paths = LocalSpeechPaths::new(paths.executable, paths.model_dir);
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
