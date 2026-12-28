//! Attached speech over an engine that never finishes a reply on its own.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use gobby_core::family::websocket::{WsConnectionId, WsFrame, WsSendRefused};
use gobby_core::route_family::BoxFut;
use gobby_core::voice::VoiceError;
use gobby_voice::attached::{AttachedSpeech, ReplySpeech};
use gobby_voice::stream::{FrameReceipt, Listener, ListenerOutcome, ListenerWire};

const BOUND: Duration = Duration::from_secs(8);

type Log = Arc<Mutex<Vec<(String, String)>>>;

struct Unheard;

impl ListenerWire for Unheard {
    fn send_audio(&mut self, _: FrameReceipt, _: [WsFrame; 2]) -> Result<(), WsSendRefused> {
        Ok(())
    }

    fn finish(&mut self, _: Listener, _: &str, _: ListenerOutcome) {}
}

struct Endless {
    session: String,
    spoken: Log,
    ended: Log,
    text: String,
}

impl ReplySpeech for Endless {
    fn feed(&mut self, text: &str) -> Result<(), VoiceError> {
        self.text = text.to_owned();
        self.spoken
            .lock()
            .unwrap()
            .push((self.session.clone(), text.to_owned()));
        Ok(())
    }

    fn flush(&mut self) -> BoxFut<'_, Result<(), VoiceError>> {
        Box::pin(std::future::pending())
    }
}

impl Drop for Endless {
    fn drop(&mut self) {
        self.ended
            .lock()
            .unwrap()
            .push((self.session.clone(), self.text.clone()));
    }
}

pub(super) struct EndlessSpeech {
    pub voice: Arc<AttachedSpeech>,
    spoken: Log,
    ended: Log,
}

impl EndlessSpeech {
    pub fn new() -> Self {
        let (spoken, ended) = (Log::default(), Log::default());
        let voice = Arc::new(AttachedSpeech::new(
            {
                let (spoken, ended) = (Arc::clone(&spoken), Arc::clone(&ended));
                move |session, _, _| {
                    Some(Box::new(Endless {
                        session: session.to_owned(),
                        spoken: Arc::clone(&spoken),
                        ended: Arc::clone(&ended),
                        text: String::new(),
                    }))
                }
            },
            Unheard,
        ));
        Self {
            voice,
            spoken,
            ended,
        }
    }

    /// A connection focused on `session` with speech on.
    pub async fn listen(&self, connection: u64, session: &str) {
        let connection = WsConnectionId::new(connection);
        self.voice.focus(connection, Some(session));
        self.voice.set_speech(connection, session, true).await;
    }

    /// The (session, text) of each reply that began to speak.
    pub fn spoken(&self) -> Vec<(String, String)> {
        self.spoken.lock().unwrap().clone()
    }

    /// The (session, text) of each reply whose speech was dropped.
    pub fn ended(&self) -> Vec<(String, String)> {
        self.ended.lock().unwrap().clone()
    }

    pub async fn wait_spoken(&self, count: usize) -> anyhow::Result<()> {
        wait(&self.spoken, count).await
    }

    pub async fn wait_ended(&self, count: usize) -> anyhow::Result<()> {
        wait(&self.ended, count).await
    }
}

async fn wait(log: &Log, count: usize) -> anyhow::Result<()> {
    tokio::time::timeout(BOUND, async {
        while log.lock().unwrap().len() < count {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("expected {count} replies, saw {:?}", log.lock().unwrap()))
}
