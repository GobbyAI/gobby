use std::fmt::Write as _;
use std::process::{Command as ProcessCommand, Stdio};

use gobby_voice_wire::{
    Command, Event, PROTOCOL_VERSION, read_command, write_command, write_event,
};
use tempfile::TempDir;
use tokio::time::{sleep, timeout};

use super::*;

const ID: u64 = 9;
const RATE: u32 = 24_000;
const TEST_BOUND: Duration = Duration::from_secs(8);
const STARTUP: Duration = Duration::from_secs(2);
const PCM: &[u8] = &[1, 0, 2, 0];
const HANG: &str = "exec /bin/sleep 30\n";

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

    async fn start(&self, reply: Duration) -> Result<LocalEngine, LocalEngineError> {
        let spec = ChildSpec::new("/bin/sh", self.dir.path()).args(["-c", self.script.as_str()]);
        timeout(
            TEST_BOUND,
            LocalEngine::start(
                spec,
                OwnerLoss::Survive,
                EngineLimits {
                    startup: STARTUP,
                    reply,
                    shutdown: Duration::from_millis(500),
                    reap: STARTUP,
                    queue_capacity: NonZeroUsize::MIN,
                },
            ),
        )
        .await
        .expect("startup must settle")
    }

    async fn expect_ready(&self, reply: Duration) -> LocalEngine {
        self.start(reply).await.expect("child sent Ready")
    }

    fn child_running(&self) -> bool {
        let pid = std::fs::read_to_string(self.dir.path().join("child.pid")).unwrap();
        assert!(pid.parse::<u32>().is_ok_and(|pid| pid > 1));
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

    async fn join(&self, engine: LocalEngine) {
        assert_eq!(
            timeout(TEST_BOUND, engine.shutdown()).await.unwrap(),
            Ok(())
        );
        assert!(!self.child_running(), "child survived supervisor join");
    }
}

fn request() -> SpeakRequest {
    SpeakRequest {
        id: ID,
        text: "fixture text".into(),
        reference_wav: "fixture.wav".into(),
        reference_text: "fixture reference".into(),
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

async fn begin_reply() -> String {
    let request = request();
    let speak = Command::Speak {
        id: request.id,
        text: request.text,
        reference_wav: request.reference_wav,
        reference_text: request.reference_text,
    };
    send_frame(Event::Ready {
        protocol: PROTOCOL_VERSION,
        sample_rate: RATE,
    })
    .await
        + &read_frame(&speak, "speak.frame").await
}

async fn chunk(reply: &mut LocalReply<'_>) -> Option<Result<Vec<u8>, LocalEngineError>> {
    timeout(TEST_BOUND, reply.next_chunk()).await.unwrap()
}

#[tokio::test]
async fn ready_pcm_done_and_shutdown() {
    let script = begin_reply().await
        + &send_frame(Event::Pcm {
            id: ID,
            samples: PCM.to_vec(),
        })
        .await
        + &send_frame(Event::Done { id: ID }).await
        + &read_frame(&Command::Shutdown, "shutdown.frame").await;
    let fake = FakeEngine::new(&script);
    let mut engine = fake.expect_ready(STARTUP).await;
    assert_eq!(engine.sample_rate(), RATE);
    {
        let mut reply = engine.speak(request()).await.expect("request accepted");
        assert_eq!(chunk(&mut reply).await, Some(Ok(PCM.to_vec())));
        assert_eq!(chunk(&mut reply).await, None);
    }
    fake.join(engine).await;
    let speak = std::fs::read(fake.dir.path().join("speak.frame")).unwrap();
    assert!(
        matches!(read_command(&mut speak.as_slice()).await.unwrap(), Some(Command::Speak { id: ID, text, reference_wav, reference_text })
        if text == "fixture text" && reference_wav == "fixture.wav" && reference_text == "fixture reference")
    );
    let stop = std::fs::read(fake.dir.path().join("shutdown.frame")).unwrap();
    assert_eq!(
        read_command(&mut stop.as_slice()).await.unwrap(),
        Some(Command::Shutdown)
    );
}

#[tokio::test]
async fn startup_timeout_reaps_child() {
    let fake = FakeEngine::new(HANG);
    assert!(matches!(
        fake.start(STARTUP).await,
        Err(LocalEngineError::StartupTimeout)
    ));
    assert!(!fake.child_running(), "child survived startup timeout");
}

#[tokio::test]
async fn partial_frame_timeout_closes_reply() {
    let script = begin_reply().await + "printf '\\000\\000'\n" + HANG;
    assert_reply_failure(&script, LocalEngineError::ReplyTimeout).await;
}

#[tokio::test]
async fn truncated_frame_closes_reply() {
    let script = begin_reply().await + "printf '\\000\\000'\n";
    assert_reply_failure(&script, LocalEngineError::Protocol).await;
}

#[tokio::test]
async fn wrong_id_closes_reply() {
    let script = begin_reply().await
        + &send_frame(Event::Pcm {
            id: ID + 1,
            samples: PCM.to_vec(),
        })
        .await
        + HANG;
    assert_reply_failure(&script, LocalEngineError::Protocol).await;
}

async fn assert_reply_failure(script: &str, error: LocalEngineError) {
    let fake = FakeEngine::new(script);
    let mut engine = fake.expect_ready(STARTUP).await;
    {
        let mut reply = engine.speak(request()).await.expect("request accepted");
        assert_eq!(chunk(&mut reply).await, Some(Err(error)));
        assert_eq!(chunk(&mut reply).await, None);
    }
    fake.join(engine).await;
}

#[tokio::test]
async fn full_delivery_queue_shares_the_reply_deadline() {
    let pcm = send_frame(Event::Pcm {
        id: ID,
        samples: PCM.to_vec(),
    })
    .await;
    let script = begin_reply().await + &pcm + &pcm + HANG;
    let fake = FakeEngine::new(&script);
    let mut engine = fake.expect_ready(STARTUP).await;
    {
        let mut reply = engine.speak(request()).await.expect("request accepted");
        fake.wait_reaped().await;
        assert_eq!(chunk(&mut reply).await, Some(Ok(PCM.to_vec())));
        assert_eq!(
            chunk(&mut reply).await,
            Some(Err(LocalEngineError::ReplyTimeout))
        );
        assert_eq!(chunk(&mut reply).await, None);
    }
    fake.join(engine).await;
}

#[tokio::test]
async fn dropped_reply_reaps_child() {
    let script = begin_reply().await
        + &send_frame(Event::Pcm {
            id: ID,
            samples: PCM.to_vec(),
        })
        .await
        + HANG;
    let fake = FakeEngine::new(&script);
    let mut engine = fake.expect_ready(TEST_BOUND).await;
    {
        let mut reply = engine.speak(request()).await.expect("request accepted");
        assert_eq!(chunk(&mut reply).await, Some(Ok(PCM.to_vec())));
    }
    fake.wait_reaped().await;
    fake.join(engine).await;
}
