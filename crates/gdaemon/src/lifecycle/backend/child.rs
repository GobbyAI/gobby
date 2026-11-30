//! Ownership of the supervised backend process and its inherited descriptors.

use super::{
    BackendConfig,
    spawn::{SPAWN_DEADLINE, seal_inherited_descriptors, seal_plan, spawn_bounded},
};
use crate::lifecycle::{
    worker_channel::{
        WORKER_CHANNEL_FD_ENV, WORKER_CREDENTIAL_FD_ENV, WORKER_MARKER_ENV, WorkerAttachment,
        WorkerSpawn, attach,
    },
    worker_handshake::{GenerationSource, WorkerSession},
};
use anyhow::{Context, Result};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use gobby_terminals::write_api::TokenLease;
use rand::RngCore;
use std::{
    io::{self, Write as _},
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::process::ExitStatusExt as _,
    },
    process::{ExitStatus, Stdio},
    time::Duration,
};
use tokio::{
    io::AsyncReadExt,
    process::{Child, Command},
    sync::watch,
    task::JoinHandle,
    time::{Instant, sleep_until, timeout},
};

pub(super) struct BackendChild {
    pub(super) child: Child,
    group: Option<i32>,
    _liveness: std::io::PipeWriter,
    _write_token: TokenLease,
    stderr: JoinHandle<io::Result<()>>,
    pub(super) last_line: watch::Receiver<String>,
    /// The parent's attachment to the worker this child serves, or None when it serves none.
    pub(super) worker: Option<WorkerAttachment>,
    /// The generation of that worker's session, kept after the attachment moves to its exchange.
    generation: Option<u64>,
}

/// How a drained child ended: its status, and whether the drain sent the SIGKILL that ended a
/// leader still alive at the grace's end. A leader that exited on its own reads false even when
/// the drain then killed descendants it left in the group.
pub(super) struct Drained {
    pub(super) status: ExitStatus,
    pub(super) leader_killed: bool,
}

impl BackendChild {
    pub(super) async fn spawn(
        config: &BackendConfig,
        generations: Option<&GenerationSource>,
    ) -> Result<Self> {
        // A Rust-mode spawn draws its generation once, here, and the attachment serves that
        // session. A source that yields no session is a spawn failure.
        let worker = match generations {
            Some(source) => {
                let session = WorkerSession::spawn(source)
                    .map_err(|error| anyhow::anyhow!("worker session: {error:?}"))?;
                Some(attach(session).context("attach the worker channel")?)
            }
            None => None,
        };
        let (worker, worker_fds, worker_raw) = match worker {
            Some(WorkerSpawn {
                attachment,
                child_fds,
                channel_fd,
                credential_fd,
            }) => (
                Some(attachment),
                child_fds,
                Some((channel_fd, credential_fd)),
            ),
            None => (None, Vec::new(), None),
        };
        let (reader, writer) = std::io::pipe()?;
        let read_fd = reader.as_raw_fd();
        // The secret rides its own pipe, filled and closed before spawn so the
        // child reads it to EOF. spawn_bounded owns its read end until spawn returns.
        let secret = match config.front_door_secret.as_deref() {
            Some(secret) => {
                let (secret_reader, mut secret_writer) = std::io::pipe()?;
                secret_writer.write_all(secret.as_bytes())?;
                Some(secret_reader)
            }
            None => None,
        };
        let secret_fd = secret.as_ref().map(AsRawFd::as_raw_fd);
        let executable = config.command.first().context("backend command is empty")?;
        let mut command = Command::new(executable);
        command
            .args(&config.command[1..])
            .envs(&config.environment)
            .env("GOBBY_HOME", &config.home)
            .env_remove("GOBBY_SINGLETON_LOCK_FD")
            .env_remove("GOBBY_PARENT_FD")
            .env("GOBBY_SUPERVISOR_FD", read_fd.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::inherit())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        command.process_group(0);
        if let Some(fd) = secret_fd {
            command.env("GOBBY_FRONT_DOOR_SECRET_FD", fd.to_string());
        }
        // The worker's descriptors and their variables are set in this one step, so a child never
        // sees the marker without the descriptors it names.
        if let Some((channel_fd, credential_fd)) = worker_raw {
            command
                .env(WORKER_MARKER_ENV, "1")
                .env(WORKER_CHANNEL_FD_ENV, channel_fd.to_string())
                .env(WORKER_CREDENTIAL_FD_ENV, credential_fd.to_string());
        }
        // The raw numbers the child must keep, captured as plain integers so that pre_exec
        // allocates nothing.
        let inherited = [
            Some(read_fd),
            secret_fd,
            worker_raw.map(|(channel, _)| channel),
            worker_raw.map(|(_, credential)| credential),
        ];
        let mut seal = seal_plan()?;
        // SAFETY: this closure runs only in the child after fork. It calls only
        // async-signal-safe descriptor operations, reads captured integers and writes
        // only into the listing buffer the parent allocated.
        // Seal all inherited FDs; only the descriptors captured in `inherited` survive.
        unsafe {
            command.pre_exec(move || {
                seal_inherited_descriptors(&mut seal)?;
                for fd in inherited.into_iter().flatten() {
                    let flags = libc::fcntl(fd, libc::F_GETFD);
                    if flags < 0 || libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        // The helper owns every descriptor the child inherits until command.spawn returns, so the
        // raw numbers that pre_exec captures stay valid even when the caller gives up at the
        // deadline. The parent's copies of the child ends close when the helper drops them.
        let mut read_ends: Vec<OwnedFd> = vec![OwnedFd::from(reader)];
        read_ends.extend(secret.map(OwnedFd::from));
        read_ends.extend(worker_fds);
        let mut child = spawn_bounded(read_ends, move || command.spawn(), SPAWN_DEADLINE).await?;
        let group = i32::try_from(child.id().context("spawned backend has no PID")?)?;
        let mut token = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut token);
        let token = URL_SAFE_NO_PAD.encode(token);
        // Installed before delivery, so the child never presents an unknown token.
        let write_token = config.write_token.install(token.clone());
        match (&writer).write_all(format!("{token}\n").as_bytes()) {
            // A child that already exited is reaped by supervision as a crash.
            Err(error) if error.kind() != io::ErrorKind::BrokenPipe => {
                return Err(error).context("deliver backend write token");
            }
            _ => {}
        }
        let mut stderr = child.stderr.take().context("backend stderr pipe missing")?;
        let (last, last_line) = watch::channel(String::new());
        let stderr = tokio::spawn(async move {
            let mut bytes = [0u8; 1024];
            let mut line = Vec::new();
            loop {
                let count = stderr.read(&mut bytes).await?;
                for byte in &bytes[..count] {
                    if *byte == b'\n' {
                        publish_line(&mut line, &last)
                    } else {
                        // Retain a bounded last line even for malformed output.
                        if line.len() == 4096 {
                            publish_line(&mut line, &last)
                        }
                        line.push(*byte);
                    }
                }
                if count == 0 {
                    publish_line(&mut line, &last);
                    return Ok(());
                }
            }
        });
        Ok(Self {
            child,
            group: Some(group),
            _liveness: writer,
            _write_token: write_token,
            stderr,
            last_line,
            generation: worker.as_ref().map(|worker| worker.session.generation()),
            worker,
        })
    }

    /// The generation of the worker session this child serves, or None when it serves none.
    pub(super) fn worker_generation(&self) -> Option<u64> {
        self.generation
    }

    pub(super) async fn finish_stderr(&mut self) {
        match timeout(Duration::from_millis(250), &mut self.stderr).await {
            Ok(Ok(Ok(()))) => {}
            Ok(Ok(Err(error))) => {
                tracing::warn!(target: "gobby.lifecycle", "backend stderr read: {error}");
            }
            Ok(Err(error)) => {
                tracing::warn!(target: "gobby.lifecycle", "backend stderr task: {error}");
            }
            Err(_) => self.stderr.abort(), // A descendant may retain the output pipe.
        }
    }

    pub(super) async fn drain(&mut self, deadline: Duration) -> Result<Drained> {
        if !self.signal_owned_group(libc::SIGTERM)? {
            self.group = None;
            let status = self.child.wait().await?;
            self.finish_stderr().await;
            return Ok(Drained {
                status,
                leader_killed: false,
            });
        }
        // A Python-mode runner has no worker generation and no admission watch, so its drain
        // keeps the group leader unreaped through the whole grace: its PID cannot be reused for
        // an unrelated group even if a launcher exits before its TERM-ignoring descendant. Then
        // it kills and reaps the command. The leader was killed only when SIGKILL ended it.
        if self.generation.is_none() {
            sleep_until(Instant::now() + deadline).await;
            let sent = self.kill_group()?;
            let status = timeout(Duration::from_secs(5), self.child.wait()).await??;
            self.finish_stderr().await;
            return Ok(Drained {
                status,
                leader_killed: drain_killed_leader(sent, true, status),
            });
        }
        // A Rust-mode drain returns when the leader exits inside the grace, so its caller closes
        // admission at the exit. The exit is observed without reaping, so the exited leader still
        // holds the group ID while any descendant it left is killed at once, as the wait loop
        // kills a group whose leader exited on its own. A leader still alive at the grace's end
        // is killed with its group. Either way the leader is reaped only after the kill.
        let past_grace = tokio::select! {
            exited = self.leader_exit() => {
                exited?;
                false
            }
            () = sleep_until(Instant::now() + deadline) => true,
        };
        let sent = self.kill_group()?;
        let status = timeout(Duration::from_secs(5), self.child.wait()).await??;
        self.finish_stderr().await;
        Ok(Drained {
            status,
            leader_killed: drain_killed_leader(sent, past_grace, status),
        })
    }

    /// Resolves once the group leader has exited, leaving it unreaped: its PID, and with it the
    /// group ID, stays reserved until `child.wait()` collects the status, so the group can still
    /// be signalled as this supervisor's own. Resolves at once when the leader is already reaped.
    pub(super) fn leader_exit(&self) -> impl Future<Output = io::Result<()>> + Send + 'static {
        let wait = self
            .group
            .map(|leader| tokio::task::spawn_blocking(move || wait_exited_unreaped(leader)));
        async move {
            match wait {
                Some(wait) => wait.await.map_err(io::Error::other)?,
                None => Ok(()),
            }
        }
    }

    /// Signals the owned group. Returns whether the signal was delivered. Once the leader is no
    /// longer this process's unreaped child, its PID and the group ID may name an unrelated
    /// process, so ownership ends there and nothing is signalled.
    pub(super) fn signal_owned_group(&mut self, signal: i32) -> io::Result<bool> {
        let Some(group) = self.group else {
            return Ok(false);
        };
        if !leader_unreaped(group)? {
            self.group = None;
            return Ok(false);
        }
        match signal_group(group, signal) {
            // Darwin reports EPERM when every group member is a zombie. Accept
            // that completion only when the leader is reaped or has exited;
            // a live leader keeps its permission error.
            Err(error)
                if cfg!(target_os = "macos")
                    && error.raw_os_error() == Some(libc::EPERM)
                    && (self.child.try_wait()?.is_some() || leader_has_exited(group)) =>
            {
                Ok(false)
            }
            result => result,
        }
    }

    /// Kills the owned group. Returns whether SIGKILL was delivered to it.
    pub(super) fn kill_group(&mut self) -> io::Result<bool> {
        let sent = self.signal_owned_group(libc::SIGKILL)?;
        self.group = None;
        Ok(sent)
    }
}

/// Whether a drain's SIGKILL ended the group leader. A kill that found no group sent nothing,
/// and a leader reaped inside the grace was not running when it was sent. A leader that exited
/// on its own just as the grace ended, with a descendant left in the group, takes the delivered
/// kill as a zombie and keeps its own status.
pub(super) fn drain_killed_leader(sent: bool, past_grace: bool, status: ExitStatus) -> bool {
    sent && past_grace && status.signal() == Some(libc::SIGKILL)
}

impl Drop for BackendChild {
    fn drop(&mut self) {
        self.stderr.abort();
        if let Err(error) = self.kill_group() {
            tracing::warn!(target: "gobby.lifecycle", "backend group cleanup: {error}");
        }
    }
}

/// Whether the kernel no longer shows `pid` as a live process while `waitpid` has not reaped it.
/// Darwin hides an exited leader from `proc_pidinfo` (ESRCH) before `waitpid` reports it, and a
/// live leader is always visible to it, so this identifies a leader that has finished exiting.
#[cfg(target_os = "macos")]
fn leader_has_exited(pid: i32) -> bool {
    // SAFETY: proc_bsdinfo is a C POD struct; proc_pidinfo receives its exact size
    // and a writable pointer that lives through the call.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let read =
        unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size) };
    read <= 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

#[cfg(not(target_os = "macos"))]
fn leader_has_exited(_pid: i32) -> bool {
    false
}

/// Blocks until child `pid` has exited, without reaping it (`WNOWAIT`).
fn wait_exited_unreaped(pid: i32) -> io::Result<()> {
    loop {
        // SAFETY: siginfo_t is a C POD struct; waitid writes only into it.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: waitid with WNOWAIT only observes this process's own child; it reaps nothing.
        let waited = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &raw mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        if waited == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EINTR) => continue,
            // Already reaped: there is no exit left to observe.
            Some(libc::ECHILD) => return Ok(()),
            _ => return Err(error),
        }
    }
}

/// Whether `pid` is still this process's child, running or exited but not yet reaped. Only then
/// does its PID, and the group ID it leads, still name what this process spawned.
fn leader_unreaped(pid: i32) -> io::Result<bool> {
    // SAFETY: siginfo_t is a C POD struct; waitid writes only into it.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: WNOHANG | WNOWAIT neither blocks nor reaps; waitid only reports the child's state.
    let waited = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            &raw mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if waited == 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::ECHILD) => Ok(false),
        Some(libc::EINTR) => leader_unreaped(pid),
        _ => Err(error),
    }
}

fn signal_group(group: i32, signal: i32) -> io::Result<bool> {
    // SAFETY: spawn creates a new group whose ID is the directly owned child PID.
    // Negative ID signals that group, never the supervisor's process group.
    if unsafe { libc::kill(-group, signal) } == 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ESRCH) {
        Ok(false)
    } else {
        Err(error)
    }
}

fn publish_line(line: &mut Vec<u8>, last: &watch::Sender<String>) {
    let text = String::from_utf8_lossy(line).trim().to_string();
    if !text.is_empty() {
        crate::logging::raw_stderr(&text);
        last.send_replace(text);
    }
    line.clear();
}
