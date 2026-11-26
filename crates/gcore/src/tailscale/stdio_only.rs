//! Leaves the child only stdio: every other descriptor closes at its exec.

use std::io;
use std::os::unix::process::CommandExt;
use std::process::Command;

use crate::descriptor_seal::{FastPath, seal_inherited_descriptors_with, seal_plan};

pub(super) fn apply(command: &mut Command) -> io::Result<()> {
    apply_with(command, FastPath::Use)
}

/// [`apply`] with the seal's fast path forced, so a test can pin the fallback scan.
fn apply_with(command: &mut Command, fast: FastPath) -> io::Result<()> {
    // The plan is made in the parent, because the fork child must not allocate.
    let mut plan = seal_plan()?;
    // SAFETY: the closure runs only in the fork child before exec, with a plan made in its
    // parent; the seal allocates nothing and calls only async-signal-safe descriptor operations.
    unsafe {
        command.pre_exec(move || seal_inherited_descriptors_with(&mut plan, fast));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::apply_with;
    use crate::descriptor_seal::FastPath;
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::process::Command;

    /// A descriptor the child could inherit: dup leaves it without close-on-exec.
    fn inheritable() -> OwnedFd {
        // SAFETY: dup takes and returns plain integers.
        let raw = unsafe { libc::dup(2) };
        assert!(raw > 2, "dup failed: {}", io::Error::last_os_error());
        // SAFETY: `raw` was just returned by dup and nothing else owns it.
        unsafe { OwnedFd::from_raw_fd(raw) }
    }

    /// What a `/bin/sh` child sealed with `fast` reports for its stderr and for `fd`.
    fn child_sees(fd: &OwnedFd, fast: FastPath) -> String {
        let mut command = Command::new("/bin/sh");
        command.arg("-c").arg(format!(
            "state() {{ if [ -e \"/dev/fd/$1\" ]; then echo open; else echo closed; fi; }}\n\
             echo \"stdio-$(state 2) other-$(state {})\"",
            fd.as_raw_fd()
        ));
        apply_with(&mut command, fast).expect("a seal plan");
        let output = command.output().expect("the child runs");
        assert!(
            output.status.success(),
            "the child exits cleanly: {output:?}"
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    #[test]
    fn a_child_sealed_through_the_fast_path_keeps_only_stdio() {
        let fd = inheritable();
        assert_eq!(child_sees(&fd, FastPath::Use), "stdio-open other-closed\n");
    }

    #[test]
    fn a_child_whose_fast_path_is_refused_still_keeps_only_stdio() {
        let fd = inheritable();
        assert_eq!(
            child_sees(&fd, FastPath::Refuse),
            "stdio-open other-closed\n"
        );
    }
}
