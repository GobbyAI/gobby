//! Unix watchdog (`child_supervisor.py`): the provider runs in its own process group under an
//! independent watchdog that reaps it and its descendants when the owner stops, dies or the
//! provider exits.
//!
//! Admission comes from launch and kernel identity, never from a request field: the expected
//! owner is the watchdog's parent at entry, and the inherited channel must be a connected
//! Unix-domain stream whose kernel-reported peer is that parent. Both are checked, with the
//! owner's liveness, before the first byte of the request is read.

use std::ffi::{OsStr, OsString};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use super::watchdog::{
    LaunchReply, LaunchRequest, WATCHDOG_REFUSED, read_frame, read_reply, write_frame, write_reply,
};
use super::{LaunchError, ProviderEnvironment};

const POLL_INTERVAL_MS: libc::c_int = 1000;
const CLEANUP_POLL: Duration = Duration::from_millis(50);
const GROUP_GRACE: Duration = Duration::from_secs(2);
const ROOT_GRACE: Duration = Duration::from_secs(1);

/// A watched provider: the watchdog child plus the owner end of its liveness channel.
pub struct Supervised {
    /// The watchdog; the provider inherits its standard streams.
    pub watchdog: tokio::process::Child,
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

/// Starts the watchdog `executable` with argv `[executable, dispatch_arg, fd]`, sends it the
/// launch request and waits for its reply. The provider runs with exactly `env`, in `cwd`.
pub async fn launch_watched(
    executable: &Path,
    dispatch_arg: &OsStr,
    argv: &[OsString],
    env: &ProviderEnvironment,
    cwd: &Path,
) -> Result<Supervised, LaunchError> {
    let (channel, endpoint) = UnixStream::pair().map_err(LaunchError::Channel)?;
    let fd = endpoint.as_raw_fd();
    let mut watchdog = tokio::process::Command::new(executable);
    watchdog
        .arg(dispatch_arg)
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
    let mut child = watchdog.spawn().map_err(LaunchError::Start)?;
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
        write_frame(&mut channel, &serde_json::to_vec(&request)?)?;
        let reply = read_reply(&mut channel)?;
        Ok((channel, reply))
    })
    .await
    .map_err(|error| LaunchError::Exchange(io::Error::other(error.to_string())))?;
    let failure = match exchange {
        Ok((channel, reply)) => match serde_json::from_slice::<LaunchReply>(&reply) {
            Ok(LaunchReply::Spawned { pid }) => {
                return Ok(Supervised {
                    watchdog: child,
                    _channel: channel,
                    provider: pid,
                });
            }
            Ok(LaunchReply::Failed { error }) => LaunchError::Provider(error),
            Err(_) => LaunchError::Exited,
        },
        Err(error) => LaunchError::Exchange(error),
    };
    let _ = child.wait().await;
    Err(failure)
}

impl Supervised {
    /// Asks the watchdog to run its cleanup ladder.
    pub fn terminate(&self) {
        if let Some(pid) = self.watchdog.id().and_then(|pid| i32::try_from(pid).ok()) {
            // SAFETY: signalling our own unreaped watchdog child; the PID cannot be reused.
            unsafe { libc::kill(pid, libc::SIGTERM) };
        }
    }

    /// Kills the provider group and the watchdog.
    pub fn kill(&mut self) {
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

/// This process's parent, unless it has been reparented to init.
fn parent() -> Option<u32> {
    // SAFETY: getppid has no preconditions.
    u32::try_from(unsafe { libc::getppid() })
        .ok()
        .filter(|&pid| pid > 1)
}

/// True while `owner` is still this process's parent and has not closed its channel end.
fn owner_alive(channel: &UnixStream, owner: u32) -> bool {
    if parent() != Some(owner) {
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

/// True when `fd` is a Unix-domain stream socket.
fn is_unix_stream(fd: RawFd) -> bool {
    let mut kind: libc::c_int = 0;
    let mut length = socklen::<libc::c_int>();
    // SAFETY: SO_TYPE writes one c_int into a valid local; a non-socket fails with ENOTSOCK.
    let typed = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_TYPE,
            (&raw mut kind).cast(),
            &raw mut length,
        )
    };
    if typed != 0 || kind != libc::SOCK_STREAM {
        return false;
    }
    // SAFETY: an all-zero sockaddr_storage is a valid value.
    let mut address: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
    let mut length = socklen::<libc::sockaddr_storage>();
    // SAFETY: a valid descriptor, and a buffer of `length` bytes.
    let named = unsafe { libc::getsockname(fd, (&raw mut address).cast(), &raw mut length) };
    named == 0 && libc::c_int::from(address.ss_family) == libc::AF_UNIX
}

fn socklen<T>() -> libc::socklen_t {
    libc::socklen_t::try_from(size_of::<T>()).unwrap_or(0)
}

/// The process the kernel reports at the other end of a connected Unix-domain socket; for a
/// socket pair, the process that created it.
#[cfg(target_os = "macos")]
fn peer_pid(channel: &UnixStream) -> Option<u32> {
    let mut pid: libc::pid_t = 0;
    let mut length = socklen::<libc::pid_t>();
    // SAFETY: LOCAL_PEERPID writes one pid_t into a valid local.
    let read = unsafe {
        libc::getsockopt(
            channel.as_raw_fd(),
            libc::SOL_LOCAL,
            libc::LOCAL_PEERPID,
            (&raw mut pid).cast(),
            &raw mut length,
        )
    };
    if read == 0 {
        u32::try_from(pid).ok()
    } else {
        None
    }
}

#[cfg(target_os = "linux")]
fn peer_pid(channel: &UnixStream) -> Option<u32> {
    let mut credentials = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut length = socklen::<libc::ucred>();
    // SAFETY: SO_PEERCRED writes one ucred into a valid local.
    let read = unsafe {
        libc::getsockopt(
            channel.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut credentials).cast(),
            &raw mut length,
        )
    };
    if read == 0 {
        u32::try_from(credentials.pid).ok()
    } else {
        None
    }
}

/// No kernel peer identity is wired for this target, so every channel is refused.
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn peer_pid(_channel: &UnixStream) -> Option<u32> {
    None
}

/// The launching parent, when it is the channel's kernel peer and is still alive.
fn admit(channel: &UnixStream) -> Option<u32> {
    let owner = parent()?;
    (peer_pid(channel) == Some(owner) && owner_alive(channel, owner)).then_some(owner)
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

/// The watchdog process. `endpoint` is the inherited channel's descriptor number. Returns the
/// process exit status: the provider's own status, 0 when the owner went away first, or
/// [`WATCHDOG_REFUSED`] for a refused invocation, which launches nothing and writes nothing.
pub fn watchdog_main(endpoint: &OsStr) -> i32 {
    let Some(fd) = endpoint
        .to_str()
        .and_then(|text| text.parse::<RawFd>().ok())
        .filter(|fd| *fd > 2)
    else {
        return WATCHDOG_REFUSED;
    };
    if !is_unix_stream(fd) || set_cloexec(fd, true).is_err() {
        return WATCHDOG_REFUSED;
    }
    // SAFETY: a Unix stream socket the owner passed for the watchdog's exclusive use.
    let mut channel = unsafe { UnixStream::from_raw_fd(fd) };
    let Some(owner) = admit(&channel) else {
        return WATCHDOG_REFUSED;
    };
    install_handler(libc::SIGTERM, on_stop);
    install_handler(libc::SIGINT, on_stop);
    install_handler(libc::SIGCHLD, on_child);

    let body = match read_frame(&mut channel) {
        Ok(Some(body)) => body,
        Ok(None) => return 0,
        Err(_) => return WATCHDOG_REFUSED,
    };
    let Ok(request) = serde_json::from_slice::<LaunchRequest<u8>>(&body) else {
        return WATCHDOG_REFUSED;
    };
    if request.owner != owner {
        return WATCHDOG_REFUSED;
    }
    if STOP.load(Ordering::SeqCst) || !owner_alive(&channel, owner) {
        return 0;
    }
    let Some((program, args)) = request.argv.split_first() else {
        write_reply(
            &mut channel,
            &LaunchReply::Failed {
                error: "empty provider argv".into(),
            },
        );
        return 1;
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
    // The owner may have died while the command was built.
    if STOP.load(Ordering::SeqCst) || !owner_alive(&channel, owner) {
        return 0;
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            write_reply(
                &mut channel,
                &LaunchReply::Failed {
                    error: error.to_string(),
                },
            );
            return 1;
        }
    };
    let provider = i32::try_from(child.id()).unwrap_or(0);
    write_reply(&mut channel, &LaunchReply::Spawned { pid: provider });
    detach_stdio();

    let mut tracked = Vec::new();
    let exit = loop {
        if let Ok(Some(status)) = child.try_wait() {
            break Some(status);
        }
        if STOP.load(Ordering::SeqCst) || !owner_alive(&channel, owner) {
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
    match cleanup(&mut child, provider, &mut tracked, exit) {
        Some(status) if !STOP.load(Ordering::SeqCst) => status
            .code()
            .or_else(|| status.signal().map(|signal| 128 + signal))
            .unwrap_or(1),
        _ => 0,
    }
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

mod oneshot;
pub(super) use oneshot::OneShot;

mod descendants {
    #[cfg(test)]
    #[path = "tests.rs"]
    mod tests;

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
