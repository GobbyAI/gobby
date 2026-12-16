//! The launcher's own spawns on macOS: `posix_spawn` with `POSIX_SPAWN_CLOEXEC_DEFAULT`, so a
//! launched process receives only the descriptors its launch names (ruling 385cfd30). std
//! creates pipes and socket pairs here first and marks them close-on-exec after, so a spawn
//! through its fork path in that window would pass them on.
//!
//! A launch keeps the fork path's other effects: the parent's signal mask, SIGPIPE at its
//! default, the exact environment, and a bare program looked up on the child's `PATH` (or
//! `execvp`'s default) from the child's directory. The search and its error follow Python's
//! `_posixsubprocess`: every entry is tried, a file the system cannot execute is not rerun under
//! `/bin/sh`, and a failed search reports the first error other than a missing entry.

use std::collections::BTreeMap;
use std::ffi::{CString, OsStr};
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{ChildStderr, ChildStdin, ChildStdout, ExitStatus};

use crate::child::owned::StdioSpec;

/// `<sys/spawn.h>`; libc 0.2.186 does not carry it.
const POSIX_SPAWN_SETSID: libc::c_int = 0x0400;
/// `execvp`'s search path when the environment has none (`_PATH_DEFPATH`).
const DEFAULT_PATH: &str = "/usr/bin:/bin";

// `<spawn.h>`; libc 0.2.186 does not carry them.
unsafe extern "C" {
    fn posix_spawn_file_actions_addinherit_np(
        actions: *mut libc::posix_spawn_file_actions_t,
        fd: libc::c_int,
    ) -> libc::c_int;
    fn posix_spawn_file_actions_addchdir_np(
        actions: *mut libc::posix_spawn_file_actions_t,
        path: *const libc::c_char,
    ) -> libc::c_int;
    fn posix_spawn_file_actions_addfchdir_np(
        actions: *mut libc::posix_spawn_file_actions_t,
        fd: libc::c_int,
    ) -> libc::c_int;
}

/// The process group a launched process joins.
pub(in crate::child) enum Group {
    /// The launcher's own.
    Inherit,
    /// A new group it leads.
    New,
    /// A new session it leads.
    Session,
}

/// One launch. Every descriptor other than the standard streams it wires and `keep` is closed
/// in the launched process.
pub(in crate::child) struct Launch<'a> {
    pub(in crate::child) program: &'a OsStr,
    pub(in crate::child) args: Vec<&'a OsStr>,
    /// The whole environment.
    pub(in crate::child) env: BTreeMap<&'a OsStr, &'a OsStr>,
    pub(in crate::child) cwd: Option<&'a Path>,
    pub(in crate::child) stdio: [StdioSpec; 3],
    pub(in crate::child) group: Group,
    /// A descriptor the launched process keeps under its own number.
    pub(in crate::child) keep: Option<BorrowedFd<'a>>,
    /// SIGXFSZ restored to its default.
    pub(in crate::child) file_size_default: bool,
}

impl Launch<'_> {
    /// Starts the process, as `Command::spawn` does: a NUL in the program, an argument or the
    /// environment is `InvalidInput`; any other failure carries the system's error number.
    pub(in crate::child) fn spawn(&mut self) -> io::Result<Child> {
        self.spawn_with_directory(None)
    }

    pub(in crate::child) fn spawn_with_directory(
        &mut self,
        directory: Option<BorrowedFd<'_>>,
    ) -> io::Result<Child> {
        let text = |value: &OsStr| CString::new(value.as_bytes()).map_err(|_| nul_found());
        let argv = std::iter::once(self.program)
            .chain(self.args.iter().copied())
            .map(text)
            .collect::<io::Result<Vec<_>>>()?;
        let envp = self
            .env
            .iter()
            .map(|(key, value)| {
                let mut entry = key.as_bytes().to_vec();
                entry.push(b'=');
                entry.extend_from_slice(value.as_bytes());
                CString::new(entry).map_err(|_| nul_found())
            })
            .collect::<io::Result<Vec<_>>>()?;
        let cwd = self.cwd.map(|cwd| text(cwd.as_os_str())).transpose()?;
        let path = self.env.get(OsStr::new("PATH")).copied();
        let (candidates, searched) = candidates(self.program, self.cwd, path)?;

        let mut actions = Actions::new()?;
        if let Some(directory) = directory {
            // Apply before stdio remapping: the held descriptor may occupy a low slot.
            // SAFETY: the actions and borrowed descriptor are live through posix_spawn.
            check(unsafe {
                posix_spawn_file_actions_addfchdir_np(&raw mut actions.0, directory.as_raw_fd())
            })?;
        }
        // Raised duplicates of low sources, held open until the launch.
        let mut raised = Vec::new();
        let mut parents: [Option<OwnedFd>; 3] = [None, None, None];
        for ((target, spec), parent) in [0, 1, 2].into_iter().zip(&self.stdio).zip(&mut parents) {
            match spec {
                StdioSpec::Inherit if is_open(target) => actions.inherit(target)?,
                StdioSpec::Inherit => {}
                StdioSpec::Null => actions.null(target)?,
                StdioSpec::Piped => {
                    let (read, write) = std::io::pipe()?;
                    let (child, own) = if target == 0 {
                        (OwnedFd::from(read), OwnedFd::from(write))
                    } else {
                        (OwnedFd::from(write), OwnedFd::from(read))
                    };
                    let child = above_standard(child.as_raw_fd())?.unwrap_or(child);
                    actions.bind(child.as_raw_fd(), target)?;
                    raised.push(child);
                    *parent = Some(own);
                }
                StdioSpec::File(file) => match above_standard(file.as_raw_fd())? {
                    Some(source) => {
                        actions.bind(source.as_raw_fd(), target)?;
                        raised.push(source);
                    }
                    None => actions.bind(file.as_raw_fd(), target)?,
                },
            }
        }
        if let Some(keep) = self.keep {
            actions.inherit(keep.as_raw_fd())?;
        }
        if directory.is_none()
            && let Some(cwd) = &cwd
        {
            // SAFETY: valid actions and a NUL-terminated path that outlives the launch.
            check(unsafe {
                posix_spawn_file_actions_addchdir_np(&raw mut actions.0, cwd.as_ptr())
            })?;
        }
        let attributes = self.attributes()?;

        let pointers = |strings: &[CString]| {
            strings
                .iter()
                .map(|string| string.as_ptr().cast_mut())
                .chain(std::iter::once(std::ptr::null_mut()))
                .collect::<Vec<_>>()
        };
        let (argv, envp) = (pointers(&argv), pointers(&envp));
        // `_posixsubprocess`'s search: every entry is tried, and the answer is the first error
        // other than a missing entry, else the last error.
        let mut first = None;
        let mut last = libc::ENOENT;
        for candidate in &candidates {
            let mut pid = 0;
            // SAFETY: every pointer is valid and NUL-terminated for the call; the argument and
            // environment arrays end in a null pointer.
            let code = unsafe {
                libc::posix_spawn(
                    &raw mut pid,
                    candidate.as_ptr(),
                    &raw const actions.0,
                    &raw const attributes.0,
                    argv.as_ptr(),
                    envp.as_ptr(),
                )
            };
            match code {
                0 => {
                    let [stdin, stdout, stderr] = parents;
                    return Ok(Child {
                        pid,
                        status: None,
                        stdin: stdin.map(ChildStdin::from),
                        stdout: stdout.map(ChildStdout::from),
                        stderr: stderr.map(ChildStderr::from),
                    });
                }
                _ if !searched => return Err(io::Error::from_raw_os_error(code)),
                libc::ENOENT | libc::ENOTDIR => last = code,
                _ => {
                    last = code;
                    first.get_or_insert(code);
                }
            }
        }
        Err(io::Error::from_raw_os_error(first.unwrap_or(last)))
    }

    fn attributes(&self) -> io::Result<Attributes> {
        let mut attributes = Attributes::new()?;
        let mut flags = libc::POSIX_SPAWN_CLOEXEC_DEFAULT | libc::POSIX_SPAWN_SETSIGDEF;
        match self.group {
            Group::Inherit => {}
            Group::New => {
                flags |= libc::POSIX_SPAWN_SETPGROUP;
                // SAFETY: initialized attributes; group 0 makes the child lead its own.
                check(unsafe { libc::posix_spawnattr_setpgroup(&raw mut attributes.0, 0) })?;
            }
            Group::Session => flags |= POSIX_SPAWN_SETSID,
        }
        // SAFETY: an initialized signal set, filled and passed to initialized attributes.
        unsafe {
            let mut defaults: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&raw mut defaults);
            libc::sigaddset(&raw mut defaults, libc::SIGPIPE);
            if self.file_size_default {
                libc::sigaddset(&raw mut defaults, libc::SIGXFSZ);
            }
            check(libc::posix_spawnattr_setsigdefault(
                &raw mut attributes.0,
                &raw const defaults,
            ))?;
        }
        let flags = libc::c_short::try_from(flags)
            .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
        // SAFETY: initialized attributes.
        check(unsafe { libc::posix_spawnattr_setflags(&raw mut attributes.0, flags) })?;
        Ok(attributes)
    }
}

/// The files a search in the child would try for `program`, made absolute from the child's
/// directory, and whether they came from a search. A name with a slash names one file; std
/// notes that macOS reports a relative program under `addchdir_np` as missing after launching
/// it, so it is never passed relative. A bare name is tried in each `PATH` entry.
fn candidates(
    program: &OsStr,
    cwd: Option<&Path>,
    path: Option<&OsStr>,
) -> io::Result<(Vec<CString>, bool)> {
    let from_child = |file: PathBuf| {
        let file = match cwd {
            Some(cwd) => cwd.join(file),
            None => file,
        };
        let file = std::path::absolute(file)?.into_os_string().into_vec();
        CString::new(file).map_err(|_| nul_found())
    };
    if program.as_bytes().contains(&b'/') {
        return Ok((vec![from_child(PathBuf::from(program))?], false));
    }
    let files = std::env::split_paths(path.unwrap_or(OsStr::new(DEFAULT_PATH)))
        .map(|directory| from_child(directory.join(program)))
        .collect::<io::Result<_>>()?;
    Ok((files, true))
}

fn nul_found() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "nul byte found in provided data",
    )
}

fn check(code: libc::c_int) -> io::Result<()> {
    if code == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(code))
    }
}

fn is_open(fd: RawFd) -> bool {
    // SAFETY: F_GETFD only reads the descriptor's flags.
    unsafe { libc::fcntl(fd, libc::F_GETFD) >= 0 }
}

/// A close-on-exec duplicate numbered above the standard streams when `fd` is one of them, so
/// binding one stream never replaces the source of another or binds a descriptor onto itself.
fn above_standard(fd: RawFd) -> io::Result<Option<OwnedFd>> {
    if fd > 2 {
        return Ok(None);
    }
    // SAFETY: duplicates an open descriptor onto the lowest free number from 3.
    let raised = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3) };
    if raised < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a new descriptor that nothing else owns.
    Ok(Some(unsafe { OwnedFd::from_raw_fd(raised) }))
}

/// Initialized file actions, destroyed on drop.
struct Actions(libc::posix_spawn_file_actions_t);

impl Actions {
    fn new() -> io::Result<Self> {
        let mut actions = std::ptr::null_mut();
        // SAFETY: initializes the actions object in a valid local.
        check(unsafe { libc::posix_spawn_file_actions_init(&raw mut actions) })?;
        Ok(Self(actions))
    }

    /// `fd` stays open under its own number, even when close-on-exec.
    fn inherit(&mut self, fd: RawFd) -> io::Result<()> {
        // SAFETY: initialized actions.
        check(unsafe { posix_spawn_file_actions_addinherit_np(&raw mut self.0, fd) })
    }

    /// `target` opens the null device, read-only for standard input and write-only otherwise.
    fn null(&mut self, target: RawFd) -> io::Result<()> {
        let flags = if target == 0 {
            libc::O_RDONLY
        } else {
            libc::O_WRONLY
        };
        // SAFETY: initialized actions and a static NUL-terminated path.
        check(unsafe {
            libc::posix_spawn_file_actions_addopen(
                &raw mut self.0,
                target,
                c"/dev/null".as_ptr(),
                flags,
                0,
            )
        })
    }

    /// `target` becomes a copy of `source`, which stays open in the parent until the launch.
    fn bind(&mut self, source: RawFd, target: RawFd) -> io::Result<()> {
        // SAFETY: initialized actions.
        check(unsafe { libc::posix_spawn_file_actions_adddup2(&raw mut self.0, source, target) })
    }
}

impl Drop for Actions {
    fn drop(&mut self) {
        // SAFETY: initialized in `new` and destroyed once.
        unsafe {
            libc::posix_spawn_file_actions_destroy(&raw mut self.0);
        }
    }
}

/// Initialized spawn attributes, destroyed on drop.
struct Attributes(libc::posix_spawnattr_t);

impl Attributes {
    fn new() -> io::Result<Self> {
        let mut attributes = std::ptr::null_mut();
        // SAFETY: initializes the attributes object in a valid local.
        check(unsafe { libc::posix_spawnattr_init(&raw mut attributes) })?;
        Ok(Self(attributes))
    }
}

impl Drop for Attributes {
    fn drop(&mut self) {
        // SAFETY: initialized in `new` and destroyed once.
        unsafe {
            libc::posix_spawnattr_destroy(&raw mut self.0);
        }
    }
}

/// A launched process: std `Child`'s surface over its pid. Its status is kept once reaped, and
/// a reaped child is never waited for or signalled again, since its pid may name another.
pub(in crate::child) struct Child {
    pid: libc::pid_t,
    status: Option<ExitStatus>,
    pub(in crate::child) stdin: Option<ChildStdin>,
    pub(in crate::child) stdout: Option<ChildStdout>,
    pub(in crate::child) stderr: Option<ChildStderr>,
}

impl Child {
    pub(in crate::child) fn id(&self) -> u32 {
        self.pid.cast_unsigned()
    }

    /// SIGKILL, unless already reaped.
    pub(in crate::child) fn kill(&mut self) -> io::Result<()> {
        if self.status.is_some() {
            return Ok(());
        }
        // SAFETY: the pid is this process's unreaped child, so it still names it.
        if unsafe { libc::kill(self.pid, libc::SIGKILL) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Closes standard input, then waits for the exit.
    pub(in crate::child) fn wait(&mut self) -> io::Result<ExitStatus> {
        drop(self.stdin.take());
        loop {
            match self.reap(0) {
                Ok(Some(status)) => return Ok(status),
                Ok(None) => {}
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
    }

    pub(in crate::child) fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.reap(libc::WNOHANG)
    }

    fn reap(&mut self, options: libc::c_int) -> io::Result<Option<ExitStatus>> {
        if self.status.is_some() {
            return Ok(self.status);
        }
        let mut raw = 0;
        // SAFETY: waits on this process's own unreaped child into a valid local.
        match unsafe { libc::waitpid(self.pid, &raw mut raw, options) } {
            0 => Ok(None),
            -1 => Err(io::Error::last_os_error()),
            _ => {
                self.status = Some(ExitStatus::from_raw(raw));
                Ok(self.status)
            }
        }
    }
}
