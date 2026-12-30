//! The owner's side of a watched launch on Windows: the watchdog child, its parent-side reap
//! duty and the owner-only pipe that carries the launch, the stop request and owner liveness.
//!
//! NEVER COMPILED on any Windows target (rulings §10, ruling 31); see the record.

use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Write};
use std::process::ExitStatus;

use tokio::sync::oneshot;

use super::{CONNECT_POLL, PIPE_PREFIX, blocking_mode, client_pid, connected, create_pipe, wide};
use crate::child::owned::{Pipes, ReapDuty, Watchdog, framed, stdio};
use crate::child::run::{ChildError, ChildSpec, SpawnFailure, StopLadder};
use crate::child::watchdog::{LaunchReply, LaunchRequest, StopRequest, WIRE_VERSION, read_reply};

/// A watched provider: the control pipe and the watchdog's reap duty.
pub(in crate::child) struct Watched {
    /// Closing it is the owner-loss signal; `None` once the watchdog has confirmed a stop, or
    /// while a stop exchange holds it.
    channel: Option<File>,
    duty: ReapDuty,
    provider: Option<u32>,
    /// The stop exchange in flight, kept across a dropped `stop` call.
    stopping: Option<oneshot::Receiver<Option<(File, LaunchReply)>>>,
    stop: StopState,
}

enum StopState {
    Pending,
    Unconfirmed(Option<oneshot::Receiver<Option<LaunchReply>>>),
    Confirmed,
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
        let [stdin, stdout, stderr] = spec.stdio;
        let request = LaunchRequest {
            v: WIRE_VERSION,
            argv: std::iter::once(&spec.program)
                .chain(&spec.args)
                .map(|arg| wide(arg))
                .collect(),
            env: env
                .iter()
                .map(|(key, value)| (wide(key), wide(value)))
                .collect(),
            cwd: wide(spec.cwd.as_os_str()),
            stdio: [stdin.mode(), stdout.mode(), stderr.mode()],
            ladder: spec.ladder.into(),
            batch_file: spec.batch_file,
        };
        let frame = serde_json::to_vec(&request)
            .map_err(io::Error::from)
            .and_then(|body| framed(&body))
            .map_err(|_| ChildError::FrameTooLarge)?;

        let name = format!("{PIPE_PREFIX}{}", uuid::Uuid::new_v4().simple());
        let pipe = create_pipe(&name).map_err(|_| ChildError::LaunchFailed)?;
        let mut command = std::process::Command::new(&watchdog.executable);
        command
            .arg(&watchdog.dispatch_arg)
            .arg(&name)
            .env_clear()
            .envs(std::env::var_os("SystemRoot").map(|root| (OsString::from("SystemRoot"), root)))
            .stdin(stdio(stdin))
            .stdout(stdio(stdout))
            .stderr(stdio(stderr));
        let mut child = command.spawn().map_err(|_| ChildError::LaunchFailed)?;
        drop(command);
        let expected = child.id();
        let pipes = (child.stdin.take(), child.stdout.take(), child.stderr.take());
        let mut watched = Self {
            channel: None,
            duty: ReapDuty::start(child)?,
            provider: None,
            stopping: None,
            stop: StopState::Pending,
        };
        // Every early return drops the pipe, so a watchdog that has not connected is refused
        // and one that has connected sees its owner go away; the duty reaps it either way.
        let admitted = loop {
            match connected(&pipe) {
                Ok(true) => break client_pid(&pipe) == Some(expected),
                Ok(false) => {}
                Err(_) => break false,
            }
            if !matches!(watched.duty.try_wait(), Ok(None)) {
                break false;
            }
            tokio::time::sleep(CONNECT_POLL).await;
        };
        if !admitted || blocking_mode(&pipe).is_err() {
            drop(pipe);
            let _ = watched.duty.wait().await;
            return Err(ChildError::AdmissionRefused.into());
        }
        let channel = File::from(pipe);
        let reply = tokio::task::spawn_blocking(move || exchange(channel, &frame, false))
            .await
            .ok()
            .flatten();
        match reply {
            Some((channel, LaunchReply::Spawned { pid })) => {
                watched.channel = Some(channel);
                watched.provider = u32::try_from(pid).ok();
                Ok((watched, pipes))
            }
            failure => {
                let _ = watched.duty.wait().await;
                Err(match failure {
                    Some((_, LaunchReply::Failed { class, os })) => SpawnFailure {
                        error: class.into(),
                        os,
                    },
                    _ => ChildError::LaunchFailed.into(),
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

    /// Cancel-safe: the exchange runs on a blocking thread whose handle is kept, so a dropped
    /// call leaves it running and the next call awaits the same reply; its ladder is the first
    /// call's.
    pub(in crate::child) async fn stop(&mut self, ladder: StopLadder) -> Result<(), ChildError> {
        self.stop_inner(ladder, false).await
    }

    pub(in crate::child) async fn finish_stop(
        &mut self,
        ladder: StopLadder,
    ) -> Result<(), ChildError> {
        if !matches!(self.stop, StopState::Unconfirmed(_))
            && self.stop_checked(ladder).await.is_ok()
        {
            return Ok(());
        }
        // The stop exchange owns the pipe on its blocking thread. Await its final receipt.
        if let StopState::Unconfirmed(Some(pending)) = &mut self.stop
            && matches!(
                pending.await,
                Ok(Some(LaunchReply::Stopped { confirmed: true }))
            )
        {
            self.stop = StopState::Confirmed;
            return Ok(());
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
        if checked {
            match &mut self.stop {
                StopState::Confirmed => return Ok(()),
                StopState::Unconfirmed(pending) => {
                    let reply = pending
                        .as_mut()
                        .and_then(|receiver| receiver.try_recv().ok())
                        .flatten();
                    if matches!(reply, Some(LaunchReply::Stopped { confirmed: true })) {
                        self.stop = StopState::Confirmed;
                        return Ok(());
                    }
                    return Err(ChildError::CleanupFailed);
                }
                StopState::Pending => {}
            }
        }
        if let Some(channel) = self.channel.take() {
            let frame = serde_json::to_vec(&StopRequest {
                ladder: ladder.into(),
            })
            .map_err(io::Error::from)
            .and_then(|body| framed(&body));
            // Without a request the dropped pipe is owner loss, and the watchdog stops the tree
            // with the spec's ladder.
            if let Ok(frame) = frame {
                self.stopping = read_on_thread(move || exchange(channel, &frame, checked));
            }
        }
        if let Some(stopping) = self.stopping.as_mut() {
            let reply = stopping.await.ok().flatten();
            self.stopping = None;
            match reply {
                Some((_, LaunchReply::Stopped { confirmed: true })) => {
                    self.stop = StopState::Confirmed;
                    return Ok(());
                }
                Some((mut channel, LaunchReply::Stopped { confirmed: false })) => {
                    let pending = if checked {
                        read_on_thread(move || decode_reply(&mut channel))
                    } else {
                        None
                    };
                    self.stop = StopState::Unconfirmed(pending);
                    return Err(ChildError::CleanupFailed);
                }
                _ => {}
            }
        }
        if checked {
            return Err(ChildError::CleanupFailed);
        }
        // The watchdog settles the tree before it exits.
        self.duty.wait().await?;
        if matches!(self.stop, StopState::Unconfirmed(_)) {
            Err(ChildError::CleanupFailed)
        } else {
            Ok(())
        }
    }
}

/// Sends one frame and reads one reply, blocking. Run on a blocking thread: if its caller is
/// dropped first, the thread still finishes and then closes the pipe, which the watchdog treats
/// as owner loss.
fn exchange(mut channel: File, frame: &[u8], checked: bool) -> Option<(File, LaunchReply)> {
    if channel.write_all(frame).is_err() && !checked {
        return None;
    }
    let reply = decode_reply(&mut channel)?;
    Some((channel, reply))
}

fn decode_reply(channel: &mut File) -> Option<LaunchReply> {
    let reply = read_reply(channel).ok()?;
    serde_json::from_slice(&reply).ok()
}

fn read_on_thread<T: Send + 'static>(
    read: impl FnOnce() -> T + Send + 'static,
) -> Option<oneshot::Receiver<T>> {
    let (send, receive) = oneshot::channel();
    // Pipe reads can outlive a failed stop. A Tokio blocking task would hold runtime shutdown.
    std::thread::Builder::new()
        .spawn(move || {
            let _ = send.send(read());
        })
        .ok()?;
    Some(receive)
}
