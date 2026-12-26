use std::fmt::Write as _;
use std::process::{Command as ProcessCommand, Stdio};
use std::time::Duration;

use gobby_voice_wire::{
    Command, Event, PROTOCOL_VERSION, read_command, write_command, write_event,
};
use tempfile::TempDir;
use tokio::time::{sleep, timeout};

pub(crate) const RATE: u32 = 24_000;
pub(crate) const TEST_BOUND: Duration = Duration::from_secs(8);
pub(crate) const FIRST_PCM: &[u8] = &[1, 0];
pub(crate) const SECOND_PCM: &[u8] = &[2, 0];
pub(crate) const REFERENCE_WAV: &str = "fixture-reference.wav";
pub(crate) const REFERENCE_TEXT: &str = "fixture reference transcript";
pub(crate) const HANG: &str = "exec /bin/sleep 30\n";

pub(crate) struct FakeEngine {
    pub(crate) dir: TempDir,
    pub(crate) script: String,
}

impl FakeEngine {
    pub(crate) fn new(body: &str) -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
            script: format!("printf '%s' \"$$\" > child.pid\n{body}"),
        }
    }
    pub(crate) fn child_running(&self) -> bool {
        let pid = std::fs::read_to_string(self.dir.path().join("child.pid")).unwrap();
        ProcessCommand::new("/bin/kill")
            .args(["-0", &pid])
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success()
    }

    pub(crate) async fn wait_reaped(&self) {
        timeout(TEST_BOUND, async {
            while self.child_running() {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("child must be reaped");
    }

    pub(crate) async fn command(&self, name: &str) -> Option<Command> {
        let bytes = std::fs::read(self.dir.path().join(name)).unwrap();
        read_command(&mut bytes.as_slice()).await.unwrap()
    }
}

pub(crate) fn speak(id: u64, text: &str) -> Command {
    Command::Speak {
        id,
        text: text.into(),
        reference_wav: REFERENCE_WAV.into(),
        reference_text: REFERENCE_TEXT.into(),
    }
}

pub(crate) async fn send_frame(event: Event) -> String {
    let mut encoded = Vec::new();
    write_event(&mut encoded, &event).await.unwrap();
    let mut escaped = String::new();
    for byte in encoded {
        write!(escaped, "\\{byte:03o}").unwrap();
    }
    format!("printf '{escaped}'\n")
}

pub(crate) async fn read_frame(command: &Command, name: &str) -> String {
    let mut bytes = Vec::new();
    write_command(&mut bytes, command).await.unwrap();
    format!("/bin/dd bs=1 count={} >{name} 2>/dev/null\n", bytes.len())
}

pub(crate) async fn ready() -> String {
    send_frame(Event::Ready {
        protocol: PROTOCOL_VERSION,
        sample_rate: RATE,
    })
    .await
}

pub(crate) async fn spoken(id: u64, text: &str, name: &str, pcm: &[u8]) -> String {
    read_frame(&speak(id, text), name).await
        + &send_frame(Event::Pcm {
            id,
            samples: pcm.to_vec(),
        })
        .await
        + &send_frame(Event::Done { id }).await
}

pub(crate) async fn shutdown() -> String {
    read_frame(&Command::Shutdown, "shutdown.frame").await
}
