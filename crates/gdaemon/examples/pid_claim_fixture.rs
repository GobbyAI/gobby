//! Isolated interoperability test peer. All state is under the supplied PID path.
#[cfg(unix)]
fn main() -> anyhow::Result<()> {
    use gobby_daemon::lifecycle::pid_file::{
        InheritedClaimInput, MaintenanceAdmission, adopt_inherited_claim, claim_from_environment,
        decode_record, require_maintenance_claim, reserve_service_start,
    };
    use std::io::{BufRead, Write};
    // SAFETY: the first statement of `main`, before any thread or subprocess exists.
    let inherited = unsafe { InheritedClaimInput::capture() };
    let mut args = std::env::args_os().skip(1);
    let path = std::path::PathBuf::from(
        args.next()
            .ok_or_else(|| anyhow::anyhow!("PID path required"))?,
    );
    let mode = args.next();
    let mode = mode.as_deref().and_then(std::ffi::OsStr::to_str);
    if path.as_os_str() == "--wait-pipe" {
        std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink())?;
        return Ok(());
    }
    if mode == Some("produce") {
        return produce(&path);
    }
    if mode == Some("reserve-service") {
        reserve_service_start(&path, "launchd")?;
        println!("reserved");
        return Ok(());
    }
    if mode == Some("same-process") {
        return same_process(&path, args);
    }
    if mode == Some("read-record") {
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
    let maintenance = matches!(mode, Some("maintenance" | "maintenance-fail"));
    let mut claim = if maintenance {
        match require_maintenance_claim(&path, None).map_err(maintenance_label)? {
            MaintenanceAdmission::Acquired(claim) => claim,
            MaintenanceAdmission::HeldByThisProcess => anyhow::bail!("no claim was supplied"),
        }
    } else {
        // A refused handoff ends here: it never falls back to a direct claim.
        match adopt_inherited_claim(&path, inherited)? {
            Some(claim) => claim,
            None => {
                claim_from_environment(&path)?.ok_or_else(|| anyhow::anyhow!("claim refused"))?
            }
        }
    };
    let suffix = if maintenance { " acquired" } else { "" };
    println!(
        "ready {} {}{suffix}",
        std::process::id(),
        claim.fileno().expect("held claim")
    );
    let with_descendant = mode == Some("descendant");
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
    anyhow::ensure!(mode != Some("maintenance-fail"), "fixture effect failed");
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

    let claim = claim_pid_file(path, Role::Maintenance)?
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
    // The adopter published itself before reporting ready: close this copy without unlocking.
    claim.detach();
    print!("{ready}");
    println!("producer barrier");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    drop(child.stdin.take());
    anyhow::ensure!(child.wait()?.success(), "adopter exited unsuccessfully");
    Ok(())
}

#[cfg(unix)]
fn same_process(
    path: &std::path::Path,
    mut args: impl Iterator<Item = std::ffi::OsString>,
) -> anyhow::Result<()> {
    use gobby_daemon::lifecycle::pid_file::{
        MaintenanceAdmission, Role, claim_pid_file, require_maintenance_claim,
    };
    use std::ffi::OsStr;
    use std::io::{BufRead, Write};

    let held_path = std::path::PathBuf::from(
        args.next()
            .ok_or_else(|| anyhow::anyhow!("held PID path required"))?,
    );
    let role = match args.next().as_deref().and_then(OsStr::to_str) {
        Some("daemon") => Role::Daemon,
        Some("maintenance") => Role::Maintenance,
        _ => anyhow::bail!("held role required"),
    };
    let released = args.next().as_deref() == Some(OsStr::new("released"));
    let mut held = claim_pid_file(&held_path, role)?
        .ok_or_else(|| anyhow::anyhow!("initial claim refused"))?;
    let fd = held
        .fileno()
        .ok_or_else(|| anyhow::anyhow!("initial claim lacks descriptor"))?;
    if released {
        held.release();
    }

    println!("guard ready {} {fd}", std::process::id());
    std::io::stdout().flush()?;
    let mut line = String::new();
    let mut stdin = std::io::stdin().lock();
    if stdin.read_line(&mut line)? == 0 {
        return Ok(());
    }

    let admission = require_maintenance_claim(path, Some(&held)).map_err(maintenance_label)?;
    let (fd, label) = match &admission {
        MaintenanceAdmission::Acquired(claim) => (claim.fileno(), "acquired"),
        MaintenanceAdmission::HeldByThisProcess => (held.fileno(), "held_by_this_process"),
    };
    let fd = fd.ok_or_else(|| anyhow::anyhow!("admitted claim lacks descriptor"))?;
    println!("ready {} {fd} {label}", std::process::id());
    std::io::stdout().flush()?;
    stdin.read_line(&mut line)?;
    drop(admission);
    Ok(())
}

/// The test-only projection of a maintenance refusal; production errors carry no text.
#[cfg(unix)]
fn maintenance_label(
    error: gobby_daemon::lifecycle::pid_file::MaintenanceClaimError,
) -> anyhow::Error {
    use gobby_daemon::lifecycle::pid_file::{MaintenanceBusy, MaintenanceClaimError};
    anyhow::anyhow!(match error {
        MaintenanceClaimError::Busy(MaintenanceBusy::VerifiedDaemon { .. }) => "verified_daemon",
        MaintenanceClaimError::Busy(MaintenanceBusy::Unverified) => "unverified",
        MaintenanceClaimError::Unavailable => "unavailable",
    })
}

#[cfg(not(unix))]
fn main() {
    eprintln!("Unix flock required");
    std::process::exit(1);
}

#[cfg(test)]
mod tests {
    use gobby_daemon::lifecycle::pid_file::platform::{
        ProcessObservation as Observation, blocks_claim, select_boot_identity,
    };

    fn windows_blocks_claim(observation: Observation) -> bool {
        // The production policy the Windows observation feeds.
        blocks_claim(observation)
    }

    fn windows_boot_identity(native_boot_identity: &str) -> &str {
        // The production selector, asked for the Windows host family on any host.
        select_boot_identity(true, native_boot_identity)
    }

    #[test]
    fn s11_windows_classifies_process_observations() {
        let observations = [
            Observation::Gone,
            Observation::Exited,
            Observation::Live,
            Observation::Indeterminate,
        ];
        assert_eq!(
            observations.map(windows_blocks_claim),
            [false, false, true, true]
        );
    }

    #[test]
    fn s11_windows_boot_identity_is_unknown() {
        assert_eq!(
            windows_boot_identity("synthetic-native-boot"),
            "boot:unknown"
        );
    }
}
