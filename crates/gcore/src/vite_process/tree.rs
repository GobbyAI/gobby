//! A started child with everything below it.

use std::io;

use tokio::process::{Child, Command};

/// A started child with everything below it: a process group on Unix, a job object on
/// Windows. A process that leaves the group is no longer part of it.
#[derive(Clone, Debug)]
pub struct ProcessTree {
    /// The id of the group, which is the pid of the child that leads it.
    #[cfg(unix)]
    group: libc::pid_t,
    /// Closing the last handle ends every process in the job.
    #[cfg(windows)]
    job: std::sync::Arc<std::os::windows::io::OwnedHandle>,
}

impl ProcessTree {
    /// End every process of the tree at once. This succeeds when there is none left.
    ///
    /// On Unix the group's id may go to another one once the group is empty and its child
    /// has been waited for, so call this before that wait ends. macOS answers
    /// `PermissionDenied` for a group of zombies.
    pub fn kill(&self) -> io::Result<()> {
        #[cfg(unix)]
        match super::processes::send_signal(-self.group, libc::SIGKILL) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
        #[cfg(windows)]
        super::job::end(&self.job)
    }

    /// Whether no process of the tree is left. An error counts as no. This only looks, and
    /// sends no signal.
    ///
    /// On Unix a zombie is still left, so this is true only once the tree's child has been
    /// waited for and `init` has reaped what that one left behind, which can be a little
    /// later. Who polls for it must do so soon after the wait: the group's id is free once the
    /// group is empty, and could then name another program's group.
    pub fn is_gone(&self) -> bool {
        #[cfg(unix)]
        {
            // macOS answers `PermissionDenied` for a group of zombies.
            super::processes::send_signal(-self.group, 0)
                .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
        }
        #[cfg(windows)]
        {
            super::job::active_processes(&self.job).is_ok_and(|count| count == 0)
        }
    }

    /// Start `command` as the first process of a tree of its own. On Unix that is also a
    /// session of its own, as `start_new_session` (`src/gobby/cli/utils_ui.py:322`) gives.
    pub(super) fn start(command: &mut Command) -> io::Result<(Child, Self)> {
        #[cfg(unix)]
        {
            // SAFETY: the closure runs between fork and exec, and setsid is a plain system
            // call that may be made there. Making the error of a failed one allocates nothing.
            unsafe {
                command.pre_exec(|| match libc::setsid() {
                    -1 => Err(io::Error::last_os_error()),
                    _ => Ok(()),
                });
            }
            let child = command.spawn()?;
            let leader = child.id().ok_or(io::ErrorKind::NotFound)?;
            let group = super::processes::signalled_id(leader)?;
            Ok((child, Self { group }))
        }
        #[cfg(windows)]
        {
            let job = super::job::new()?;
            command.creation_flags(super::windows::creation_flags());
            let mut child = command.spawn()?;
            if let Err(error) = super::job::assign(&job, &child) {
                let _ = child.start_kill();
                return Err(error);
            }
            let job = std::sync::Arc::new(job);
            Ok((child, Self { job }))
        }
    }
}

/// End `child` and its tree, and wait until `child` is reaped.
pub(super) async fn end(mut child: Child, tree: &ProcessTree) {
    let _ = tree.kill();
    // In case the tree could not be signalled. Until the wait below, the pid is the child's.
    let _ = child.start_kill();
    if let Err(error) = child.wait().await {
        tracing::warn!(error_kind = ?error.kind(), "Could not wait for an ended web UI process");
    }
}
