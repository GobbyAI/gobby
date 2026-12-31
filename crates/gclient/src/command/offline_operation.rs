//! Cancellation and recovery for commands that temporarily stop the daemon.

use std::io;
use std::path::PathBuf;
use std::sync::OnceLock;

use gobby_core::child::CancelSignal;
use gobby_core::pid_file::{probe_daemon_lock, CheckedDaemonIdentity, ProbeState, ProcessPresence};
use tokio::signal::unix::{signal, SignalKind};
use tokio::task::JoinHandle;

#[derive(Default)]
pub(super) struct Interrupt {
    cancel: CancelSignal,
    listeners: OnceLock<io::Result<[JoinHandle<()>; 3]>>,
}

impl Interrupt {
    pub(super) fn token(&self) -> &CancelSignal {
        &self.cancel
    }

    /// Call just before dispatching shutdown or starting a child with cleanup duties.
    pub(super) fn arm(&self) -> Result<(), String> {
        self.listeners
            .get_or_init(|| {
                let interrupt = signal(SignalKind::interrupt())?;
                let terminate = signal(SignalKind::terminate())?;
                let hangup = signal(SignalKind::hangup())?;
                Ok([interrupt, terminate, hangup].map(|mut reader| {
                    let cancel = self.cancel.clone();
                    tokio::spawn(async move {
                        if reader.recv().await.is_some() {
                            cancel.cancel();
                        }
                    })
                }))
            })
            .as_ref()
            .map(|_| ())
            .map_err(|error| format!("Cannot register shutdown signal handlers: {error}"))
    }
}

impl Drop for Interrupt {
    fn drop(&mut self) {
        if let Some(Ok(listeners)) = self.listeners.get() {
            for listener in listeners {
                listener.abort();
            }
        }
    }
}

pub(super) async fn original_daemon_gone(
    pid_file: PathBuf,
    original: CheckedDaemonIdentity,
) -> Result<bool, String> {
    tokio::task::spawn_blocking(move || match original.presence() {
        ProcessPresence::Same => Ok(false),
        ProcessPresence::Unknown => {
            Err("the original daemon PID and birth could not be checked".into())
        }
        ProcessPresence::Gone => match probe_daemon_lock(&pid_file) {
            Ok(ProbeState::Absent) => Ok(true),
            Ok(_) => Err("another generation or reservation holds the singleton".into()),
            Err(error) => Err(format!("Cannot inspect the daemon singleton: {error}")),
        },
    })
    .await
    .map_err(|error| error.to_string())?
}
