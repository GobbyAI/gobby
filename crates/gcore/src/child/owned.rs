//! Owned streaming children: a long-lived provider whose standard streams the caller wires one by
//! one, stopped through the same ladders as a one-shot run.
//!
//! [`OwnerLoss::ReapTree`] starts the provider under the private watchdog
//! (`<executable> --child-watchdog <endpoint>`), so its tree is reaped even when the owner process
//! dies without running any cleanup. The watchdog is acquired with a parent-side reap duty on its
//! own OS thread, which outlives a dropped launch, a dropped handle and a shut-down runtime.

use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::path::PathBuf;
#[cfg(not(target_os = "macos"))]
use std::process::Child;
use std::process::ExitStatus;

use tokio::process::{ChildStderr, ChildStdin, ChildStdout};
use tokio::sync::watch;

#[cfg(target_os = "macos")]
use super::platform::Child;
use super::platform::Watched;
use super::run::{ChildError, ChildSpec, SpawnFailure, StopLadder};
use super::survive::Survivable;
use super::watchdog::{StdioMode, WATCHDOG_ARG, write_frame};

/// How one standard stream of an owned child is wired.
#[derive(Debug)]
pub enum StdioSpec {
    /// A pipe whose parent end the caller takes with `take_stdin`, `take_stdout` or
    /// `take_stderr`.
    Piped,
    /// The owner's own stream.
    Inherit,
    /// The null device.
    Null,
    /// An open file.
    File(File),
}

impl StdioSpec {
    pub(super) fn mode(&self) -> StdioMode {
        match self {
            Self::Piped => StdioMode::Pipe,
            Self::Inherit => StdioMode::Inherit,
            Self::Null => StdioMode::Null,
            Self::File(_) => StdioMode::File,
        }
    }
}

/// The trusted executable that hosts the private watchdog dispatch.
#[derive(Debug)]
pub struct Watchdog {
    pub(super) executable: PathBuf,
    pub(super) dispatch_arg: OsString,
}

impl Watchdog {
    /// `executable` runs as `<executable> --child-watchdog <endpoint>`.
    pub fn new(executable: impl Into<PathBuf>) -> Self {
        Self {
            executable: executable.into(),
            dispatch_arg: WATCHDOG_ARG.into(),
        }
    }

    /// Replaces the dispatch argument, for a host whose dispatch has its own name.
    #[must_use]
    pub fn dispatch_arg(mut self, arg: impl Into<OsString>) -> Self {
        self.dispatch_arg = arg.into();
        self
    }
}

/// What happens to an owned tree when its owner goes away.
#[derive(Debug)]
pub enum OwnerLoss {
    /// The watchdog stops the tree with the spec's ladder.
    ReapTree {
        /// The host of the watchdog dispatch.
        watchdog: Watchdog,
    },
    /// The tree is contained by this process with no watchdog (on Unix a session of its own, on
    /// Windows a job without kill-on-close), so it outlives the owner's death. While the handle
    /// is held, a stop or a dropped handle still stops it; [`OwnedChild::detach`] hands it over.
    Survive,
}

/// Who holds an owned tree.
enum Holder {
    Watched(Watched),
    Survivable(Survivable),
}

/// A running owned child. Dropping it stops the tree with the spec's ladder: a watched tree's
/// control channel closes, so its watchdog stops it while the parent-side duty reaps the
/// watchdog; a survivable tree's duty stops and reaps it.
pub struct OwnedChild {
    holder: Holder,
    stdin: Option<ChildStdin>,
    stdout: Option<ChildStdout>,
    stderr: Option<ChildStderr>,
}

impl OwnedChild {
    /// Launches `spec` under `loss`. A launch dropped before it completes reaps whatever it had
    /// already started, and no provider starts after its owner is gone.
    pub async fn spawn(spec: ChildSpec<'_>, loss: OwnerLoss) -> Result<Self, ChildError> {
        Self::spawn_reporting(spec, loss).await.map_err(Into::into)
    }

    /// [`Self::spawn`], keeping the OS error number of a failed provider spawn or working
    /// directory check when the platform reported one.
    pub async fn spawn_reporting(
        spec: ChildSpec<'_>,
        loss: OwnerLoss,
    ) -> Result<Self, SpawnFailure> {
        let (holder, (stdin, stdout, stderr)) = match loss {
            OwnerLoss::ReapTree { watchdog } => {
                let (watched, pipes) = Watched::launch(spec, watchdog).await?;
                (Holder::Watched(watched), pipes)
            }
            OwnerLoss::Survive => {
                let (survivable, pipes) = Survivable::launch(spec)?;
                (Holder::Survivable(survivable), pipes)
            }
        };
        let stdin = stdin.map(ChildStdin::from_std).transpose();
        let stdout = stdout.map(ChildStdout::from_std).transpose();
        let stderr = stderr.map(ChildStderr::from_std).transpose();
        match (stdin, stdout, stderr) {
            (Ok(stdin), Ok(stdout), Ok(stderr)) => Ok(Self {
                holder,
                stdin,
                stdout,
                stderr,
            }),
            _ => Err(ChildError::IoFailed.into()),
        }
    }

    /// The parent end of a piped standard input, once.
    pub fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.stdin.take()
    }

    /// The parent end of a piped standard output, once.
    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.stdout.take()
    }

    /// The parent end of a piped standard error, once.
    pub fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.stderr.take()
    }

    /// The provider's pid, informational only.
    pub fn id(&self) -> Option<u32> {
        match &self.holder {
            Holder::Watched(watched) => watched.provider(),
            Holder::Survivable(survivable) => survivable.provider(),
        }
    }

    /// The provider's status once the tree has settled: its exit code, or on Unix the signal
    /// that ended it, whether it exited by itself or through a stop.
    pub fn try_wait(&mut self) -> Result<Option<ExitStatus>, ChildError> {
        match &mut self.holder {
            Holder::Watched(watched) => watched.try_wait(),
            Holder::Survivable(survivable) => survivable.try_wait(),
        }
    }

    /// Waits for the provider's status once the tree has settled.
    pub async fn wait(&mut self) -> Result<ExitStatus, ChildError> {
        match &mut self.holder {
            Holder::Watched(watched) => watched.wait().await,
            Holder::Survivable(survivable) => survivable.wait().await,
        }
    }

    /// Stops the tree with `ladder`. Ok only once the tree is confirmed gone; otherwise
    /// [`ChildError::CleanupFailed`], and the reap duty continues outside this call.
    pub async fn stop(&mut self, ladder: StopLadder) -> Result<(), ChildError> {
        match &mut self.holder {
            Holder::Watched(watched) => watched.stop(ladder).await,
            Holder::Survivable(survivable) => survivable.stop(ladder).await,
        }
    }

    /// Stop the child and require confirmation that its tree is gone.
    /// A survivable child uses the same one-shot confirmation as [`Self::stop`], even on retry.
    /// For a watched child that requires proof, use this entry point from its
    /// first stop so an unconfirmed receipt leaves the watchdog channel open.
    pub async fn stop_checked(&mut self, ladder: StopLadder) -> Result<(), ChildError> {
        match &mut self.holder {
            Holder::Watched(watched) => watched.stop_checked(ladder).await,
            Holder::Survivable(survivable) => survivable.stop(ladder).await,
        }
    }

    /// Allow a watched stop to finish after the caller's first confirmation deadline.
    /// This still requires the watchdog's receipt, even if its leader has exited.
    pub async fn finish_watched_stop(&mut self, ladder: StopLadder) -> Result<(), ChildError> {
        match &mut self.holder {
            Holder::Watched(watched) => watched.finish_stop(ladder).await,
            Holder::Survivable(_) => Err(ChildError::InvalidSpec),
        }
    }

    /// Hands an [`OwnerLoss::Survive`] tree over so it outlives this handle; this process still
    /// reaps the direct child when it exits. Take any piped stream first: the handle's own ends
    /// close here. A watched tree, or a survivable one already asked to stop (even by a dropped
    /// `stop` call), cannot be handed over: [`ChildError::InvalidSpec`], and the tree is stopped.
    pub fn detach(self) -> Result<(), ChildError> {
        match self.holder {
            Holder::Survivable(survivable) => survivable.detach(),
            Holder::Watched(_) => Err(ChildError::InvalidSpec),
        }
    }
}

/// The parent ends of the piped streams.
pub(super) type Pipes = (
    Option<std::process::ChildStdin>,
    Option<std::process::ChildStdout>,
    Option<std::process::ChildStderr>,
);

/// The watchdog's own stream for one mode; the provider inherits it.
#[cfg(not(target_os = "macos"))]
pub(super) fn stdio(spec: StdioSpec) -> std::process::Stdio {
    match spec {
        StdioSpec::Piped => std::process::Stdio::piped(),
        StdioSpec::Inherit => std::process::Stdio::inherit(),
        StdioSpec::Null => std::process::Stdio::null(),
        StdioSpec::File(file) => std::process::Stdio::from(file),
    }
}

/// `body` with its length prefix; a body over the frame bound is refused.
pub(super) fn framed(body: &[u8]) -> io::Result<Vec<u8>> {
    let mut frame = Vec::new();
    write_frame(&mut frame, body)?;
    Ok(frame)
}

/// The watchdog's settled state, published once by its reap duty.
#[derive(Clone, Copy)]
enum Reaped {
    Running,
    Exited(ExitStatus),
    Lost,
}

/// The parent-side duty that reaps a watchdog on its own OS thread, so it is reaped after a
/// dropped launch or handle and across runtime shutdown, for as long as this process lives.
pub(super) struct ReapDuty(watch::Receiver<Reaped>);

impl ReapDuty {
    /// Hands `child`, a watchdog that has not been sent its launch, to a reap thread. When no
    /// thread can start, the watchdog is killed and reaped here, so it never outlives the failed
    /// launch, and the launch fails.
    pub(super) fn start(mut child: Child) -> Result<Self, ChildError> {
        let (sender, receiver) = watch::channel(Reaped::Running);
        let (hand, handed) = std::sync::mpsc::channel::<Child>();
        let duty = move || {
            let Ok(mut child) = handed.recv() else {
                return;
            };
            let state = loop {
                match child.wait() {
                    Ok(status) => break Reaped::Exited(status),
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => break Reaped::Lost,
                }
            };
            sender.send_replace(state);
        };
        if std::thread::Builder::new()
            .name("child-reap".into())
            .spawn(duty)
            .is_err()
        {
            // Nothing was launched: the watchdog only acts on a frame it has not been sent.
            let _ = child.kill();
            let _ = child.wait();
            return Err(ChildError::LaunchFailed);
        }
        // The thread holds the receiver until it takes the child, so this send cannot fail.
        let _ = hand.send(child);
        Ok(Self(receiver))
    }

    pub(super) fn try_wait(&self) -> Result<Option<ExitStatus>, ChildError> {
        match *self.0.borrow() {
            Reaped::Running => Ok(None),
            Reaped::Exited(status) => Ok(Some(status)),
            Reaped::Lost => Err(ChildError::IoFailed),
        }
    }

    pub(super) async fn wait(&mut self) -> Result<ExitStatus, ChildError> {
        let settled = self
            .0
            .wait_for(|state| !matches!(state, Reaped::Running))
            .await
            .map(|state| *state);
        match settled {
            Ok(Reaped::Exited(status)) => Ok(status),
            _ => Err(ChildError::IoFailed),
        }
    }
}

impl std::fmt::Debug for OwnedChild {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("OwnedChild").finish_non_exhaustive()
    }
}
