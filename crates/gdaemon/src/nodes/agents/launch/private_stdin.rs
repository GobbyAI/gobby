//! Exec a launch command with a private, unlinked file as its standard input.

use std::io::Write;

#[cfg(unix)]
use std::{
    fs, io,
    os::unix::process::CommandExt,
    path::Path,
    process::{Command, Stdio},
};

pub(super) const COMMAND: &str = "__gobby_private_stdin";

/// Handle the private process entry point before daemon configuration or environment changes.
pub fn dispatch_private_stdin() -> Option<i32> {
    let mut args = std::env::args_os().skip(1);
    if args.next()?.as_os_str() != COMMAND {
        return None;
    }
    #[cfg(unix)]
    let reason = match (args.next(), args.next()) {
        (Some(file), Some(program))
            if Path::new(&file).is_absolute() && Path::new(&program).is_absolute() =>
        {
            let mut command = Command::new(program);
            command.args(args);
            exec_with_private_stdin(Path::new(&file), &mut command)
                .expect_err("exec replaces this process on success")
        }
        _ => "prompt_stdin_invalid_arguments",
    };
    #[cfg(not(unix))]
    let reason = "prompt_stdin_unsupported_platform";
    let _ = writeln!(std::io::stderr().lock(), "{reason}");
    Some(1)
}

#[cfg(unix)]
pub(super) fn exec_with_private_stdin(
    file: &Path,
    command: &mut Command,
) -> Result<(), &'static str> {
    let stdin = super::open_private_prompt(file).map_err(|_| "prompt_stdin_open_failed")?;
    mark_nonstandard_descriptors_close_on_exec().map_err(|_| "prompt_stdin_fd_failed")?;
    fs::remove_file(file).map_err(|_| "prompt_stdin_unlink_failed")?;
    let _error = command.stdin(Stdio::from(stdin)).exec();
    Err("prompt_stdin_exec_failed")
}

#[cfg(unix)]
fn mark_nonstandard_descriptors_close_on_exec() -> io::Result<()> {
    for entry in fs::read_dir("/dev/fd")? {
        let entry = entry?;
        let Some(fd) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<i32>().ok())
        else {
            continue;
        };
        if fd <= 2 {
            continue;
        }
        // SAFETY: fcntl takes an integer descriptor number and flags, and does not close the FD.
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::EBADF) {
                return Err(error);
            }
        }
    }
    Ok(())
}
