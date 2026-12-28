//! The serve-owned speech engine of the native Voice family.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, OnceLock};

use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::{ConfigEpoch, Extensions, FamilyContext};
use gobby_core::route_family::RouteFamily;
use gobby_voice::attached::AttachedSpeech;
use gobby_voice::engine::{LocalSpeechPaths, SpeechRuntime};
use serde_json::Value;
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;

use crate::front_door::FrontDoorState;
use crate::voice_speech::{DEFAULT_CHUNK_CHARS, ReplyEngine, attached_speech};
use crate::websocket::broker::BroadcastBroker;

/// Install speech only where the Voice route is explicitly native.
pub(super) fn install_for_native(
    extensions: &mut Extensions,
    families: &[&'static dyn RouteFamily<FrontDoorState>],
    routes: &BTreeMap<String, RouteBackend>,
    home: &Path,
) -> std::io::Result<()> {
    if routes.get("voice") != Some(&RouteBackend::Native)
        || !families.iter().any(|family| family.name() == "voice")
    {
        return Ok(());
    }
    let bin = gobby_core::installed_set::native_bin_dir().unwrap_or_else(|| home.join("bin"));
    let executable = bin.join(format!("gvoice{}", std::env::consts::EXE_SUFFIX));
    let paths = LocalSpeechPaths::new(executable, home.join("models/tts"))
        .with_watchdog(std::env::current_exe()?);
    let broker = extensions.get::<BroadcastBroker>().ok_or_else(|| {
        std::io::Error::other("native speech needs the daemon's broadcast broker")
    })?;
    let runtime = Arc::new(SpeechRuntime::new(paths));
    let config = Arc::new(SpeechConfig::default());
    extensions.insert_shared(Arc::clone(&runtime));
    extensions.insert_shared(Arc::clone(&config));
    extensions.insert_shared(attached_speech(
        BroadcastBroker::clone(&broker),
        move || {
            let epoch = config.0.get()?.borrow();
            Some(ReplyEngine {
                engine: runtime.engine(&epoch)?,
                max_chunk_chars: max_chunk_chars(&epoch),
            })
        },
    ));
    Ok(())
}

/// The live configuration. Speech is installed before the family context that
/// publishes it exists, so [`SpeechTask::start`] fills this in.
#[derive(Default)]
struct SpeechConfig(OnceLock<watch::Receiver<ConfigEpoch>>);

/// The configured text length of one synthesized chunk.
fn max_chunk_chars(epoch: &ConfigEpoch) -> usize {
    epoch
        .active_values
        .get("voice.tts_clause_max_chars")
        .and_then(Value::as_u64)
        .and_then(|chars| usize::try_from(chars).ok())
        .unwrap_or(DEFAULT_CHUNK_CHARS)
}

pub(super) struct SpeechTask {
    attached: Option<Arc<AttachedSpeech>>,
    stop: oneshot::Sender<()>,
    worker: JoinHandle<()>,
}

impl SpeechTask {
    pub(super) fn start(ctx: &FamilyContext) -> Option<Self> {
        let speech = ctx.extension::<SpeechRuntime>()?;
        let config = ctx.subscribe_config();
        if let Some(live) = ctx.extension::<SpeechConfig>() {
            let _ = live.0.set(config.clone());
        }
        let (stop, shutdown) = oneshot::channel();
        let worker = tokio::spawn(async move { speech.run(config, shutdown).await });
        Some(Self {
            attached: ctx.extension::<AttachedSpeech>(),
            stop,
            worker,
        })
    }

    /// End every reply in progress, then stop the engine.
    pub(super) async fn stop(self) {
        if let Some(attached) = self.attached {
            attached.drain();
        }
        let _ = self.stop.send(());
        let _ = self.worker.await;
    }
}

#[cfg(test)]
#[path = "speech/tests.rs"]
mod tests;
