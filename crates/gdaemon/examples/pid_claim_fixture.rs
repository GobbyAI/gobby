//! Isolated interoperability test peer. All state is under the supplied PID path.
#[cfg(unix)]
fn main() -> anyhow::Result<()> {
    use gobby_daemon::lifecycle::pid_file::{
        Role, claim_from_environment, claim_pid_file, decode_record,
    };
    use std::io::{BufRead, Write};
    let mut args = std::env::args_os().skip(1);
    let path = std::path::PathBuf::from(
        args.next()
            .ok_or_else(|| anyhow::anyhow!("PID path required"))?,
    );
    let mode = args.next();
    if path.as_os_str() == "--wait-pipe" {
        std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink())?;
        return Ok(());
    }
    if mode.as_deref() == Some(std::ffi::OsStr::new("produce")) {
        return produce(&path);
    }
    if mode.as_deref() == Some(std::ffi::OsStr::new("read-record")) {
        let record = decode_record(&std::fs::read(&path)?)
            .ok_or_else(|| anyhow::anyhow!("invalid PID record"))?;
        let pid: u32 = serde_json::from_str(
            record
                .get("pid")
                .ok_or_else(|| anyhow::anyhow!("missing PID"))?
                .get(),
        )?;
        let generation = record
            .get("generation")
            .ok_or_else(|| anyhow::anyhow!("missing generation"))?;
        println!("pid {pid} generation {}", generation.get());
        return Ok(());
    }
    let maintenance = mode.as_deref() == Some(std::ffi::OsStr::new("maintenance"));
    let mut claim = if maintenance {
        claim_pid_file(&path, Role::Maintenance)?
    } else {
        claim_from_environment(&path)?
    }
    .ok_or_else(|| anyhow::anyhow!("claim refused"))?;
    println!(
        "ready {} {}",
        std::process::id(),
        claim.fileno().expect("held claim")
    );
    let with_descendant = mode.as_deref() == Some(std::ffi::OsStr::new("descendant"));
    if with_descendant {
        let reader = args
            .next()
            .and_then(|value| value.into_string().ok())
            .ok_or_else(|| anyhow::anyhow!("missing descendant pipe"))?
            .parse()?;
        spawn_descendant(reader)?;
    }
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    if with_descendant {
        // Let the kernel close the descriptor. An explicit unlock would mask
        // a leaked copy in the still-running descendant.
        std::process::exit(0);
    }
    claim.release();
    Ok(())
}

#[cfg(unix)]
fn spawn_descendant(reader: std::os::fd::RawFd) -> anyhow::Result<()> {
    use std::os::fd::{FromRawFd, OwnedFd};
    use std::process::{Command, Stdio};

    // SAFETY: fcntl validates the raw fd and returns a new open reference.
    let reader = unsafe { libc::fcntl(reader, libc::F_DUPFD_CLOEXEC, 3) };
    if reader == -1 {
        return Err(std::io::Error::last_os_error().into());
    }
    // SAFETY: This descriptor came from the successful duplication above.
    let reader = unsafe { OwnedFd::from_raw_fd(reader) };
    let child = Command::new(std::env::current_exe()?)
        .arg("--wait-pipe")
        .stdin(Stdio::from(reader))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    println!("descendant {}", child.id());
    println!("barrier");
    // The harness closes the writer only after observing that this process
    // exited while its descendant was alive.
    Ok(())
}

#[cfg(unix)]
fn produce(path: &std::path::Path) -> anyhow::Result<()> {
    use gobby_daemon::lifecycle::pid_file::{Role, claim_pid_file};
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    let mut claim = claim_pid_file(path, Role::Maintenance)?
        .ok_or_else(|| anyhow::anyhow!("producer claim refused"))?;
    let fd = claim
        .fileno()
        .ok_or_else(|| anyhow::anyhow!("producer lacks its held descriptor"))?;
    let mut command = Command::new(std::env::current_exe()?);
    command
        .arg(path)
        .env("GOBBY_SINGLETON_LOCK_FD", fd.to_string())
        .env("GOBBY_SINGLETON_LOCK_ROLE", "maintenance")
        .env(
            "GOBBY_SINGLETON_LOCK_GENERATION",
            claim.generation.to_string(),
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    // SAFETY: The pre-exec closure only changes the inherited descriptor in
    // this one designated child and uses async-signal-safe operations.
    unsafe {
        command.pre_exec(move || {
            let flags = libc::fcntl(fd, libc::F_GETFD);
            if flags == -1 || libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn()?;
    let mut ready = String::new();
    BufReader::new(
        child
            .stdout
            .take()
            .ok_or_else(|| anyhow::anyhow!("missing adopter stdout"))?,
    )
    .read_line(&mut ready)?;
    if !ready.starts_with("ready ") {
        drop(child.stdin.take());
        anyhow::bail!("adopter exited before handoff: {}", child.wait()?);
    }
    claim.release();
    print!("{ready}");
    println!("producer barrier");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    drop(child.stdin.take());
    anyhow::ensure!(child.wait()?.success(), "adopter exited unsuccessfully");
    Ok(())
}

#[cfg(not(unix))]
fn main() {
    eprintln!("Unix flock required");
    std::process::exit(1);
}
