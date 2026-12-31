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
use std::os::unix::ffi::OsStrExt;
#[cfg(not(target_os = "macos"))]
use std::os::unix::ffi::OsStringExt;
use std::os::unix::net::UnixStream;
#[cfg(not(target_os = "macos"))]
use std::os::unix::process::CommandExt;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
#[cfg(not(target_os = "macos"))]
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use super::ProviderEnvironment;
use super::run::StopLadder;
use super::watchdog::{
    FailClass, LaunchReply, LaunchRequest, StdioMode, StopRequest, WATCHDOG_REFUSED, WIRE_VERSION,
    decode_request, read_frame, write_reply,
};

const POLL_INTERVAL_MS: libc::c_int = 1000;
const CLEANUP_POLL: Duration = Duration::from_millis(50);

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

/// One v1 launch request in native bytes.
pub(super) fn launch_request(
    argv: &[OsString],
    env: &ProviderEnvironment,
    cwd: &Path,
    stdio: [StdioMode; 3],
    ladder: StopLadder,
) -> LaunchRequest<u8> {
    LaunchRequest {
        v: WIRE_VERSION,
        argv: argv.iter().map(|arg| arg.as_bytes().to_vec()).collect(),
        env: env
            .iter()
            .map(|(key, value)| (key.as_bytes().to_vec(), value.as_bytes().to_vec()))
            .collect(),
        cwd: cwd.as_os_str().as_bytes().to_vec(),
        stdio,
        ladder: ladder.into(),
        batch_file: false,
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

/// What the owner's end of the channel holds right now.
enum Peek {
    /// The owner closed its end, or the channel failed.
    Closed,
    /// A frame is waiting.
    Data,
    /// Open and quiet.
    Empty,
}

fn peek(channel: &UnixStream) -> Peek {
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
    match peeked {
        0 => Peek::Closed,
        1.. => Peek::Data,
        _ => match io::Error::last_os_error().kind() {
            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted => Peek::Empty,
            _ => Peek::Closed,
        },
    }
}

/// True while `owner` is still this process's parent and has not closed its channel end.
fn owner_alive(channel: &UnixStream, owner: u32) -> bool {
    parent() == Some(owner) && !matches!(peek(channel), Peek::Closed)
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
pub(crate) fn peer_pid(channel: &impl AsRawFd) -> Option<u32> {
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
pub(crate) fn peer_pid(channel: &impl AsRawFd) -> Option<u32> {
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
pub(crate) fn peer_pid(_channel: &impl AsRawFd) -> Option<u32> {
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
/// process exit status: once the provider started, its own status however it ended (see
/// [`mirror`]); 0 when the owner went away before the launch; 1 when the launch failed; or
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
    // SAFETY: a watchdog may write a final receipt after its peer closed the socket.
    // Ignore SIGPIPE so a failed write cannot interrupt reaping or replace the exit status.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) };

    let body = match read_frame(&mut channel) {
        Ok(Some(body)) => body,
        Ok(None) => return 0,
        Err(_) => return WATCHDOG_REFUSED,
    };
    let Some(request) = decode_request::<u8>(&body) else {
        return WATCHDOG_REFUSED;
    };
    if STOP.load(Ordering::SeqCst) || !owner_alive(&channel, owner) {
        return 0;
    }
    let Some(mut command) = provider_command(&request) else {
        return WATCHDOG_REFUSED;
    };
    let cwd = match std::fs::metadata(OsStr::from_bytes(&request.cwd)) {
        Ok(meta) if meta.is_dir() => Ok(()),
        Ok(_) => Err(Some(libc::ENOTDIR)),
        Err(error) => Err(error.raw_os_error()),
    };
    if let Err(os) = cwd {
        write_reply(
            &mut channel,
            &LaunchReply::Failed {
                class: FailClass::CwdNotFound,
                os,
            },
        );
        return 1;
    }
    // The owner may have died while the command was built.
    if STOP.load(Ordering::SeqCst) || !owner_alive(&channel, owner) {
        return 0;
    }
    let spawned = command
        .spawn()
        .map_err(|error| (FailClass::of(&error), error.raw_os_error()))
        .and_then(|child| OneShot::adopt(child).ok_or((FailClass::LaunchFailed, None)));
    let mut tree = match spawned {
        Ok(tree) => tree,
        Err((class, os)) => {
            write_reply(&mut channel, &LaunchReply::Failed { class, os });
            return 1;
        }
    };
    write_reply(&mut channel, &LaunchReply::Spawned { pid: tree.pid() });
    detach_stdio();

    let mut ladder = StopLadder::from(request.ladder);
    let mut asked = false;
    loop {
        if tree.leader_exited() || STOP.load(Ordering::SeqCst) {
            break;
        }
        match peek(&channel) {
            Peek::Closed => break,
            Peek::Data => {
                // The only frame after the launch is a stop request; anything else, or a
                // broken frame, is treated as owner loss.
                if let Ok(Some(frame)) = read_frame(&mut channel)
                    && let Ok(stop) = serde_json::from_slice::<StopRequest>(&frame)
                {
                    ladder = stop.ladder.into();
                    asked = true;
                }
                break;
            }
            Peek::Empty if parent() != Some(owner) => break,
            Peek::Empty => {}
        }
        tree.observe();
        let mut poll = libc::pollfd {
            fd: channel.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd; EINTR from SIGCHLD or SIGTERM simply loops.
        unsafe { libc::poll(&raw mut poll, 1, POLL_INTERVAL_MS) };
    }
    let confirmed = tree.stop(ladder);
    if asked && !confirmed {
        write_reply(&mut channel, &LaunchReply::Stopped { confirmed: false });
    }
    let status = tree.reap();
    if !confirmed {
        tree.finish();
    }
    write_reply(&mut channel, &LaunchReply::Stopped { confirmed: true });
    mirror(status)
}

/// Ends the watchdog with the provider's own status, so the owner's wait reports it: the exit
/// code, or the signal that ended the provider, raised here with core dumps off. 1 when the
/// provider's status is unknown.
fn mirror(status: Option<std::process::ExitStatus>) -> i32 {
    let Some(status) = status else {
        return 1;
    };
    if let Some(code) = status.code() {
        return code;
    }
    let Some(signal) = status.signal() else {
        return 1;
    };
    let no_core = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: lowering this process's own core limit, restoring the default action for
    // `signal`, unblocking it and raising it on this single-threaded watchdog.
    unsafe {
        libc::setrlimit(libc::RLIMIT_CORE, &raw const no_core);
        libc::signal(signal, libc::SIG_DFL);
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&raw mut set);
        libc::sigaddset(&raw mut set, signal);
        libc::sigprocmask(libc::SIG_UNBLOCK, &raw const set, std::ptr::null_mut());
        libc::raise(signal);
    }
    // A signal whose default action does not end a process.
    128 + signal
}

/// The provider command: the request's literal argv, exactly its environment, its directory,
/// a fresh process group, SIGXFSZ restored to its default and the watchdog's own streams, or
/// the null device for a `Null` stream.
#[cfg(target_os = "macos")]
fn provider_command(request: &LaunchRequest<u8>) -> Option<spawn::Launch<'_>> {
    use super::owned::StdioSpec;
    let (program, args) = request.argv.split_first()?;
    let stream = |mode: StdioMode| match mode {
        StdioMode::Null => StdioSpec::Null,
        StdioMode::Pipe | StdioMode::Inherit | StdioMode::File => StdioSpec::Inherit,
    };
    let [stdin, stdout, stderr] = request.stdio;
    Some(spawn::Launch {
        program: OsStr::from_bytes(program),
        args: args.iter().map(|arg| OsStr::from_bytes(arg)).collect(),
        env: request
            .env
            .iter()
            .map(|(key, value)| (OsStr::from_bytes(key), OsStr::from_bytes(value)))
            .collect(),
        cwd: Some(Path::new(OsStr::from_bytes(&request.cwd))),
        stdio: [stream(stdin), stream(stdout), stream(stderr)],
        group: spawn::Group::New,
        keep: None,
        file_size_default: true,
    })
}

/// The provider command: the request's literal argv, exactly its environment, its directory,
/// a fresh process group, SIGXFSZ restored to its default and the watchdog's own streams, or
/// the null device for a `Null` stream.
#[cfg(not(target_os = "macos"))]
fn provider_command(request: &LaunchRequest<u8>) -> Option<std::process::Command> {
    let (program, args) = request.argv.split_first()?;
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
    let stream = |mode: StdioMode| match mode {
        StdioMode::Null => Stdio::null(),
        StdioMode::Pipe | StdioMode::Inherit | StdioMode::File => Stdio::inherit(),
    };
    let [stdin, stdout, stderr] = request.stdio;
    command
        .stdin(stream(stdin))
        .stdout(stream(stdout))
        .stderr(stream(stderr));
    // SAFETY: the hook runs between fork and exec and only calls signal(2), which is
    // async-signal-safe.
    unsafe {
        command.pre_exec(|| {
            libc::signal(libc::SIGXFSZ, libc::SIG_DFL);
            Ok(())
        });
    }
    Some(command)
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

mod oneshot;
pub(super) use oneshot::OneShot;
pub use oneshot::wait_child_exit_unreaped;
mod owned;
pub(super) use owned::Watched;
#[cfg(target_os = "macos")]
mod spawn;
#[cfg(target_os = "macos")]
pub(super) use spawn::Child;
#[cfg(not(target_os = "macos"))]
pub(super) use std::process::Child;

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

    /// Add every current member of the group `root` leads, and every descendant of `root` and
    /// of those members, not already tracked. A member orphaned by the leader's exit keeps the
    /// group but has no parent link to it.
    pub(super) fn track(root: i32, tracked: &mut Vec<Tracked>) {
        let mut frontier = vec![root];
        let mut found = members(root);
        found.retain(|&pid| pid != root);
        loop {
            for pid in found.drain(..) {
                if let Some(start) = start_time(pid) {
                    let process = Tracked { pid, start };
                    if !tracked.contains(&process) {
                        tracked.push(process);
                    }
                    frontier.push(pid);
                }
            }
            let Some(parent) = frontier.pop() else {
                return;
            };
            found = children(parent);
        }
    }

    #[cfg(target_os = "macos")]
    const PROC_PGRP_ONLY: u32 = 2;

    #[cfg(target_os = "macos")]
    const PROC_PPID_ONLY: u32 = 6;

    #[cfg(target_os = "macos")]
    fn children(parent: i32) -> Vec<i32> {
        listed(PROC_PPID_ONLY, parent)
    }

    #[cfg(target_os = "macos")]
    fn members(group: i32) -> Vec<i32> {
        listed(PROC_PGRP_ONLY, group)
    }

    #[cfg(target_os = "macos")]
    fn listed(kind: u32, id: i32) -> Vec<i32> {
        let Ok(id) = u32::try_from(id) else {
            return Vec::new();
        };
        let mut pids = vec![0_i32; 4096];
        let size = libc::c_int::try_from(pids.len() * size_of::<i32>()).unwrap_or(0);
        // SAFETY: the buffer holds `size` bytes and the kernel writes at most that many.
        let written = unsafe { libc::proc_listpids(kind, id, pids.as_mut_ptr().cast(), size) };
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
    /// The parent, process group and start time `/proc/<pid>/stat` reports.
    fn stat_fields(pid: i32) -> Option<(i32, i32, u64)> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let fields: Vec<&str> = stat.rsplit_once(')')?.1.split_whitespace().collect();
        Some((
            fields.get(1)?.parse().ok()?,
            fields.get(2)?.parse().ok()?,
            fields.get(19)?.parse().ok()?,
        ))
    }

    #[cfg(target_os = "linux")]
    fn listed(matches: impl Fn(i32, i32) -> bool) -> Vec<i32> {
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return Vec::new();
        };
        entries
            .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<i32>().ok())
            .filter(|&pid| stat_fields(pid).is_some_and(|(ppid, group, _)| matches(ppid, group)))
            .collect()
    }

    #[cfg(target_os = "linux")]
    fn children(parent: i32) -> Vec<i32> {
        listed(|ppid, _| ppid == parent)
    }

    #[cfg(target_os = "linux")]
    fn members(leader: i32) -> Vec<i32> {
        listed(|_, group| group == leader)
    }

    #[cfg(target_os = "linux")]
    fn start_time(pid: i32) -> Option<u64> {
        stat_fields(pid).map(|(_, _, start)| start)
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    fn children(_parent: i32) -> Vec<i32> {
        Vec::new()
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    fn members(_group: i32) -> Vec<i32> {
        Vec::new()
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    fn start_time(_pid: i32) -> Option<u64> {
        None
    }
}
