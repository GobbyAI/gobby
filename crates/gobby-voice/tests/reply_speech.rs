//! Reply speech over a scripted local speech engine; no model files.

#![cfg(unix)]

use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use gobby_core::child::{ChildSpec, OwnerLoss};
use gobby_voice::attached::ReplySpeech;
use gobby_voice::local_engine::{EngineLimits, LocalEngine};
use gobby_voice::reply_speech::{EngineSpeech, ReplyAudio, SpeechOutcome, SpeechVoice};
use gobby_voice_wire::{Command, Event, FailureClass};
use tokio::sync::Mutex;
use tokio::time::{sleep, timeout};

#[path = "support/reply_child.rs"]
mod reply_child;
use reply_child::{
    FIRST_PCM, FakeEngine, HANG, RATE, REFERENCE_TEXT, REFERENCE_WAV, SECOND_PCM, TEST_BOUND,
    read_frame, ready, send_frame, shutdown, speak, spoken,
};

const STARTUP: Duration = Duration::from_secs(2);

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

impl FakeEngine {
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

fn recorded_tts(id: &str) -> serde_json::Value {
    let corpus: serde_json::Value =
        serde_json::from_str(include_str!("../../../tests/contracts/voice/cases.json")).unwrap();
    let rows: Vec<_> = corpus["cases"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|case| case["kind"] == "tts")
        .collect();
    assert_eq!(
        rows.iter()
            .map(|row| row["id"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["tts_order", "tts_error"]
    );
    rows.into_iter()
        .find(|row| row["id"] == id)
        .unwrap()
        .clone()
}

#[tokio::test]
async fn sentences_stream_to_the_sink_in_order() {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use sha2::{Digest, Sha256};

    let case = recorded_tts("tts_order");
    let trace = case["trace"].as_array().unwrap();
    assert_eq!(trace.len(), 4);
    let sentences = case["synthesized"].as_array().unwrap();
    let [first, second] = sentences.as_slice() else {
        panic!("expected two recorded sentences");
    };
    let first = first.as_str().unwrap();
    let second = second.as_str().unwrap();
    let pcm: Vec<_> = trace
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            assert_eq!(pair[0]["phase"], "tts_audio");
            assert_eq!(pair[1]["phase"], "binary");
            let bytes = STANDARD
                .decode(pair[1]["base64"].as_str().unwrap())
                .unwrap();
            assert_eq!(pair[1]["size"], bytes.len());
            assert_eq!(pair[1]["sha256"], format!("{:x}", Sha256::digest(&bytes)));
            bytes
        })
        .collect();
    let script = ready().await
        + &spoken(1, first, "one.frame", &pcm[0]).await
        + &spoken(2, second, "two.frame", &pcm[1]).await
        + &shutdown().await;
    let fake = FakeEngine::new(&script);
    let engine = fake.start().await;
    let sink = Sink::default();
    let mut speech = speech(&engine, &sink);

    // A finished sentence is spoken while the reply is still streaming.
    let rate = |index: usize| trace[index]["payload"]["sample_rate"].as_u64().unwrap() as u32;
    let text = case["request"]["text"].as_str().unwrap();
    let (prefix, suffix) = text.split_at(first.len() + 4);
    speech.feed(prefix).unwrap();
    sink.wait_for(1).await;
    assert_eq!(sink.heard(), [Heard::Audio(rate(0), pcm[0].clone())]);

    speech.feed(suffix).unwrap();
    assert_eq!(flush(&mut speech).await, Ok(()));
    assert_eq!(
        sink.heard(),
        [
            Heard::Audio(rate(2), pcm[1].clone()),
            Heard::Finish(SpeechOutcome::Finished),
        ]
    );
    drop(speech);
    assert_eq!(fake.command("one.frame").await, Some(speak(1, first)));
    assert_eq!(fake.command("two.frame").await, Some(speak(2, second)));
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
    let case = recorded_tts("tts_error");
    let sentences = case["synthesized"].as_array().unwrap();
    let [first] = sentences.as_slice() else {
        panic!("expected one recorded sentence before failure");
    };
    let first = first.as_str().unwrap();
    assert_eq!(case["trace"][0]["phase"], "tts_status:error");
    let script = ready().await
        + &read_frame(&speak(1, first), "one.frame").await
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
        .feed(case["request"]["text"].as_str().unwrap())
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
    assert_eq!(fake.command("one.frame").await, Some(speak(1, first)));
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
