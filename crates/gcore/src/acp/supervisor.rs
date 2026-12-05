//! External watchdog (`child_supervisor.py`): the provider runs in its own process
//! group under an independent supervisor that reaps it and its descendants when the
//! owner stops, dies or the provider exits.

use std::ffi::{OsStr, OsString};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::{ChildEnvironment, ClientError, SupervisorCommand};

const POLL_INTERVAL_MS: libc::c_int = 1000;
const CLEANUP_POLL: Duration = Duration::from_millis(50);
const GROUP_GRACE: Duration = Duration::from_secs(2);
const ROOT_GRACE: Duration = Duration::from_secs(1);

#[derive(Serialize, Deserialize)]
struct LaunchRequest {
    owner: u32,
    argv: Vec<Vec<u8>>,
    env: Vec<(Vec<u8>, Vec<u8>)>,
    cwd: Vec<u8>,
}

#[derive(Serialize, Deserialize)]
enum LaunchReply {
    Spawned { pid: i32 },
    Failed { error: String },
}

/// The watchdog child plus the owner end of its liveness channel.
pub(crate) struct Supervised {
    pub(crate) watchdog: tokio::process::Child,
    _channel: UnixStream,
    provider: i32,
}

fn set_cloexec(fd: RawFd, enabled: bool) -> io::Result<()> {
    // SAFETY: F_GETFD/F_SETFD only read and write descriptor flags of `fd`.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        if flags < 0 {
            return Err(io::Error::last_os_error());
        }
        let flags = if enabled {
            flags | libc::FD_CLOEXEC
        } else {
            flags & !libc::FD_CLOEXEC
        };
        if libc::fcntl(fd, libc::F_SETFD, flags) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

fn launch_error(context: &str, error: impl std::fmt::Display) -> ClientError {
    ClientError::Launch(format!("{context}: {error}"))
}

/// Start the watchdog with argv `[exe, dispatch_arg, fd]`, send the launch request
/// over the inherited channel and wait for the provider PID.
pub(crate) async fn launch(
    command: &SupervisorCommand,
    argv: &[OsString],
    env: &ChildEnvironment,
    cwd: &Path,
) -> Result<Supervised, ClientError> {
    let (channel, endpoint) =
        UnixStream::pair().map_err(|error| launch_error("ACP supervisor channel", error))?;
    let fd = endpoint.as_raw_fd();
    let mut watchdog = tokio::process::Command::new(&command.executable);
    watchdog
        .arg(&command.dispatch_arg)
        .arg(fd.to_string())
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // SAFETY: the hook runs between fork and exec and only calls fcntl, which is
    // async-signal-safe, on the descriptor the watchdog must inherit.
    unsafe {
        watchdog.pre_exec(move || set_cloexec(fd, false));
    }
    let mut child = watchdog
        .spawn()
        .map_err(|error| launch_error("failed to start the ACP supervisor", error))?;
    drop(watchdog);
    drop(endpoint);

    let request = LaunchRequest {
        owner: std::process::id(),
        argv: argv.iter().map(|arg| arg.as_bytes().to_vec()).collect(),
        env: env
            .iter()
            .map(|(key, value)| (key.as_bytes().to_vec(), value.as_bytes().to_vec()))
            .collect(),
        cwd: cwd.as_os_str().as_bytes().to_vec(),
    };
    let exchange = tokio::task::spawn_blocking(move || -> io::Result<(UnixStream, Vec<u8>)> {
        let mut channel = channel;
        let body = serde_json::to_vec(&request)?;
        channel.write_all(&(body.len() as u64).to_be_bytes())?;
        channel.write_all(&body)?;
        let mut reply = Vec::new();
        let mut byte = [0_u8; 1];
        loop {
            match channel.read(&mut byte) {
                Ok(0) => break,
                Ok(_) if byte[0] == b'\n' => break,
                Ok(_) => reply.push(byte[0]),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        Ok((channel, reply))
    })
    .await
    .map_err(|error| launch_error("ACP supervisor exchange", error))?;
    let failure = match exchange {
        Ok((channel, reply)) => match serde_json::from_slice::<LaunchReply>(&reply) {
            Ok(LaunchReply::Spawned { pid }) => {
                return Ok(Supervised {
                    watchdog: child,
                    _channel: channel,
                    provider: pid,
                });
            }
            Ok(LaunchReply::Failed { error }) => {
                launch_error("failed to start the ACP provider", error)
            }
            Err(_) => ClientError::Launch(
                "ACP supervisor exited before reporting the provider launch".into(),
            ),
        },
        Err(error) => launch_error("ACP supervisor exchange", error),
    };
    let _ = child.wait().await;
    Err(failure)
}

impl Supervised {
    /// Ask the watchdog to run its cleanup ladder.
    pub(crate) fn terminate(&self) {
        if let Some(pid) = self.watchdog.id().and_then(|pid| i32::try_from(pid).ok()) {
            // SAFETY: signalling our own unreaped watchdog child; the PID cannot be reused.
            unsafe { libc::kill(pid, libc::SIGTERM) };
        }
    }

    /// Kill the provider group and the watchdog.
    pub(crate) fn kill(&mut self) {
        if self.provider > 0 {
            // SAFETY: the provider leads its own group, so this signals only that group.
            unsafe { libc::killpg(self.provider, libc::SIGKILL) };
        }
        let _ = self.watchdog.start_kill();
    }
}

// ---------------------------------------------------------------------------
// Watchdog process
// ---------------------------------------------------------------------------

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_stop(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

extern "C" fn on_child(_: libc::c_int) {}

fn install_handler(signal: libc::c_int, handler: extern "C" fn(libc::c_int)) {
    // SAFETY: a zeroed sigaction is valid; the handlers only touch an atomic, and
    // omitting SA_RESTART lets the signal interrupt poll so the loop rechecks state.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = handler as usize;
        action.sa_flags = 0;
        libc::sigemptyset(&mut action.sa_mask);
        libc::sigaction(signal, &action, std::ptr::null_mut());
    }
}

fn owner_alive(channel: &UnixStream, owner: u32) -> bool {
    // SAFETY: getppid has no preconditions.
    let parent = unsafe { libc::getppid() };
    if u32::try_from(parent).ok() != Some(owner) {
        return false;
    }
    let mut byte = 0_u8;
    // SAFETY: a one-byte peek into a valid local buffer on an owned socket.
    let peeked = unsafe {
        libc::recv(
            channel.as_raw_fd(),
            (&raw mut byte).cast(),
            1,
            libc::MSG_PEEK | libc::MSG_DONTWAIT,
        )
    };
    peeked != 0
        && (peeked > 0 || {
            let error = io::Error::last_os_error().kind();
            matches!(
                error,
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            )
        })
}

fn read_request(channel: &mut UnixStream) -> io::Result<Option<LaunchRequest>> {
    let mut length = [0_u8; 8];
    match channel.read_exact(&mut length) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error),
    }
    let length = usize::try_from(u64::from_be_bytes(length))
        .map_err(|_| io::Error::from(io::ErrorKind::InvalidData))?;
    let mut body = vec![0_u8; length];
    match channel.read_exact(&mut body) {
        Ok(()) => Ok(Some(serde_json::from_slice(&body)?)),
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Ok(None),
        Err(error) => Err(error),
    }
}

fn reply(channel: &mut UnixStream, message: &LaunchReply) {
    if let Ok(mut line) = serde_json::to_vec(message) {
        line.push(b'\n');
        let _ = channel.write_all(&line);
    }
}

fn detach_stdio() {
    let Ok(null) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/null")
    else {
        return;
    };
    for target in 0..=2 {
        // SAFETY: duplicating an open descriptor onto the standard descriptors.
        unsafe { libc::dup2(null.as_raw_fd(), target) };
    }
}

/// Private host dispatch for the independent watchdog. `endpoint` is the inherited
/// channel descriptor. Returns the process exit code.
pub fn supervisor_main(endpoint: &OsStr) -> Result<i32, ClientError> {
    let fd: RawFd = endpoint
        .to_str()
        .and_then(|text| text.parse().ok())
        .filter(|fd| *fd > 2)
        .ok_or_else(|| ClientError::Launch("invalid ACP supervisor endpoint".into()))?;
    // SAFETY: the owner passed this descriptor for the watchdog's exclusive use.
    let mut channel = unsafe { UnixStream::from_raw_fd(fd) };
    set_cloexec(fd, true)?;
    install_handler(libc::SIGTERM, on_stop);
    install_handler(libc::SIGINT, on_stop);
    install_handler(libc::SIGCHLD, on_child);

    let Some(request) = read_request(&mut channel)? else {
        return Ok(0);
    };
    if STOP.load(Ordering::SeqCst) || !owner_alive(&channel, request.owner) {
        return Ok(0);
    }
    let Some((program, args)) = request.argv.split_first() else {
        reply(
            &mut channel,
            &LaunchReply::Failed {
                error: "empty provider argv".into(),
            },
        );
        return Ok(1);
    };
    let mut command = std::process::Command::new(OsStr::from_bytes(program));
    command
        .args(args.iter().map(|arg| OsString::from_vec(arg.clone())))
        .env_clear()
        .envs(
            request
                .env
                .iter()
                .map(|(key, value)| (OsStr::from_bytes(key), OsStr::from_bytes(value))),
        )
        .current_dir(OsStr::from_bytes(&request.cwd))
        .process_group(0);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            reply(
                &mut channel,
                &LaunchReply::Failed {
                    error: error.to_string(),
                },
            );
            return Ok(1);
        }
    };
    let provider = i32::try_from(child.id()).unwrap_or(0);
    reply(&mut channel, &LaunchReply::Spawned { pid: provider });
    detach_stdio();

    let mut tracked = Vec::new();
    let exit = loop {
        if let Ok(Some(status)) = child.try_wait() {
            break Some(status);
        }
        if STOP.load(Ordering::SeqCst) || !owner_alive(&channel, request.owner) {
            break None;
        }
        descendants::track(provider, &mut tracked);
        let mut poll = libc::pollfd {
            fd: channel.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd; EINTR from SIGCHLD or SIGTERM simply loops.
        unsafe { libc::poll(&raw mut poll, 1, POLL_INTERVAL_MS) };
    };
    let exit = cleanup(&mut child, provider, &mut tracked, exit);
    Ok(match exit {
        Some(status) if !STOP.load(Ordering::SeqCst) => status
            .code()
            .or_else(|| status.signal().map(|signal| 128 + signal))
            .unwrap_or(1),
        _ => 0,
    })
}

fn signal_tree(provider: i32, tracked: &[descendants::Tracked], signal: libc::c_int) {
    // SAFETY: the provider leads its own group; tracked PIDs are signalled only while
    // their recorded start time still identifies them.
    unsafe {
        libc::killpg(provider, signal);
        for process in tracked.iter().filter(|process| process.is_alive()) {
            libc::kill(process.pid, signal);
        }
    }
}

fn group_alive(provider: i32) -> bool {
    // SAFETY: signal zero only probes the provider's group.
    unsafe { libc::killpg(provider, 0) == 0 }
}

fn settle(
    child: &mut std::process::Child,
    exit: &mut Option<std::process::ExitStatus>,
    provider: i32,
    tracked: &[descendants::Tracked],
    limit: Duration,
) -> bool {
    let deadline = Instant::now() + limit;
    loop {
        if exit.is_none() {
            *exit = child.try_wait().ok().flatten();
        }
        let quiet = exit.is_some()
            && !group_alive(provider)
            && !tracked.iter().any(descendants::Tracked::is_alive);
        if quiet || Instant::now() >= deadline {
            return quiet;
        }
        std::thread::sleep(CLEANUP_POLL);
    }
}

fn cleanup(
    child: &mut std::process::Child,
    provider: i32,
    tracked: &mut Vec<descendants::Tracked>,
    mut exit: Option<std::process::ExitStatus>,
) -> Option<std::process::ExitStatus> {
    descendants::track(provider, tracked);
    signal_tree(provider, tracked, libc::SIGTERM);
    if !settle(child, &mut exit, provider, tracked, GROUP_GRACE) {
        signal_tree(provider, tracked, libc::SIGKILL);
        settle(child, &mut exit, provider, tracked, GROUP_GRACE);
    }
    if exit.is_none() {
        let deadline = Instant::now() + ROOT_GRACE;
        while exit.is_none() && Instant::now() < deadline {
            exit = child.try_wait().ok().flatten();
            std::thread::sleep(CLEANUP_POLL);
        }
        if exit.is_none() {
            let _ = child.kill();
            let deadline = Instant::now() + ROOT_GRACE;
            while exit.is_none() && Instant::now() < deadline {
                exit = child.try_wait().ok().flatten();
                std::thread::sleep(CLEANUP_POLL);
            }
        }
    }
    exit
}

mod descendants {
    /// A descendant identified by PID and kernel start time.
    #[derive(Clone, Copy, PartialEq, Eq)]
    pub(super) struct Tracked {
        pub(super) pid: i32,
        start: u64,
    }

    impl Tracked {
        pub(super) fn is_alive(&self) -> bool {
            start_time(self.pid) == Some(self.start)
        }
    }

    /// Add every current descendant of `root` not already tracked.
    pub(super) fn track(root: i32, tracked: &mut Vec<Tracked>) {
        let mut frontier = vec![root];
        while let Some(parent) = frontier.pop() {
            for pid in children(parent) {
                if let Some(start) = start_time(pid) {
                    let process = Tracked { pid, start };
                    if !tracked.contains(&process) {
                        tracked.push(process);
                    }
                    frontier.push(pid);
                }
            }
        }
    }

    #[cfg(target_os = "macos")]
    const PROC_PPID_ONLY: u32 = 6;

    #[cfg(target_os = "macos")]
    fn children(parent: i32) -> Vec<i32> {
        let Ok(parent) = u32::try_from(parent) else {
            return Vec::new();
        };
        let mut pids = vec![0_i32; 4096];
        let size = libc::c_int::try_from(pids.len() * size_of::<i32>()).unwrap_or(0);
        // SAFETY: the buffer holds `size` bytes and the kernel writes at most that many.
        let written =
            unsafe { libc::proc_listpids(PROC_PPID_ONLY, parent, pids.as_mut_ptr().cast(), size) };
        let count = usize::try_from(written).unwrap_or(0) / size_of::<i32>();
        pids.truncate(count.min(pids.len()));
        pids.retain(|&pid| pid > 0);
        pids
    }

    #[cfg(target_os = "macos")]
    fn start_time(pid: i32) -> Option<u64> {
        let size = libc::c_int::try_from(size_of::<libc::proc_bsdinfo>()).ok()?;
        let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
        // SAFETY: `info` holds exactly one proc_bsdinfo of `size` bytes.
        let written = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                info.as_mut_ptr().cast(),
                size,
            )
        };
        if written != size {
            return None;
        }
        // SAFETY: zeroed is valid for this struct and the kernel filled it completely.
        let info = unsafe { info.assume_init() };
        Some(info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec)
    }

    #[cfg(target_os = "linux")]
    fn stat_fields(pid: i32) -> Option<(i32, u64)> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let fields: Vec<&str> = stat.rsplit_once(')')?.1.split_whitespace().collect();
        Some((fields.get(1)?.parse().ok()?, fields.get(19)?.parse().ok()?))
    }

    #[cfg(target_os = "linux")]
    fn children(parent: i32) -> Vec<i32> {
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return Vec::new();
        };
        entries
            .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<i32>().ok())
            .filter(|&pid| stat_fields(pid).is_some_and(|(ppid, _)| ppid == parent))
            .collect()
    }

    #[cfg(target_os = "linux")]
    fn start_time(pid: i32) -> Option<u64> {
        stat_fields(pid).map(|(_, start)| start)
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    fn children(_parent: i32) -> Vec<i32> {
        Vec::new()
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    fn start_time(_pid: i32) -> Option<u64> {
        None
    }
}
