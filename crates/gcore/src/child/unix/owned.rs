//! The owner's side of a watched launch: the watchdog child, its parent-side reap duty and the
//! control channel that carries the launch, the stop request and owner liveness.

use std::io;
#[cfg(target_os = "macos")]
use std::os::fd::AsFd;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
#[cfg(not(target_os = "macos"))]
use std::os::unix::process::CommandExt;
use std::process::ExitStatus;

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::launch_request;
#[cfg(not(target_os = "macos"))]
use super::set_cloexec;
#[cfg(not(target_os = "macos"))]
use crate::child::owned::stdio;
use crate::child::owned::{Pipes, ReapDuty, Watchdog, framed};
use crate::child::run::{ChildError, ChildSpec, SpawnFailure, StopLadder};
use crate::child::watchdog::{FRAME_LIMIT, LaunchReply, StopRequest};

/// A watched provider: the control channel and the watchdog's reap duty.
pub(in crate::child) struct Watched {
    /// Closing it is the owner-loss signal; `None` once the watchdog has confirmed a stop.
    channel: Option<tokio::net::UnixStream>,
    duty: ReapDuty,
    provider: Option<u32>,
    stop: StopState,
}

impl Watched {
    pub(in crate::child) async fn launch(
        spec: ChildSpec<'_>,
        watchdog: Watchdog,
    ) -> Result<(Self, Pipes), SpawnFailure> {
        if spec.program.is_empty() {
            return Err(ChildError::InvalidSpec.into());
        }
        let env = spec.environment();
        let mut argv = vec![spec.program.clone()];
        argv.extend(spec.args.iter().cloned());
        let [stdin, stdout, stderr] = spec.stdio;
        let modes = [stdin.mode(), stdout.mode(), stderr.mode()];
        let request = launch_request(&argv, &env, &spec.cwd, modes, spec.ladder);
        let frame = serde_json::to_vec(&request)
            .map_err(io::Error::from)
            .and_then(|body| framed(&body))
            .map_err(|_| ChildError::FrameTooLarge)?;

        let (channel, endpoint) = UnixStream::pair().map_err(|_| ChildError::LaunchFailed)?;
        let fd = endpoint.as_raw_fd();
        #[cfg(not(target_os = "macos"))]
        let child = {
            let mut command = std::process::Command::new(&watchdog.executable);
            command
                .arg(&watchdog.dispatch_arg)
                .arg(fd.to_string())
                .env_clear()
                .stdin(stdio(stdin))
                .stdout(stdio(stdout))
                .stderr(stdio(stderr));
            // SAFETY: the hook runs between fork and exec and only calls fcntl, which is
            // async-signal-safe, on the descriptor the watchdog must inherit.
            unsafe {
                command.pre_exec(move || set_cloexec(fd, false));
            }
            command.spawn()
        };
        #[cfg(target_os = "macos")]
        let child = {
            let endpoint_arg = std::ffi::OsString::from(fd.to_string());
            super::spawn::Launch {
                program: watchdog.executable.as_os_str(),
                args: vec![watchdog.dispatch_arg.as_os_str(), endpoint_arg.as_os_str()],
                env: std::collections::BTreeMap::new(),
                cwd: None,
                stdio: [stdin, stdout, stderr],
                group: super::spawn::Group::Inherit,
                keep: Some(endpoint.as_fd()),
                file_size_default: false,
            }
            .spawn()
        };
        let mut child = child.map_err(|_| ChildError::LaunchFailed)?;
        drop(endpoint);
        let pipes = (child.stdin.take(), child.stdout.take(), child.stderr.take());
        let duty = ReapDuty::start(child)?;

        let mut channel = channel
            .set_nonblocking(true)
            .and_then(|()| tokio::net::UnixStream::from_std(channel))
            .ok();
        let reply = match channel.as_mut() {
            Some(channel) => match channel.write_all(&frame).await {
                Ok(()) => read_reply(channel, &mut Vec::new()).await,
                Err(_) => Err(ChildError::LaunchFailed),
            },
            None => Err(ChildError::IoFailed),
        };
        let mut watched = Self {
            channel,
            duty,
            provider: None,
            stop: StopState::Unsent,
        };
        match reply {
            Ok(LaunchReply::Spawned { pid }) => {
                watched.provider = u32::try_from(pid).ok();
                Ok((watched, pipes))
            }
            failure => {
                // Closing the channel tells a watchdog that has not launched to launch nothing.
                watched.channel = None;
                let _ = watched.duty.wait().await;
                Err(match failure {
                    Ok(LaunchReply::Failed { class, os }) => SpawnFailure {
                        error: class.into(),
                        os,
                    },
                    Err(error) => error.into(),
                    Ok(_) => ChildError::LaunchFailed.into(),
                })
            }
        }
    }

    pub(in crate::child) fn provider(&self) -> Option<u32> {
        self.provider
    }

    pub(in crate::child) fn try_wait(&mut self) -> Result<Option<ExitStatus>, ChildError> {
        self.duty.try_wait()
    }

    pub(in crate::child) async fn wait(&mut self) -> Result<ExitStatus, ChildError> {
        self.duty.wait().await
    }

    /// Cancel-safe: a dropped call keeps the request bytes written and the reply bytes read so
    /// far, and the next call resumes the same exchange; its ladder is the first call's.
    pub(in crate::child) async fn stop(&mut self, ladder: StopLadder) -> Result<(), ChildError> {
        self.stop_inner(ladder, false).await
    }

    pub(in crate::child) async fn finish_stop(
        &mut self,
        _ladder: StopLadder,
    ) -> Result<(), ChildError> {
        if matches!(self.stop, StopState::Confirmed) {
            return Ok(());
        }
        let channel = self.channel.as_mut().ok_or(ChildError::CleanupFailed)?;
        // Signal owner loss without giving up the read end that proves the group is gone.
        // On macOS an exited peer can make shutdown fail even with a buffered receipt.
        let _ = channel.shutdown().await;
        if !matches!(self.stop, StopState::Reading(_) | StopState::Unconfirmed(_)) {
            self.stop = StopState::Reading(Vec::new());
        }
        let (StopState::Reading(reply) | StopState::Unconfirmed(reply)) = &mut self.stop else {
            return Err(ChildError::CleanupFailed);
        };
        while let LaunchReply::Stopped { confirmed } = read_reply(channel, reply).await? {
            if confirmed {
                self.stop = StopState::Confirmed;
                self.channel = None;
                return Ok(());
            }
            reply.clear();
        }
        Err(ChildError::CleanupFailed)
    }

    pub(in crate::child) async fn stop_checked(
        &mut self,
        ladder: StopLadder,
    ) -> Result<(), ChildError> {
        self.stop_inner(ladder, true).await
    }

    async fn stop_inner(&mut self, ladder: StopLadder, checked: bool) -> Result<(), ChildError> {
        if let Some(channel) = self.channel.as_mut() {
            if matches!(self.stop, StopState::Unsent) {
                let frame = serde_json::to_vec(&StopRequest {
                    ladder: ladder.into(),
                })
                .map_err(io::Error::from)
                .and_then(|body| framed(&body));
                self.stop = match frame {
                    Ok(frame) => StopState::Writing(frame, 0),
                    Err(_) => StopState::Failed,
                };
            }
            let reply = loop {
                match &mut self.stop {
                    StopState::Writing(frame, written) => {
                        match channel.write(&frame[*written..]).await {
                            Ok(0) | Err(_) if checked => {
                                // A self-ended provider may have left its receipt in the socket.
                                self.stop = StopState::Reading(Vec::new());
                                continue;
                            }
                            Ok(0) | Err(_) => break Err(ChildError::IoFailed),
                            Ok(count) => *written += count,
                        }
                        if *written == frame.len() {
                            self.stop = StopState::Reading(Vec::new());
                        }
                    }
                    StopState::Reading(line) => break read_reply(channel, line).await,
                    StopState::Unconfirmed(line) if checked => {
                        // Read any buffered progress without imposing a second stop budget.
                        break tokio::select! {
                            biased;
                            reply = read_reply(channel, line) => reply,
                            () = std::future::ready(()) => return Err(ChildError::CleanupFailed),
                        };
                    }
                    _ => break Err(ChildError::IoFailed),
                }
            };
            match reply {
                Ok(LaunchReply::Stopped { confirmed: true }) => {
                    self.stop = StopState::Confirmed;
                    self.channel = None;
                    return Ok(());
                }
                Ok(LaunchReply::Stopped { confirmed: false }) => {
                    self.stop = StopState::Unconfirmed(Vec::new());
                    if !checked {
                        self.channel = None;
                    }
                    return Err(ChildError::CleanupFailed);
                }
                _ => {}
            }
            // Without a reply the watchdog sees owner loss and uses the spec's ladder.
            self.channel = None;
        }
        if checked {
            return match self.stop {
                StopState::Confirmed => Ok(()),
                _ => Err(ChildError::CleanupFailed),
            };
        }
        // The watchdog settles the tree before it exits.
        self.duty.wait().await?;
        match self.stop {
            StopState::Unconfirmed(_) => Err(ChildError::CleanupFailed),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests;

/// Where a stop request stands on the channel.
enum StopState {
    Unsent,
    /// The request frame and how much of it is written.
    Writing(Vec<u8>, usize),
    /// The reply bytes read so far.
    Reading(Vec<u8>),
    /// The request could not be built.
    Failed,
    /// The watchdog reported that it could not confirm the tree gone.
    Unconfirmed(Vec<u8>),
    Confirmed,
}

/// Reads one reply line into `line`, bounded at [`FRAME_LIMIT`]. Cancel-safe: every byte read
/// stays in `line`, so a later call continues the same reply.
async fn read_reply(
    channel: &mut tokio::net::UnixStream,
    line: &mut Vec<u8>,
) -> Result<LaunchReply, ChildError> {
    loop {
        match channel.read_u8().await {
            Ok(b'\n') => break,
            Ok(_) if line.len() as u64 >= FRAME_LIMIT => return Err(ChildError::FrameTooLarge),
            Ok(byte) => line.push(byte),
            Err(_) => return Err(ChildError::LaunchFailed),
        }
    }
    serde_json::from_slice(line).map_err(|_| ChildError::MalformedFrame)
}
