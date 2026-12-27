//! The serve-owned speech engine of the native Voice family.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::{Extensions, FamilyContext};
use gobby_core::route_family::RouteFamily;
use gobby_voice::engine::{LocalSpeechPaths, SpeechRuntime};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::front_door::FrontDoorState;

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
    extensions.insert_shared(Arc::new(SpeechRuntime::new(paths)));
    Ok(())
}

pub(super) struct SpeechTask {
    stop: oneshot::Sender<()>,
    worker: JoinHandle<()>,
}

impl SpeechTask {
    pub(super) fn start(ctx: &FamilyContext) -> Option<Self> {
        let speech = ctx.extension::<SpeechRuntime>()?;
        let config = ctx.subscribe_config();
        let (stop, shutdown) = oneshot::channel();
        let worker = tokio::spawn(async move { speech.run(config, shutdown).await });
        Some(Self { stop, worker })
    }

    pub(super) async fn stop(self) {
        let _ = self.stop.send(());
        let _ = self.worker.await;
    }
}

#[cfg(test)]
#[path = "speech/tests.rs"]
mod tests;
