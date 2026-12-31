//! The in-process one-shot child: its own process group, observed descendants and a leader
//! that stays waitable until the final group signal.

#[cfg(target_os = "macos")]
use std::ffi::OsString;
use std::fs::File;
use std::io;
#[cfg(target_os = "macos")]
use std::os::fd::AsFd;
use std::os::fd::OwnedFd;
#[cfg(not(target_os = "macos"))]
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::ExitStatus;
#[cfg(not(target_os = "macos"))]
use std::process::{Command, Stdio};
use std::time::Instant;

use super::descendants::{self, Tracked};
#[cfg(target_os = "macos")]
use super::spawn::{Group, Launch};
use super::{CLEANUP_POLL, Child, group_alive, signal_tree};
use crate::child::cleanup::{Output, Streams};
use crate::child::owned::Pipes;
#[cfg(target_os = "macos")]
use crate::child::owned::StdioSpec;
#[cfg(not(target_os = "macos"))]
use crate::child::owned::stdio;
use crate::child::run::{ChildError, ChildSpec, RunSpec, StopLadder};
use crate::held_directory;

#[cfg(test)]
mod tests;

/// An in-process one-shot child leading its own process group, with the descendants observed
/// before it is stopped.
pub(in crate::child) struct OneShot {
    child: Child,
    group: i32,
    tracked: Vec<Tracked>,
    status: Option<ExitStatus>,
}

/// Blocks until a leader exits, leaving it waitable.
pub(in crate::child) struct ExitWaiter(i32);

impl ExitWaiter {
    /// Whether the leader was observed to exit.
    pub(in crate::child) fn wait(self) -> bool {
        wait_child_exit_unreaped(self.0).unwrap_or(false)
    }
}

/// Blocks until this process's child exits, leaving it waitable. Returns `Ok(false)` if `pid`
/// no longer names a waitable child. The caller must keep the child unreaped while relying on
/// the observed exit to reserve its PID.
pub fn wait_child_exit_unreaped(pid: i32) -> io::Result<bool> {
    loop {
        match exit_observed(pid, 0) {
            Ok(true) => return Ok(true),
            // Darwin reports a stop or a continue even under WEXITED alone, and WNOWAIT keeps
            // reporting it, so poll until the child really exits.
            Ok(false) => std::thread::sleep(CLEANUP_POLL),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) if error.raw_os_error() == Some(libc::ECHILD) => return Ok(false),
            Err(error) => return Err(error),
        }
    }
}

/// `waitid` with `WNOWAIT`: whether the child `pid` has exited, without reaping it. A stopped
/// or continued child is not an exit.
fn exit_observed(pid: i32, extra: libc::c_int) -> io::Result<bool> {
    let id = libc::id_t::try_from(pid).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    // SAFETY: `info` is a valid out-parameter and WNOWAIT leaves the child waitable.
    unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        if libc::waitid(
            libc::P_PID,
            id,
            &mut info,
            libc::WEXITED | libc::WNOWAIT | extra,
        ) != 0
        {
            return Err(io::Error::last_os_error());
        }
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let pid = info.si_pid();
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        let pid = info.si_pid;
        Ok(pid != 0
            && matches!(
                info.si_code,
                libc::CLD_EXITED | libc::CLD_KILLED | libc::CLD_DUMPED
            ))
    }
}

impl OneShot {
    /// Launch `spec` in a fresh process group with SIGXFSZ restored to its default. With
    /// `return_at_exit` stdout and stderr go to unlinked spool files instead of pipes.
    pub(in crate::child) fn spawn(
        spec: &RunSpec<'_>,
        return_at_exit: bool,
    ) -> Result<(Self, Streams), ChildError> {
        let child = &spec.child;
        if child.program.is_empty() {
            return Err(ChildError::InvalidSpec);
        }
        let directory = child.cwd_handle.as_deref();
        if directory.is_some() && !Path::new(&child.program).is_absolute() {
            return Err(ChildError::InvalidSpec);
        }
        let cwd_available = match directory {
            Some(directory) => held_directory::still_names(&child.cwd, directory),
            None => std::fs::metadata(&child.cwd).is_ok_and(|metadata| metadata.is_dir()),
        };
        if !cwd_available {
            return Err(ChildError::CwdNotFound);
        }
        let spools = if return_at_exit {
            let spool = || tempfile::tempfile().map_err(|_| ChildError::IoFailed);
            Some((spool()?, spool()?))
        } else {
            None
        };
        #[cfg(not(target_os = "macos"))]
        let launched = {
            let mut command = Command::new(&child.program);
            if let Some(directory) = directory {
                let handle = directory.try_clone().map_err(|_| ChildError::CwdNotFound)?;
                held_directory::start_in(&mut command, handle.into());
            } else {
                command.current_dir(&child.cwd);
            }
            command
                .args(&child.args)
                .env_clear()
                .envs(child.environment())
                .process_group(0)
                .stdin(if spec.stdin.is_some() {
                    Stdio::piped()
                } else {
                    Stdio::null()
                });
            match &spools {
                Some((stdout, stderr)) => {
                    let handle = |file: &File| file.try_clone().map_err(|_| ChildError::IoFailed);
                    command.stdout(handle(stdout)?).stderr(handle(stderr)?);
                }
                None => {
                    command.stdout(Stdio::piped()).stderr(Stdio::piped());
                }
            }
            // SAFETY: the hook runs between fork and exec and only calls signal(2), which is
            // async-signal-safe.
            unsafe {
                command.pre_exec(|| {
                    libc::signal(libc::SIGXFSZ, libc::SIG_DFL);
                    Ok(())
                });
            }
            command.spawn()
        };
        #[cfg(target_os = "macos")]
        let launched = {
            let env = child.environment();
            let stdin = if spec.stdin.is_some() {
                StdioSpec::Piped
            } else {
                StdioSpec::Null
            };
            let (stdout, stderr) = match &spools {
                Some((stdout, stderr)) => {
                    let handle = |file: &File| file.try_clone().map_err(|_| ChildError::IoFailed);
                    (
                        StdioSpec::File(handle(stdout)?),
                        StdioSpec::File(handle(stderr)?),
                    )
                }
                None => (StdioSpec::Piped, StdioSpec::Piped),
            };
            Launch {
                program: &child.program,
                args: child.args.iter().map(OsString::as_os_str).collect(),
                env: env
                    .iter()
                    .map(|(key, value)| (key.as_os_str(), value.as_os_str()))
                    .collect(),
                cwd: Some(&child.cwd),
                stdio: [stdin, stdout, stderr],
                group: Group::New,
                keep: None,
                file_size_default: true,
            }
            .spawn_with_directory(directory.map(AsFd::as_fd))
        };
        let mut launched = launched.map_err(|error| match error.kind() {
            io::ErrorKind::NotFound => ChildError::ExecutableNotFound,
            io::ErrorKind::InvalidInput => ChildError::InvalidSpec,
            _ => ChildError::LaunchFailed,
        })?;
        let pipe = |stream: Option<OwnedFd>| stream.map(File::from);
        let stdin = pipe(launched.stdin.take().map(Into::into));
        let (stdout, stderr) = match spools {
            Some((stdout, stderr)) => (Output::Spool(stdout), Output::Spool(stderr)),
            None => match (
                pipe(launched.stdout.take().map(Into::into)),
                pipe(launched.stderr.take().map(Into::into)),
            ) {
                (Some(stdout), Some(stderr)) => (Output::Pipe(stdout), Output::Pipe(stderr)),
                _ => return Err(ChildError::IoFailed),
            },
        };
        let Ok(group) = i32::try_from(launched.id()) else {
            let _ = launched.kill();
            let _ = launched.wait();
            return Err(ChildError::LaunchFailed);
        };
        let tree = Self {
            child: launched,
            group,
            tracked: Vec::new(),
            status: None,
        };
        Ok((
            tree,
            Streams {
                stdin,
                stdout,
                stderr,
            },
        ))
    }

    /// Take charge of a child the caller started as the leader of a fresh process group. A pid
    /// that cannot name a group is killed and reaped, and `None` returned.
    pub(in crate::child) fn adopt(mut child: Child) -> Option<Self> {
        let Ok(group) = i32::try_from(child.id()) else {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        };
        Some(Self {
            child,
            group,
            tracked: Vec::new(),
            status: None,
        })
    }

    /// The leader's pid, informational only.
    pub(in crate::child) fn pid(&self) -> i32 {
        self.group
    }

    /// Record the leader's current descendants while it still holds the group id, dropping
    /// those that have since exited, so a long-lived tree's record stays bounded.
    pub(in crate::child) fn observe(&mut self) {
        if !self.leader_exited() {
            self.tracked.retain(Tracked::is_alive);
            descendants::track(self.group, &mut self.tracked);
        }
    }

    pub(in crate::child) fn exit_waiter(&self) -> ExitWaiter {
        ExitWaiter(self.group)
    }

    /// Reap the leader if it has exited.
    pub(in crate::child) fn reap(&mut self) -> Option<ExitStatus> {
        if self.status.is_none() {
            self.status = self.child.try_wait().ok().flatten();
        }
        self.status
    }

    pub(in crate::child) fn terminate_and_wait(mut self) -> Option<ExitStatus> {
        if self.status.is_none() {
            // SAFETY: this is the positive PID of our child, which is still unreaped.
            // Its cleanup may need to finish work in its own subprocesses.
            unsafe { libc::kill(self.group, libc::SIGTERM) };
            self.status = self.child.wait().ok();
        }
        self.status
    }

    /// The leader is reaped and nothing of its group or its tracked descendants remains.
    pub(in crate::child) fn tree_gone(&self) -> bool {
        self.status.is_some()
            && !group_alive(self.group)
            && !self.tracked.iter().any(Tracked::is_alive)
    }

    /// Observed-exit check that does not reap, so the group id stays held.
    pub(in crate::child) fn leader_exited(&self) -> bool {
        self.status.is_some() || matches!(exit_observed(self.group, libc::WNOHANG), Ok(true))
    }

    /// Run `ladder` and report whether the tree was confirmed gone within its budgets.
    pub(in crate::child) fn stop(&mut self, ladder: StopLadder) -> bool {
        if self.status.is_none() {
            descendants::track(self.group, &mut self.tracked);
        }
        if let Some(term_grace) = ladder.term_grace {
            self.signal(libc::SIGTERM);
            let deadline = Instant::now() + term_grace;
            while Instant::now() < deadline
                && !(self.leader_exited() && !self.tracked.iter().any(Tracked::is_alive))
            {
                std::thread::sleep(CLEANUP_POLL);
            }
        }
        self.signal(libc::SIGKILL);
        let deadline = Instant::now() + ladder.force_grace;
        loop {
            self.reap();
            if self.tree_gone() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(CLEANUP_POLL);
        }
    }

    /// Signal the group only while the leader is unreaped and so still holds the group id;
    /// tracked descendants are signalled only while their start time still matches.
    fn signal(&self, signal: libc::c_int) {
        if self.status.is_none() {
            signal_tree(self.group, &self.tracked, signal);
        } else {
            for process in self.tracked.iter().filter(|process| process.is_alive()) {
                // SAFETY: the recorded start time still identifies this process.
                unsafe {
                    libc::kill(process.pid, signal);
                }
            }
        }
    }

    /// Keep the reap duty after a budget overrun until the tree is gone; the leader's status.
    pub(in crate::child) fn finish(mut self) -> Option<ExitStatus> {
        while !self.tree_gone() {
            self.signal(libc::SIGKILL);
            self.reap();
            std::thread::sleep(CLEANUP_POLL);
        }
        self.status
    }

    /// Launch an owned child's `spec` as the leader of a session of its own, so it outlives this
    /// process, with SIGXFSZ restored to its default and each stream wired as the spec says.
    pub(in crate::child) fn survivable(spec: ChildSpec<'_>) -> Result<(Self, Pipes), ChildError> {
        if spec.program.is_empty() {
            return Err(ChildError::InvalidSpec);
        }
        if !std::fs::metadata(&spec.cwd).is_ok_and(|metadata| metadata.is_dir()) {
            return Err(ChildError::CwdNotFound);
        }
        let env = spec.environment();
        let [stdin, stdout, stderr] = spec.stdio;
        #[cfg(not(target_os = "macos"))]
        let launched = {
            let mut command = Command::new(&spec.program);
            command
                .args(&spec.args)
                .current_dir(&spec.cwd)
                .env_clear()
                .envs(env)
                .stdin(stdio(stdin))
                .stdout(stdio(stdout))
                .stderr(stdio(stderr));
            // SAFETY: the hook runs between fork and exec and only calls setsid(2) and
            // signal(2), which are async-signal-safe.
            unsafe {
                command.pre_exec(|| {
                    if libc::setsid() < 0 {
                        return Err(io::Error::last_os_error());
                    }
                    libc::signal(libc::SIGXFSZ, libc::SIG_DFL);
                    Ok(())
                });
            }
            command.spawn()
        };
        #[cfg(target_os = "macos")]
        let launched = Launch {
            program: &spec.program,
            args: spec.args.iter().map(OsString::as_os_str).collect(),
            env: env
                .iter()
                .map(|(key, value)| (key.as_os_str(), value.as_os_str()))
                .collect(),
            cwd: Some(&spec.cwd),
            stdio: [stdin, stdout, stderr],
            group: Group::Session,
            keep: None,
            file_size_default: true,
        }
        .spawn();
        let mut launched = launched.map_err(|error| match error.kind() {
            io::ErrorKind::NotFound => ChildError::ExecutableNotFound,
            io::ErrorKind::InvalidInput => ChildError::InvalidSpec,
            _ => ChildError::LaunchFailed,
        })?;
        let pipes = (
            launched.stdin.take(),
            launched.stdout.take(),
            launched.stderr.take(),
        );
        let tree = Self::adopt(launched).ok_or(ChildError::LaunchFailed)?;
        Ok((tree, pipes))
    }

    /// Whether the leader has exited; while it runs, its current descendants are recorded.
    pub(in crate::child) fn survey(&mut self) -> bool {
        if self.leader_exited() {
            return true;
        }
        self.observe();
        false
    }

    /// Give up the tree and reap only the leader, whenever it exits.
    pub(in crate::child) fn release(mut self) {
        let _ = self.child.wait();
    }
}
