//! The backend child process: its spawn, stderr capture and process-group signalling, and the
//! supervisor's reporting wait on the lease lock.

use super::{
    BackendConfig,
    spawn::{SPAWN_DEADLINE, seal_inherited_descriptors, seal_plan, spawn_bounded},
};
use crate::lease::{NamedGuard, NamedLock};
use crate::lifecycle::{
    worker_channel::{
        WORKER_CHANNEL_FD_ENV, WORKER_CREDENTIAL_FD_ENV, WORKER_MARKER_ENV, WorkerAttachment,
        WorkerSpawn, attach,
    },
    worker_handshake::{GenerationSource, WorkerSession},
};
use anyhow::{Context, Result, bail};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use gobby_terminals::write_api::TokenLease;
use rand::RngCore;
use std::{
    io::{self, Write as _},
    os::fd::{AsRawFd, OwnedFd},
    process::{ExitStatus, Stdio},
    time::Duration,
};
use tokio::{
    io::AsyncReadExt,
    process::{Child, Command},
    sync::watch,
    task::JoinHandle,
    time::{Instant, sleep, sleep_until, timeout, timeout_at},
};

use crate::lifecycle::stop::budget::KILL_REAP;

/// How often the Rust-mode drain checks whether the group leader has exited.
const LEADER_POLL: Duration = Duration::from_millis(50);
/// How long `finish_stderr` waits for the output pipe to close after the reap.
const STDERR_SETTLE: Duration = Duration::from_millis(250);

pub(crate) struct BackendChild {
    pub(super) child: Child,
    pub(super) group: Option<i32>,
    _liveness: std::io::PipeWriter,
    _write_token: TokenLease,
    stderr: JoinHandle<io::Result<()>>,
    pub(super) last_line: watch::Receiver<String>,
    /// The parent's attachment to the worker this child serves, or None when it serves none.
    pub(super) worker: Option<WorkerAttachment>,
    /// Whether the leader was still unreaped at the last group sweep.
    #[cfg(test)]
    pub(super) leader_unreaped_at_sweep: Option<bool>,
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
            worker,
            #[cfg(test)]
            leader_unreaped_at_sweep: None,
        })
    }

    /// The generation of the worker session this child serves, or None when it serves none.
    #[cfg(test)]
    pub(super) fn worker_generation(&self) -> Option<u64> {
        self.worker
            .as_ref()
            .map(|worker| worker.session.generation())
    }

    pub(super) async fn finish_stderr(&mut self) {
        match timeout(STDERR_SETTLE, &mut self.stderr).await {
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

    pub(super) async fn drain(&mut self, deadline: Duration) -> Result<ExitStatus> {
        if !self.signal_owned_group(libc::SIGTERM)? {
            self.group = None;
            let status = self.child.wait().await?;
            self.finish_stderr().await;
            return Ok(status);
        }
        // Keep the group leader unreaped through the grace window: its PID
        // cannot be reused for an unrelated group even if a launcher exits
        // before its TERM-ignoring descendant. Then kill and reap the command.
        sleep_until(Instant::now() + deadline).await;
        self.kill_group()?;
        let status = timeout(Duration::from_secs(5), self.child.wait()).await??;
        self.finish_stderr().await;
        Ok(status)
    }

    /// The Rust-mode drain: SIGTERM to the owned group, a wait for the leader until
    /// `worker_deadline(sigterm_at)`, then always a sweep of the group, with the reap and the
    /// stderr settle inside `KILL_REAP` of it (W3).
    pub(super) async fn drain_until(
        &mut self,
        worker_deadline: impl FnOnce(Instant) -> Instant,
    ) -> Result<ExitStatus> {
        let signalled = self.signal_owned_group(libc::SIGTERM)?;
        let deadline = worker_deadline(Instant::now());
        let Some(leader) = self.group.filter(|_| signalled) else {
            // No owned group: wait for the leader alone up to the deadline, then kill it.
            self.group = None;
            if let Ok(status) = timeout_at(deadline, self.child.wait()).await {
                let status = status?;
                self.finish_stderr().await;
                return Ok(status);
            }
            self.child.start_kill()?;
            return self.reap_by(Instant::now() + KILL_REAP).await;
        };
        // Poll the leader without reaping it, so its PID still names the group at the sweep: a
        // descendant it leaves behind dies with the group even when the leader exits first.
        while !leader_has_exited(leader) {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            sleep_until(deadline.min(now + LEADER_POLL)).await;
        }
        self.kill_group()?;
        self.reap_by(Instant::now() + KILL_REAP).await
    }

    pub(super) fn signal_owned_group(&mut self, signal: i32) -> io::Result<bool> {
        let Some(group) = self.group else {
            return Ok(false);
        };
        match signal_group(group, signal) {
            // Darwin reports EPERM when every group member is a zombie, and also when a live
            // member refuses the signal. Accept that completion only when the leader has exited
            // and no live member remains; otherwise the permission error stands. Both checks
            // leave the leader unreaped, so its PID pins the group ID throughout, and a group
            // taken for complete is disowned before any caller reaps the leader.
            Err(error)
                if cfg!(target_os = "macos")
                    && error.raw_os_error() == Some(libc::EPERM)
                    && leader_has_exited(group)
                    && group_is_complete(group) =>
            {
                self.group = None;
                Ok(false)
            }
            result => result,
        }
    }

    /// Waits for the leader's own exit, then sweeps its group and reaps it. The leader stays
    /// unreaped until the sweep, so its PID still names the group the sweep kills (E5).
    pub(super) async fn wait_and_sweep(&mut self) -> Result<ExitStatus> {
        let Some(leader) = self.group else {
            return Ok(self.child.wait().await?);
        };
        while !leader_has_exited(leader) {
            sleep(LEADER_POLL).await;
        }
        self.kill_group()?;
        Ok(timeout(KILL_REAP, self.child.wait()).await??)
    }

    /// Reaps the swept leader and settles stderr inside one window that ends at `reap_end`: the
    /// reap gets all but `finish_stderr`'s bound, and the settle gets that bound.
    async fn reap_by(&mut self, reap_end: Instant) -> Result<ExitStatus> {
        let status = timeout_at(reap_end - STDERR_SETTLE, self.child.wait()).await??;
        self.finish_stderr().await;
        Ok(status)
    }

    pub(super) fn kill_group(&mut self) -> io::Result<()> {
        #[cfg(test)]
        if self.group.is_some() {
            self.leader_unreaped_at_sweep = Some(self.child.id().is_some());
        }
        // The group is disowned even when the signal fails, so nothing signals its ID again,
        // Drop included, once a caller may have reaped the leader.
        let signalled = self.signal_owned_group(libc::SIGKILL);
        self.group = None;
        signalled.map(drop)
    }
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
pub(super) fn leader_has_exited(pid: i32) -> bool {
    // SAFETY: proc_bsdinfo is a C POD struct; proc_pidinfo receives its exact size
    // and a writable pointer that lives through the call.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let read =
        unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size) };
    read <= 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

/// Whether process group `group` holds no live member. Darwin's group kill reports EPERM both
/// for an all-zombie group and for a live member that refuses the signal, so only this listing
/// tells them apart.
#[cfg(target_os = "macos")]
pub(super) fn group_is_complete(group: i32) -> bool {
    group_is_complete_from(group, || list_group(group), member_is_live)
}

/// The completion rule over an injected group `list` and member liveness probe `is_live`.
///
/// - The unreaped zombie leader is always listed, so a listing without it is unreadable. That
///   covers libproc's zero, which it returns both for a failed call and for an empty group.
/// - Every member of the checked listing must be non-live.
/// - A confirming listing must name only checked members. A member live at the first listing
///   could fork after it, but a member found non-live stays non-live, so a confirming listing
///   inside the checked set proves every member it names was non-live when it was taken. This
///   assumes no PID is reused inside the group between the two listings.
#[cfg(target_os = "macos")]
pub(super) fn group_is_complete_from(
    leader: i32,
    mut list: impl FnMut() -> Option<Vec<libc::pid_t>>,
    is_live: impl Fn(libc::pid_t) -> bool,
) -> bool {
    let Some(checked) = list() else {
        return false;
    };
    if !checked.contains(&leader) || checked.iter().any(|&member| is_live(member)) {
        return false;
    }
    list().is_some_and(|confirmed| confirmed.iter().all(|member| checked.contains(member)))
}

/// The positive PIDs `proc_listpgrppids` lists for `group`, or `None` for a negative return or
/// a full buffer. libproc returns the member count, not a byte count, and returns zero for a
/// failed call; `group_is_complete_from` rejects that empty listing by its leader rule.
#[cfg(target_os = "macos")]
fn list_group(group: i32) -> Option<Vec<libc::pid_t>> {
    const SLOTS: usize = 256;
    let mut members = [0 as libc::pid_t; SLOTS];
    let size = libc::c_int::try_from(std::mem::size_of_val(&members)).ok()?;
    // SAFETY: the buffer is writable for `size` bytes and lives through the call.
    let read = unsafe { libc::proc_listpgrppids(group, members.as_mut_ptr().cast(), size) };
    let listed = usize::try_from(read)
        .ok()
        .filter(|&listed| listed < SLOTS)?;
    Some(
        members[..listed]
            .iter()
            .copied()
            .filter(|&member| member > 0)
            .collect(),
    )
}

/// Whether `pid` is a process other than a zombie. A zombie reads ESRCH or reports SZOMB; any
/// other failure to read the process counts as live.
#[cfg(target_os = "macos")]
fn member_is_live(pid: i32) -> bool {
    // SAFETY: proc_bsdinfo is a C POD struct; proc_pidinfo receives its exact size
    // and a writable pointer that lives through the call.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let read =
        unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size) };
    if read == size {
        return info.pbi_status != libc::SZOMB;
    }
    !(read <= 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH))
}

/// Only Darwin's EPERM branch asks; elsewhere a group is never taken for complete.
#[cfg(not(target_os = "macos"))]
fn group_is_complete(_group: i32) -> bool {
    false
}

/// Whether `pid` has exited, read with `WNOWAIT` so the zombie stays unreaped and its PID
/// keeps naming the group.
#[cfg(not(target_os = "macos"))]
pub(super) fn leader_has_exited(pid: i32) -> bool {
    let Ok(id) = libc::id_t::try_from(pid) else {
        return false;
    };
    // SAFETY: siginfo_t is a C POD struct; waitid receives a writable pointer that lives
    // through the call, and WNOWAIT leaves the child waitable for its reap.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let waited = unsafe {
        libc::waitid(
            libc::P_PID,
            id,
            &raw mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    // SAFETY: waitid filled `info`; with WNOHANG an unexited child leaves si_pid zero.
    waited == 0 && unsafe { info.si_pid() } != 0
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

/// Takes `lock` for the supervisor. While another task holds it, reports through `reporter` at
/// each `interval`, and gives up once `limit` has passed, naming the holder.
pub(super) async fn lock_reporting<'a, T>(
    lock: &'a NamedLock<T>,
    interval: Duration,
    limit: Duration,
    reporter: &(dyn Fn(&str) + Send + Sync),
) -> Result<NamedGuard<'a, T>> {
    let started = Instant::now();
    loop {
        let remaining = limit.saturating_sub(started.elapsed());
        if let Ok(guard) =
            timeout(interval.min(remaining), lock.lock_as("backend supervisor")).await
        {
            return Ok(guard);
        }
        // The attempt that ran out the remaining budget is the last one.
        if remaining <= interval {
            bail!(
                "backend supervisor gave up after {limit:?} waiting on the lease lock, held by {}",
                lock.holder()
            );
        }
        reporter(&format!(
            "backend supervisor waiting on the lease lock held by {}",
            lock.holder()
        ));
    }
}
