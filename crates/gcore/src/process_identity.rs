//! The CLI process that owns a hook or an MCP client.
//!
//! A CLI's hook and its MCP client are both children of the CLI process, so their
//! parent pid names the CLI. Droid's TUI runs a `droid exec` backend child that runs
//! the hooks and is replaced on `/compress` and `/clear`; the TUI is the terminal's
//! stable identity. This mirrors `_stable_cli_process` in the Python hook tooling.

mod birth;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod group;
mod seat;
pub mod table;

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use birth::signal_verified_unix_process;

pub use birth::{
    ProcessBirthIdentity, process_birth_identity, process_matches_record,
    recorded_process_is_alive, terminate_matching_process,
};
pub use seat::{process_descends_from, process_descends_from_with};

/// What the process table reports for one process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessInfo {
    /// The parent pid, or `None` when the process has no parent.
    pub parent: Option<u32>,
    /// The short process name the table keeps, such as `droid`.
    pub name: String,
    /// The argument vector. `None` when it cannot be read, which is not the same as
    /// an empty list.
    pub argv: Option<Vec<String>>,
}

const DROID: &str = "droid";

/// The stable CLI pid for `pid`, or `None` when `pid`'s own process info is unreadable.
pub fn stable_cli_pid(pid: u32) -> Option<u32> {
    stable_cli_pid_with(pid, process_info)
}

/// The stable CLI pid for `pid`, reading each process through `lookup`.
///
/// A Droid process whose parent is a Droid TUI resolves to that TUI, unless the
/// parent is itself a headless `droid exec`. An unreadable parent keeps `pid`.
pub fn stable_cli_pid_with(pid: u32, lookup: impl Fn(u32) -> Option<ProcessInfo>) -> Option<u32> {
    let process = lookup(pid)?;
    if process.name != DROID {
        return Some(pid);
    }
    let Some(parent_pid) = process.parent else {
        return Some(pid);
    };
    let Some(parent) = lookup(parent_pid) else {
        return Some(pid);
    };
    let is_tui_parent = parent.name == DROID
        && parent
            .argv
            .as_ref()
            .is_some_and(|argv| argv.get(1).map(String::as_str) != Some("exec"));
    Some(if is_tui_parent { parent_pid } else { pid })
}

/// The stable CLI pid of the process that spawned this one, if it can be read.
pub fn current_cli_pid() -> Option<u32> {
    stable_cli_pid(parent_pid()?)
}

const CODEX: &str = "codex";
const CODEX_SHARED_HOST_FLAG: &str = "--managed-daemon";

/// Whether `process` is a shared Codex app-server: Codex's own managed worker, or an
/// `app-server` listening on a unix socket.
///
/// Such a server runs many threads' hooks and MCP clients, so its pid names no single
/// session. `_is_codex_shared_host` in the Python hook tooling knows only the managed worker.
pub fn is_codex_shared_host(process: &ProcessInfo) -> bool {
    process.name == CODEX
        && process.argv.as_ref().is_some_and(|argv| {
            argv.iter().any(|arg| arg == CODEX_SHARED_HOST_FLAG) || listens_on_unix_socket(argv)
        })
}

/// Whether `argv` is `codex app-server` with a `--listen` naming a unix socket path. An
/// `app-server` without one serves its parent over stdio, so it stays that session's CLI.
fn listens_on_unix_socket(argv: &[String]) -> bool {
    argv.get(1).is_some_and(|arg| arg == "app-server")
        && argv.iter().enumerate().skip(2).any(|(index, arg)| {
            let value = match arg.strip_prefix("--listen") {
                Some("") => argv.get(index + 1).map(String::as_str),
                Some(rest) => rest.strip_prefix('='),
                None => None,
            };
            value
                .and_then(|value| value.strip_prefix("unix://"))
                .is_some_and(|path| !path.is_empty())
        })
}

/// Whether `process` is provably one session's own CLI, so its pid may name that session's
/// credential. A Codex shared host is not, and neither is a `codex` whose arguments read
/// empty or not at all, because it may be one.
pub fn is_single_session_cli(process: &ProcessInfo) -> bool {
    let unprovable_codex = process.name == CODEX && process.argv.as_ref().is_none_or(Vec::is_empty);
    !unprovable_codex && !is_codex_shared_host(process)
}

/// The process that spawned this one, or `None` when it cannot be read.
pub fn parent_process() -> Option<ProcessInfo> {
    parent_pid().and_then(process_info)
}

/// Whether the process that spawned this one is a shared Codex app-server.
pub fn parent_is_codex_shared_host() -> bool {
    parent_process().is_some_and(|parent| is_codex_shared_host(&parent))
}

#[cfg(unix)]
fn parent_pid() -> Option<u32> {
    use libc::getppid;

    // SAFETY: getppid has no preconditions and cannot fail.
    let pid = unsafe { getppid() };
    u32::try_from(pid).ok().filter(|pid| *pid != 0)
}

#[cfg(not(unix))]
fn parent_pid() -> Option<u32> {
    None
}

/// The parent, name and arguments of `pid`, or `None` when the OS reports none.
#[cfg(target_os = "macos")]
pub fn process_info(pid: u32) -> Option<ProcessInfo> {
    let (parent, name) = macos::bsd_info(pid)?;
    Some(ProcessInfo {
        parent: parent.filter(|parent| *parent != 0),
        name,
        argv: macos::argv(pid),
    })
}

/// The parent, name and arguments of `pid`, or `None` when the OS reports none.
#[cfg(target_os = "linux")]
pub fn process_info(pid: u32) -> Option<ProcessInfo> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (name, parent) = parse_stat(&stat)?;
    let argv = std::fs::read(format!("/proc/{pid}/cmdline"))
        .ok()
        .map(|bytes| parse_cmdline(&bytes));
    Some(ProcessInfo {
        parent: Some(parent).filter(|parent| *parent != 0),
        name,
        argv,
    })
}

/// The parent, name and arguments of `pid`, or `None` when the OS reports none.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn process_info(_pid: u32) -> Option<ProcessInfo> {
    None
}

/// Parse `/proc/<pid>/stat` into the command name and parent pid.
///
/// The command name is wrapped in parentheses and may itself contain spaces or
/// parentheses, so the name ends at the last `)`.
#[cfg(any(target_os = "linux", test))]
fn parse_stat(stat: &str) -> Option<(String, u32)> {
    let open = stat.find('(')?;
    let close = stat.rfind(')')?;
    let name = stat.get(open + 1..close)?.to_owned();
    let mut fields = stat.get(close + 1..)?.split_whitespace();
    let _state = fields.next()?;
    let parent = fields.next()?.parse().ok()?;
    Some((name, parent))
}

/// Split a NUL-terminated `/proc/<pid>/cmdline` into its arguments.
#[cfg(any(target_os = "linux", test))]
fn parse_cmdline(bytes: &[u8]) -> Vec<String> {
    if bytes.is_empty() {
        return Vec::new();
    }
    let body = bytes.strip_suffix(&[0_u8]).unwrap_or(bytes);
    body.split(|&byte| byte == 0)
        .map(|arg| String::from_utf8_lossy(arg).into_owned())
        .collect()
}

/// Read the arguments from a `KERN_PROCARGS2` buffer: the argument count as a native
/// `i32`, the executable path, NUL padding, then that many NUL-terminated arguments.
#[cfg(any(target_os = "macos", test))]
fn parse_procargs2(buffer: &[u8]) -> Option<Vec<String>> {
    let (argv, _) = split_procargs2(buffer)?;
    Some(
        argv.into_iter()
            .map(|arg| String::from_utf8_lossy(arg).into_owned())
            .collect(),
    )
}

/// The `argc` arguments of a `KERN_PROCARGS2` buffer, and the bytes after them.
#[cfg(any(target_os = "macos", test))]
fn split_procargs2(buffer: &[u8]) -> Option<(Vec<&[u8]>, &[u8])> {
    let argc = usize::try_from(i32::from_ne_bytes(buffer.get(..4)?.try_into().ok()?)).ok()?;
    let rest = buffer.get(4..)?;
    let exec_end = rest.iter().position(|&byte| byte == 0)?;
    let mut cursor = &rest[exec_end..];
    cursor = &cursor[cursor
        .iter()
        .position(|&byte| byte != 0)
        .unwrap_or(cursor.len())..];
    let mut argv = Vec::new();
    for _ in 0..argc {
        let end = cursor.iter().position(|&byte| byte == 0)?;
        argv.push(&cursor[..end]);
        cursor = &cursor[end + 1..];
    }
    Some((argv, cursor))
}

/// Compare one variable in a `KERN_PROCARGS2` buffer. The environment follows the `argc`
/// arguments and ends at the first empty string; what comes after is the kernel's own. Only
/// that empty string proves the environment was read whole, so without it nothing is
/// [`table::EnvironmentMatch::Different`].
#[cfg(any(target_os = "macos", test))]
fn procargs_environment_match(
    buffer: &[u8],
    name: &str,
    expected: &str,
) -> table::EnvironmentMatch {
    use table::EnvironmentMatch::{Different, Match, Unreadable};

    let Some((_, mut rest)) = split_procargs2(buffer) else {
        return Unreadable;
    };
    let mut any = false;
    while let Some(end) = rest.iter().position(|&byte| byte == 0) {
        if end == 0 {
            return if any { Different } else { Unreadable };
        }
        if holds(&rest[..end], name, expected) {
            return Match;
        }
        any = true;
        rest = &rest[end + 1..];
    }
    Unreadable
}

/// Compare one variable in a `/proc/<pid>/environ` block of NUL-terminated entries.
#[cfg(any(target_os = "linux", test))]
fn environ_block_match(block: &[u8], name: &str, expected: &str) -> table::EnvironmentMatch {
    use table::EnvironmentMatch::{Different, Match, Unreadable};

    let Some(entries) = block.strip_suffix(&[0]).filter(|block| !block.is_empty()) else {
        return Unreadable;
    };
    if entries
        .split(|&byte| byte == 0)
        .any(|entry| holds(entry, name, expected))
    {
        Match
    } else {
        Different
    }
}

/// The value of `name` in a `KERN_PROCARGS2` buffer read whole, the last entry winning as
/// in psutil's `environ()`; `None` when the environment is not read whole.
#[cfg(any(target_os = "macos", test))]
fn procargs_environment_value(buffer: &[u8], name: &str) -> Option<Option<String>> {
    let (_, mut rest) = split_procargs2(buffer)?;
    let mut value = None;
    let mut any = false;
    while let Some(end) = rest.iter().position(|&byte| byte == 0) {
        if end == 0 {
            return any.then_some(value);
        }
        value = entry_value(&rest[..end], name).or(value);
        any = true;
        rest = &rest[end + 1..];
    }
    None
}

/// The value of `name` in a `/proc/<pid>/environ` block, the last entry winning.
#[cfg(any(target_os = "linux", test))]
fn environ_block_value(block: &[u8], name: &str) -> Option<Option<String>> {
    let entries = block.strip_suffix(&[0]).filter(|block| !block.is_empty())?;
    Some(
        entries
            .split(|&byte| byte == 0)
            .filter_map(|entry| entry_value(entry, name))
            .next_back(),
    )
}

/// The value of one `name=value` environment entry, when the entry is `name`'s.
#[cfg(any(target_os = "linux", target_os = "macos", test))]
fn entry_value(entry: &[u8], name: &str) -> Option<String> {
    let value = entry.strip_prefix(name.as_bytes())?.strip_prefix(b"=")?;
    Some(String::from_utf8_lossy(value).into_owned())
}

/// Whether one environment entry is exactly `name=expected`.
#[cfg(any(target_os = "linux", target_os = "macos", test))]
fn holds(entry: &[u8], name: &str, expected: &str) -> bool {
    entry
        .strip_prefix(name.as_bytes())
        .and_then(|rest| rest.strip_prefix(b"="))
        == Some(expected.as_bytes())
}

#[cfg(target_os = "macos")]
mod macos {
    use std::ffi::c_void;
    use std::mem::{MaybeUninit, size_of};
    use std::{io, ptr};

    use libc::c_int;

    /// What the kernel reports for one process under one `proc_pidinfo` flavor.
    ///
    /// A zombie is not found, and another user's process is a permission error.
    ///
    /// # Safety
    ///
    /// `T` must be the struct that `flavor` fills, and all zeroes a valid value of it.
    pub(super) unsafe fn pid_info<T>(pid: u32, flavor: c_int) -> io::Result<T> {
        let pid = c_int::try_from(pid).map_err(io::Error::other)?;
        let size = c_int::try_from(size_of::<T>()).map_err(io::Error::other)?;
        let mut info = MaybeUninit::<T>::zeroed();
        // SAFETY: `info` holds exactly one T and `size` is its size, so the kernel
        // writes only inside it.
        let written =
            unsafe { libc::proc_pidinfo(pid, flavor, 0, info.as_mut_ptr().cast::<c_void>(), size) };
        if written != size {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the caller vouches that zeroed is valid for T, and a full-size write
        // initialized the fields the kernel fills.
        Ok(unsafe { info.assume_init() })
    }

    /// The kernel's basic record of one process.
    pub(super) fn basic_info(pid: u32) -> io::Result<libc::proc_bsdinfo> {
        // SAFETY: this flavor fills a proc_bsdinfo, which is integers throughout.
        unsafe { pid_info(pid, libc::PROC_PIDTBSDINFO) }
    }

    /// The parent pid and short name the kernel reports for one process, a zombie included.
    pub(super) fn bsd_info(pid: u32) -> Option<(Option<u32>, String)> {
        match basic_info(pid) {
            Ok(info) => Some((
                Some(info.pbi_ppid),
                c_text(&info.pbi_comm, info.pbi_comm.len()),
            )),
            Err(error) if error.raw_os_error() == Some(libc::ESRCH) => {
                zombie(pid).map(|entry| (Some(entry.parent), entry.name))
            }
            Err(_) => None,
        }
    }

    /// One process as `KERN_PROC_PID` reports it. Unlike `proc_pidinfo`, which answers ESRCH
    /// for a zombie, it finds an exited process its parent has not reaped, as psutil does.
    #[derive(Debug, Clone, PartialEq)]
    pub(super) struct KernelEntry {
        pub(super) parent: u32,
        /// Cut to the characters `proc_pidinfo`'s `pbi_comm` holds, so a process keeps its
        /// name when it exits.
        pub(super) name: String,
        /// The start time, read as the live path reads `pbi_start`: seconds plus micros.
        pub(super) started: f64,
        pub(super) zombie: bool,
    }

    /// 64-bit macOS's `struct kinfo_proc` (sys/sysctl.h), naming only the fields read here.
    /// The offsets are the SDK's, checked below.
    #[repr(C)]
    pub(super) struct KinfoProc {
        /// `kp_proc.p_un.__p_starttime`.
        pub(super) started: libc::timeval,
        _before_status: [u8; 20],
        /// `kp_proc.p_stat`.
        pub(super) status: libc::c_char,
        _before_pid: [u8; 3],
        /// `kp_proc.p_pid`.
        pub(super) pid: libc::pid_t,
        _before_comm: [u8; 199],
        /// `kp_proc.p_comm`: `MAXCOMLEN` characters and a NUL.
        pub(super) comm: [libc::c_char; 17],
        _before_parent: [u8; 300],
        /// `kp_eproc.e_ppid`.
        pub(super) parent: libc::pid_t,
        _rest: [u8; 84],
    }

    const _: () = {
        assert!(size_of::<KinfoProc>() == 648);
        assert!(std::mem::offset_of!(KinfoProc, status) == 36);
        assert!(std::mem::offset_of!(KinfoProc, pid) == 40);
        assert!(std::mem::offset_of!(KinfoProc, comm) == 243);
        assert!(std::mem::offset_of!(KinfoProc, parent) == 560);
    };

    /// `SZOMB` of `sys/proc.h`.
    const ZOMBIE_STATUS: libc::c_char = 5;

    /// What `KERN_PROC_PID` reports for `pid`: `None` when the table holds no such process.
    /// A failed call, a short answer or one for another pid is an error, never an absence.
    pub(super) fn kernel_entry(pid: u32) -> io::Result<Option<KernelEntry>> {
        let request = c_int::try_from(pid).map_err(io::Error::other)?;
        let mut entry = MaybeUninit::<KinfoProc>::zeroed();
        let mut length = size_of::<KinfoProc>();
        let mut mib = [
            libc::CTL_KERN,
            libc::KERN_PROC,
            libc::KERN_PROC_PID,
            request,
        ];
        // SAFETY: mib names four ints, `entry` is writable for `length` bytes, and no new
        // value is supplied.
        let status = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                4,
                entry.as_mut_ptr().cast::<c_void>(),
                &mut length,
                ptr::null_mut(),
                0,
            )
        };
        if status != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: KinfoProc is integers throughout, so all zeroes is a valid value, and the
        // kernel wrote no further than `length` bytes inside it.
        let entry = unsafe { entry.assume_init() };
        decode(length, &entry, request)
    }

    /// The entry the kernel answered with `length` bytes of `entry`, asked for `request`.
    pub(super) fn decode(
        length: usize,
        entry: &KinfoProc,
        request: c_int,
    ) -> io::Result<Option<KernelEntry>> {
        if length == 0 {
            return Ok(None);
        }
        if length != size_of::<KinfoProc>() {
            return Err(io::Error::other("a short kinfo_proc"));
        }
        if entry.pid != request {
            return Err(io::Error::other("a kinfo_proc for another pid"));
        }
        Ok(Some(KernelEntry {
            parent: u32::try_from(entry.parent).map_err(io::Error::other)?,
            // `pbi_comm` is MAXCOMLEN bytes with its NUL; `p_comm` holds one character more.
            name: c_text(&entry.comm, libc::MAXCOMLEN - 1),
            started: entry.started.tv_sec as f64 + entry.started.tv_usec as f64 / 1e6,
            zombie: entry.status == ZOMBIE_STATUS,
        }))
    }

    /// The kernel's entry for `pid` when it is a zombie; any other answer is `None`.
    pub(super) fn zombie(pid: u32) -> Option<KernelEntry> {
        kernel_entry(pid)
            .ok()
            .flatten()
            .filter(|entry| entry.zombie)
    }

    /// The process name as psutil reads it from `kinfo_proc`, and the Unix start time.
    ///
    /// `pbi_comm` drops the 16th character that `kinfo_proc` keeps, so the name comes
    /// from the longer `pbi_name`, cut to the same length.
    pub(super) fn birth_info(pid: u32) -> Option<(String, f64)> {
        let info = basic_info(pid).ok()?;
        let mut name = c_text(&info.pbi_name, info.pbi_comm.len());
        if name.is_empty() {
            name = c_text(&info.pbi_comm, info.pbi_comm.len());
        }
        let started = info.pbi_start_tvsec as f64 + info.pbi_start_tvusec as f64 / 1e6;
        Some((name, started))
    }

    /// The text of a NUL-terminated kernel array, cut to `limit` bytes.
    fn c_text(chars: &[libc::c_char], limit: usize) -> String {
        let bytes: Vec<u8> = chars
            .iter()
            .take(limit)
            .take_while(|&&byte| byte != 0)
            .flat_map(|byte| byte.to_ne_bytes())
            .collect();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    /// The argument vector from `KERN_PROCARGS2`, or `None` when the kernel refuses it.
    pub(super) fn argv(pid: u32) -> Option<Vec<String>> {
        super::parse_procargs2(&procargs(pid)?)
    }

    /// The raw `KERN_PROCARGS2` buffer of a process. It holds the environment, so it stays in
    /// this module's parsers.
    pub(super) fn procargs(pid: u32) -> Option<Vec<u8>> {
        let pid = c_int::try_from(pid).ok()?;
        let mut buffer = vec![0_u8; argmax()?];
        let mut length = buffer.len();
        let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
        // SAFETY: mib names three ints, `buffer` is writable for `length` bytes, and no
        // new value is supplied.
        let status = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                3,
                buffer.as_mut_ptr().cast::<c_void>(),
                &mut length,
                ptr::null_mut(),
                0,
            )
        };
        if status != 0 {
            return None;
        }
        buffer.truncate(length);
        Some(buffer)
    }

    /// The kernel's largest argument buffer, from `KERN_ARGMAX`.
    fn argmax() -> Option<usize> {
        let mut argmax: c_int = 0;
        let mut length = size_of::<c_int>();
        let mut mib = [libc::CTL_KERN, libc::KERN_ARGMAX];
        // SAFETY: mib names two ints, `argmax` is one writable c_int for `length` bytes,
        // and no new value is supplied.
        let status = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                2,
                (&mut argmax as *mut c_int).cast::<c_void>(),
                &mut length,
                ptr::null_mut(),
                0,
            )
        };
        if status != 0 {
            return None;
        }
        usize::try_from(argmax).ok()
    }
}

#[cfg(test)]
#[path = "process_identity/tests.rs"]
mod tests;

#[cfg(test)]
#[path = "process_identity/environment_tests.rs"]
mod environment_tests;

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
#[path = "process_identity/group_tests.rs"]
mod group_tests;
