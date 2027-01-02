#![cfg(unix)]

use gobby_daemon::lifecycle::pid_file::*;
use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use tempfile::TempDir;

const DAEMON: &[u8] = include_bytes!("../../../tests/fixtures/pid_file_records/daemon_claim.json");
const RESERVATION: &[u8] =
    include_bytes!("../../../tests/fixtures/pid_file_records/service_reservation.json");

/// The repo's synced `.venv`. A cold managed env makes `uv run` sync the whole project inside
/// the test.
fn repo_venv() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.venv")
}

fn record(path: &Path) -> anyhow::Result<Value> {
    parse_record(&fs::read(path.with_extension("pid.lock"))?)
}

fn parse_record(raw: &[u8]) -> anyhow::Result<Value> {
    anyhow::ensure!(decode_record(raw).is_some(), "invalid record");
    Ok(serde_json::from_slice(raw)?)
}

#[test]
fn python_records_parse() -> anyhow::Result<()> {
    for (raw, state, generation) in [(DAEMON, "daemon", 7), (RESERVATION, "reservation", 8)] {
        let parsed = parse_record(raw)?;
        assert_eq!(parsed["state"], state);
        assert_eq!(parsed["generation"], generation);
        assert_eq!(
            encode_record(&parsed)?,
            raw.strip_suffix(b"\n").unwrap_or(raw)
        );
    }
    let parsed = parse_record(RESERVATION)?;
    assert_eq!(
        parsed["reservation"]["nonce_path"],
        "/tmp/gobby-雪-😀/gobby.pid.service-nonce"
    );
    assert_eq!(parsed["reservation"]["issued_at"], 1791195000.123456);
    Ok(())
}

#[test]
fn corrupt_records_fail_closed() {
    let corrupt = String::from_utf8_lossy(DAEMON).replace("4242", "4243");
    for raw in [corrupt.as_bytes(), b"[]", b"{", b"", b"\xff"] {
        assert!(decode_record(raw).is_none());
    }
}

#[test]
fn canonical_float_and_string_boundaries_match_python() -> anyhow::Result<()> {
    let values = json!({"floats":[0.0,-0.0,0.0001,0.00001,1e16,1e23,5e-324,
        1791195000.123456,1.2345678901234567],"text":"雪😀\u{7f}\n\t\"\\"});
    let encoded = encode_record(&values)?;
    let script = r#"import sys
from gobby.runner_pid_record import decode_record, encode_record
raw = sys.argv[1].encode()
record = decode_record(raw)
assert record is not None, raw
assert encode_record(record) == raw
"#;
    let output = Command::new("uv")
        .env("UV_PROJECT_ENVIRONMENT", repo_venv())
        .args(["run", "--no-sync", "python", "-c", script])
        .arg(String::from_utf8(encoded)?)
        .env("GOBBY_TEST_PROTECT", "1")
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

#[test]
fn exclusive_roles_preserve_winner_and_release_is_idempotent() -> anyhow::Result<()> {
    let dir = TempDir::new()?;
    let path = dir.path().join("gobby.pid");
    let mut winner = claim_pid_file(&path, Role::Maintenance)?.expect("maintenance claim");
    assert!(!path.exists());
    assert_eq!(probe_daemon_lock(&path)?, ProbeState::Maintenance);
    let before = record(&path)?;
    assert!(claim_pid_file(&path, Role::Daemon)?.is_none());
    assert_eq!(record(&path)?, before);
    assert_eq!(cancel_service_reservation(&path)?, ProbeState::Maintenance);
    winner.release();
    winner.release();
    assert_eq!(probe_daemon_lock(&path)?, ProbeState::Absent);
    let daemon = claim_pid_file(&path, Role::Daemon)?.expect("daemon after maintenance");
    assert_eq!(daemon.generation.to_string(), "2");
    assert_eq!(fs::read_to_string(&path)?, std::process::id().to_string());
    assert_eq!(probe_daemon_lock(&path)?, ProbeState::Daemon);
    drop(daemon);
    assert!(
        !path.exists(),
        "dropping the daemon claim removes the gobby.pid that names this process"
    );
    assert_eq!(probe_daemon_lock(&path)?, ProbeState::Absent);
    Ok(())
}

/// Dropping a daemon claim removes only a gobby.pid that names this process; a successor's
/// gobby.pid stays.
#[test]
fn dropping_a_daemon_claim_keeps_a_pid_file_naming_another_process() -> anyhow::Result<()> {
    let dir = TempDir::new()?;
    let path = dir.path().join("gobby.pid");
    let daemon = claim_pid_file(&path, Role::Daemon)?.expect("daemon claim");
    fs::write(&path, "1")?;
    drop(daemon);
    assert_eq!(fs::read_to_string(&path)?, "1");
    Ok(())
}

/// A maintenance claim never writes or removes gobby.pid, even one that names this process.
#[test]
fn dropping_a_maintenance_claim_keeps_the_pid_file() -> anyhow::Result<()> {
    let dir = TempDir::new()?;
    let path = dir.path().join("gobby.pid");
    fs::write(&path, std::process::id().to_string())?;
    let maintenance = claim_pid_file(&path, Role::Maintenance)?.expect("maintenance claim");
    drop(maintenance);
    assert_eq!(fs::read_to_string(&path)?, std::process::id().to_string());
    Ok(())
}

/// Handing a daemon claim to a service reservation releases it without removing gobby.pid, as
/// Python's reservation conversion leaves it.
#[test]
fn a_service_reservation_keeps_the_pid_file() -> anyhow::Result<()> {
    let dir = TempDir::new()?;
    let path = dir.path().join("gobby.pid");
    let mut daemon = claim_pid_file(&path, Role::Daemon)?.expect("daemon claim");
    daemon.into_service_reservation("launchd")?;
    drop(daemon);
    assert_eq!(fs::read_to_string(&path)?, std::process::id().to_string());
    assert_eq!(cancel_service_reservation(&path)?, ProbeState::Absent);
    Ok(())
}

/// A child held after its fork and before its exec, which therefore holds a copy of every
/// descriptor this process has open. [`MidSpawnChild::finish`] lets it exec `true` and reaps
/// it; a drop without `finish`, on an early return or an unwind, does the same.
///
/// The child holds its own copy of the go pipe's write end, so closing this process's copy
/// never wakes it: only the go byte does. Each teardown step is then finite: the byte is
/// buffered at once, the child reads it and execs, spawn returns once that exec lands, and the
/// reap waits only on `true`.
struct MidSpawnChild {
    go: Option<std::io::PipeWriter>,
    spawner: Option<std::thread::JoinHandle<std::io::Result<std::process::Child>>>,
}

impl MidSpawnChild {
    /// Returns once the child has forked: its pre_exec has written the ready byte. The guard
    /// exists before that handshake, so a failed handshake still releases and reaps the child.
    fn start() -> anyhow::Result<Self> {
        use std::io::Read;
        use std::os::fd::AsRawFd;
        use std::os::unix::process::CommandExt;

        let (mut ready_read, ready_write) = std::io::pipe()?;
        let (go_read, go) = std::io::pipe()?;
        let spawner = std::thread::spawn(move || {
            let (ready, go_fd) = (ready_write.as_raw_fd(), go_read.as_raw_fd());
            let mut command = Command::new("/usr/bin/true");
            // SAFETY: the closure only calls write and read, both async-signal-safe, on
            // descriptors this thread keeps open until spawn returns.
            unsafe {
                command.pre_exec(move || {
                    let byte = [1_u8];
                    libc::write(ready, byte.as_ptr().cast(), 1);
                    let mut go = [0_u8];
                    libc::read(go_fd, go.as_mut_ptr().cast(), 1);
                    Ok(())
                });
            }
            // A failed fork drops ready_write here, so the wait below sees EOF, never a hang.
            command.spawn()
        });
        let child = Self {
            go: Some(go),
            spawner: Some(spawner),
        };
        let mut byte = [0_u8];
        anyhow::ensure!(ready_read.read(&mut byte)? == 1, "the child never forked");
        Ok(child)
    }

    /// Lets the child exec and reaps it.
    fn finish(mut self) -> anyhow::Result<()> {
        self.release()
    }

    fn release(&mut self) -> anyhow::Result<()> {
        use std::io::Write;
        let (Some(mut go), Some(spawner)) = (self.go.take(), self.spawner.take()) else {
            return Ok(());
        };
        // A failed write means no child is reading (the fork failed); the join reports why.
        let sent = go.write_all(&[1]);
        drop(go);
        let spawned = spawner
            .join()
            .map_err(|_| anyhow::anyhow!("the spawner thread panicked"))?;
        let status = spawned?.wait()?;
        sent?;
        anyhow::ensure!(status.success(), "child exited with {status}");
        Ok(())
    }
}

impl Drop for MidSpawnChild {
    fn drop(&mut self) {
        // Teardown after an early return or an unwind; the test has its own failure to report.
        let _ = self.release();
    }
}

/// Dropping a claim frees the lock even while a child still holds a copy of its description,
/// so a successor is never refused because this process was starting a child.
#[test]
fn dropping_a_claim_frees_the_lock_while_a_child_holds_a_copy() -> anyhow::Result<()> {
    let dir = TempDir::new()?;
    let path = dir.path().join("gobby.pid");
    let daemon = claim_pid_file(&path, Role::Daemon)?.expect("daemon claim");
    let child = MidSpawnChild::start()?;
    drop(daemon);
    let probed = probe_daemon_lock(&path)?;
    let successor = claim_pid_file(&path, Role::Maintenance)?;
    child.finish()?;
    assert_eq!(probed, ProbeState::Absent);
    assert!(successor.is_some(), "a successor could not claim");
    Ok(())
}

/// The same holds for an explicit release, the path a held claim takes into a service
/// reservation.
#[test]
fn releasing_a_claim_frees_the_lock_while_a_child_holds_a_copy() -> anyhow::Result<()> {
    let dir = TempDir::new()?;
    let path = dir.path().join("gobby.pid");
    let mut maintenance = claim_pid_file(&path, Role::Maintenance)?.expect("maintenance claim");
    let child = MidSpawnChild::start()?;
    maintenance.release();
    let probed = probe_daemon_lock(&path)?;
    let successor = claim_pid_file(&path, Role::Daemon)?;
    child.finish()?;
    assert_eq!(probed, ProbeState::Absent);
    assert!(successor.is_some(), "a successor could not claim");
    Ok(())
}

/// The drop's ownership read never follows a symlink, even to a file naming this process.
#[test]
fn dropping_a_daemon_claim_keeps_a_symlinked_pid_file() -> anyhow::Result<()> {
    let dir = TempDir::new()?;
    let path = dir.path().join("gobby.pid");
    let target = dir.path().join("elsewhere.pid");
    let daemon = claim_pid_file(&path, Role::Daemon)?.expect("daemon claim");
    fs::write(&target, std::process::id().to_string())?;
    fs::remove_file(&path)?;
    std::os::unix::fs::symlink(&target, &path)?;
    drop(daemon);
    assert!(fs::symlink_metadata(&path)?.file_type().is_symlink());
    assert_eq!(fs::read_to_string(&target)?, std::process::id().to_string());
    Ok(())
}

/// The drop never opens a FIFO at the PID path, so it cannot wait for a writer while the
/// singleton flock is held. A nonblocking write open succeeds only while a reader has the FIFO
/// open, so success proves the drop is blocked in its read; closing that end releases it.
#[test]
fn dropping_a_daemon_claim_never_waits_on_a_fifo_pid_file() -> anyhow::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;

    let dir = TempDir::new()?;
    let path = dir.path().join("gobby.pid");
    let daemon = claim_pid_file(&path, Role::Daemon)?.expect("daemon claim");
    fs::remove_file(&path)?;
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: c_path is a valid NUL-terminated path for the call's duration.
    assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0, "mkfifo");
    let dropper = std::thread::spawn(move || drop(daemon));
    let mut reader_was_blocked = false;
    while !dropper.is_finished() {
        let writer = fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&path);
        if writer.is_ok() {
            reader_was_blocked = true;
        }
        drop(writer);
        std::thread::yield_now();
    }
    dropper.join().expect("drop thread");
    assert!(
        !reader_was_blocked,
        "the drop opened the FIFO and waited for a writer"
    );
    assert!(fs::symlink_metadata(&path)?.file_type().is_fifo());
    Ok(())
}

/// A PID file larger than a PID record is not read through and is left in place, even when its
/// text trims to this process's PID.
#[test]
fn dropping_a_daemon_claim_keeps_an_oversized_pid_file() -> anyhow::Result<()> {
    let dir = TempDir::new()?;
    let path = dir.path().join("gobby.pid");
    let daemon = claim_pid_file(&path, Role::Daemon)?.expect("daemon claim");
    let oversized = format!("{}{}", std::process::id(), "\n".repeat(1 << 20));
    fs::write(&path, &oversized)?;
    drop(daemon);
    assert_eq!(fs::read_to_string(&path)?, oversized);
    Ok(())
}

#[test]
fn cross_process_flock_and_descriptor_non_inheritance() -> anyhow::Result<()> {
    let dir = TempDir::new()?;
    let path = dir.path().join("gobby.pid");
    let mut claim = claim_pid_file(&path, Role::Daemon)?.expect("claim");
    let fd = claim.fileno().expect("descriptor");
    // SAFETY: claim keeps the descriptor open; F_GETFD has no third argument.
    assert_ne!(
        unsafe { libc::fcntl(fd, libc::F_GETFD) } & libc::FD_CLOEXEC,
        0
    );
    let script = r#"import errno, os, sys
from pathlib import Path
from gobby.runner_pid_file import claim_pid_file, probe_daemon_lock, ProbeState
from gobby.runner_pid_record import current_boot_id
path, fd, boot = Path(sys.argv[1]), int(sys.argv[2]), sys.argv[3]
try:
    os.fstat(fd)
except OSError as e:
    assert e.errno == errno.EBADF
else:
    raise AssertionError('claim descriptor inherited')
assert current_boot_id() == boot
assert claim_pid_file(path) is None
assert probe_daemon_lock(path).state is ProbeState.DAEMON
print('ready', flush=True)
sys.stdin.readline()
"#;
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    // Exec the interpreter directly: no intermediate launcher can close FDs and
    // accidentally make the inheritance regression pass.
    let mut child = Command::new(root.join(".venv/bin/python"))
        .args(["-c", script])
        .arg(&path)
        .arg(fd.to_string())
        .arg(current_boot_id())
        .env(
            "DATABASE_URL",
            "postgresql://gobby_test:gobby_test@127.0.0.1:60892/gobby_test",
        )
        .env("GOBBY_TEST_PROTECT", "1")
        .current_dir(&root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut ready = String::new();
    BufReader::new(child.stdout.take().expect("stdout pipe")).read_line(&mut ready)?;
    assert_eq!(ready.trim(), "ready");
    claim.release();
    // A live child must not prolong the parent's flock after explicit release.
    assert!(child.try_wait()?.is_none());
    let successor = claim_pid_file(&path, Role::Maintenance)?.expect("child has no inherited lock");
    drop(successor);
    fs::write(&path, child.id().to_string())?;
    assert!(claim_pid_file(&path, Role::Daemon)?.is_none());
    assert!(reserve_service_start(&path, "launchd").is_err());
    child.stdin.take();
    let output = child.wait_with_output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

#[test]
fn nonce_conversion_is_one_shot_and_preserves_mismatches() -> anyhow::Result<()> {
    let dir = TempDir::new()?;
    let path = dir.path().join("gobby.pid");
    let reserved = reserve_service_start(&path, "launchd")?;
    let mut exited_issuer = record(&path)?;
    exited_issuer["pid"] = json!(99999999);
    fs::write(
        path.with_extension("pid.lock"),
        encode_record(&exited_issuer)?,
    )?;
    assert_eq!(reserved.nonce.len(), 32);
    assert!(reserved.nonce.bytes().all(|b| b.is_ascii_hexdigit()));
    assert_eq!(
        fs::metadata(&reserved.nonce_path)?.permissions().mode() & 0o7777,
        0o600
    );
    assert_eq!(probe_daemon_lock(&path)?, ProbeState::LiveReservation);
    let before = record(&path)?;
    assert!(reserve_service_start(&path, "systemd").is_err());
    assert!(claim_pid_file(&path, Role::Daemon)?.is_none());
    assert!(convert_or_acquire_service_claim(&path, None).is_err());
    assert!(convert_or_acquire_service_claim(&path, Some(&path)).is_err());
    assert_eq!(record(&path)?, before);
    fs::write(&reserved.nonce_path, "unrelated")?;
    assert!(convert_or_acquire_service_claim(&path, Some(&reserved.nonce_path)).is_err());
    assert_eq!(fs::read_to_string(&reserved.nonce_path)?, "unrelated");
    fs::write(&reserved.nonce_path, &reserved.nonce)?;
    fs::set_permissions(&reserved.nonce_path, fs::Permissions::from_mode(0o644))?;
    assert!(convert_or_acquire_service_claim(&path, Some(&reserved.nonce_path)).is_err());
    fs::set_permissions(&reserved.nonce_path, fs::Permissions::from_mode(0o600))?;
    let claim = convert_or_acquire_service_claim(&path, Some(&reserved.nonce_path))?;
    assert_eq!(claim.generation.to_string(), "2");
    assert!(!reserved.nonce_path.exists());
    let converted = record(&path)?;
    let acknowledgment = &converted["ack"];
    assert_eq!(
        acknowledgment.as_object().map(serde_json::Map::len),
        Some(3)
    );
    assert_eq!(acknowledgment["status"].as_str(), Some("converted"));
    assert_eq!(
        acknowledgment["pid"].as_u64(),
        Some(u64::from(std::process::id()))
    );
    assert!(
        acknowledgment["nonce"].as_str() == Some(reserved.nonce.as_str()),
        "the conversion acknowledgment must bind the issued nonce"
    );
    drop(claim);
    assert!(
        !path.exists(),
        "dropping the converted service claim removes the gobby.pid that names this process"
    );
    fs::write(&reserved.nonce_path, &reserved.nonce)?;
    assert!(convert_or_acquire_service_claim(&path, Some(&reserved.nonce_path)).is_err());
    assert_eq!(probe_daemon_lock(&path)?, ProbeState::Absent);
    Ok(())
}

#[test]
fn cancel_and_stale_cleanup_touch_only_matching_nonce() -> anyhow::Result<()> {
    let dir = TempDir::new()?;
    let path = dir.path().join("gobby.pid");
    let reserved = reserve_service_start(&path, "systemd")?;
    assert_eq!(cancel_service_reservation(&path)?, ProbeState::Absent);
    assert!(!reserved.nonce_path.exists());
    assert_eq!(fs::read(path.with_extension("pid.lock"))?, b"");
    for previous_boot in [false, true] {
        let reserved = reserve_service_start(&path, "systemd")?;
        let mut stale = record(&path)?;
        if previous_boot {
            stale["reservation"]["boot_id"] = json!("previous boot");
        } else {
            stale["reservation"]["issued_at"] = json!(0.0);
        }
        fs::write(path.with_extension("pid.lock"), encode_record(&stale)?)?;
        assert_eq!(probe_daemon_lock(&path)?, ProbeState::StaleReservation);
        let claim = claim_pid_file(&path, Role::Daemon)?.expect("stale admission");
        assert!(!reserved.nonce_path.exists());
        assert!(record(&path)?["reservation"].is_null());
        drop(claim);
    }
    let reserved = reserve_service_start(&path, "systemd")?;
    fs::write(&reserved.nonce_path, "other owner")?;
    let mut stale = record(&path)?;
    stale["reservation"]["boot_id"] = json!("previous boot");
    fs::write(path.with_extension("pid.lock"), encode_record(&stale)?)?;
    let claim = claim_pid_file(&path, Role::Maintenance)?.expect("stale foreign nonce admission");
    assert_eq!(fs::read_to_string(&reserved.nonce_path)?, "other owner");
    drop(claim);
    cancel_service_reservation(&path)?;
    assert_eq!(fs::read_to_string(&reserved.nonce_path)?, "other owner");
    assert!(reserve_service_start(&path, "systemd").is_err());
    assert_eq!(probe_daemon_lock(&path)?, ProbeState::Absent);
    assert_eq!(fs::read_to_string(&reserved.nonce_path)?, "other owner");
    let claim = claim_pid_file(&path, Role::Maintenance)?.expect("failure released flock");
    drop(claim);
    Ok(())
}

#[test]
fn held_claim_converts_without_an_exclusion_gap() -> anyhow::Result<()> {
    let dir = TempDir::new()?;
    let path = dir.path().join("gobby.pid");
    let mut claim = claim_pid_file(&path, Role::Daemon)?.expect("claim");
    let reserved = claim.into_service_reservation("launchd")?;
    assert!(claim.fileno().is_none());
    assert_eq!(record(&path)?["generation"], 2);
    assert_eq!(probe_daemon_lock(&path)?, ProbeState::LiveReservation);
    assert!(claim_pid_file(&path, Role::Maintenance)?.is_none());
    let converted = convert_or_acquire_service_claim(&path, Some(&reserved.nonce_path))?;
    assert_eq!(converted.generation.to_string(), "3");
    Ok(())
}

#[test]
fn direct_claim_refuses_a_pid_directory() -> anyhow::Result<()> {
    let dir = TempDir::new()?;
    let path = dir.path().join("gobby.pid");
    fs::create_dir(&path)?;
    assert!(claim_pid_file(&path, Role::Daemon)?.is_none());
    assert!(claim_pid_file(&path, Role::Maintenance)?.is_none());
    assert!(path.is_dir());
    assert_eq!(probe_daemon_lock(&path)?, ProbeState::Absent);
    Ok(())
}

#[test]
fn failed_pid_publication_releases_only_its_descriptor() -> anyhow::Result<()> {
    let dir = TempDir::new()?;
    let path = dir.path().join("gobby.pid");
    let reserved = reserve_service_start(&path, "launchd")?;
    // The obstruction appears after admission, so conversion reaches PID publication.
    fs::create_dir(&path)?;
    let error = convert_or_acquire_service_claim(&path, Some(&reserved.nonce_path))
        .err()
        .expect("publishing a PID into a directory fails");
    assert_eq!(error.kind(), std::io::ErrorKind::IsADirectory);
    assert!(path.is_dir());
    assert!(!reserved.nonce_path.exists());
    assert!(fs::read(path.with_extension("pid.lock"))?.is_empty());
    assert_eq!(probe_daemon_lock(&path)?, ProbeState::Absent);
    fs::remove_dir(&path)?;
    let mut claim =
        claim_pid_file(&path, Role::Maintenance)?.expect("failed writer released flock");
    assert_eq!(probe_daemon_lock(&path)?, ProbeState::Maintenance);
    let nonce_path = dir.path().join("gobby.pid.service-nonce");
    fs::write(&nonce_path, "foreign nonce")?;
    assert!(claim.into_service_reservation("launchd").is_err());
    assert!(claim.fileno().is_some());
    assert!(claim_pid_file(&path, Role::Maintenance)?.is_none());
    assert_eq!(fs::read_to_string(&nonce_path)?, "foreign nonce");
    claim.release();
    assert_eq!(probe_daemon_lock(&path)?, ProbeState::Transitioning);
    let claim = claim_pid_file(&path, Role::Maintenance)?.expect("retry recovers transition");
    assert_eq!(probe_daemon_lock(&path)?, ProbeState::Maintenance);
    drop(claim);
    fs::remove_file(&nonce_path)?;
    Ok(())
}

#[test]
fn canonical_generation_contract() -> anyhow::Result<()> {
    for (previous, expected) in [
        (json!("١"), 1),
        (json!("+1"), 1),
        (json!("1_0"), 1),
        (json!(" 1"), 1),
        (json!(""), 1),
        (json!("01"), 1),
        (json!("-0"), 1),
        (json!("-1"), 1),
        (json!(3.0), 1),
        (json!(true), 1),
        (json!(false), 1),
        (json!("1__2"), 1),
        (json!("3_"), 1),
        (json!("+_1"), 1),
        (json!(-2), 1),
        (json!([3]), 1),
        (json!(null), 1),
        (json!(0), 1),
        (json!("0"), 1),
        (json!(3), 4),
        (json!("10"), 11),
    ] {
        let dir = TempDir::new()?;
        let path = dir.path().join("gobby.pid");
        let mut previous_record = parse_record(DAEMON)?;
        previous_record["generation"] = previous;
        fs::write(
            path.with_extension("pid.lock"),
            encode_record(&previous_record)?,
        )?;
        let claim = claim_pid_file(&path, Role::Maintenance)?.expect("claim");
        assert_eq!(claim.generation.to_string(), expected.to_string());
        assert_eq!(record(&path)?["generation"], expected);
    }
    Ok(())
}

#[test]
fn unbounded_generations_interoperate_with_python() -> anyhow::Result<()> {
    let dir = TempDir::new()?;
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let prepare = r#"import json, sys
from pathlib import Path
from gobby.runner_pid_record import encode_record, decode_record, next_generation
from gobby.runner_pid_file import reserve_service_start
generations = [2**63-1, 2**63, 2**64-1, 2**64, -(2**63)-1,
               10**100, -(10**100), str(10**100), str(-(10**100)), 1e100, -1e100,
               '١', '+1', '1_0', ' 1', '', '01', '-0', True, False, 0, '0', 3.0, None, [1]]
cases = []
for mode in ('claim', 'reserve', 'convert', 'held'):
    for i, generation in enumerate(generations):
        p = Path(sys.argv[1]) / f'{mode}-{i}.pid'
        lock = p.with_name(p.name + '.lock')
        if mode == 'convert':
            reserve_service_start(p, backend='launchd')
            record = decode_record(lock.read_bytes())
            assert record is not None
        else:
            record = {'version': 1, 'state': 'role', 'role': 'maintenance',
                      'pid': 99999999, 'boot_id': 'previous', 'reservation': None, 'ack': None}
        record['generation'] = generation
        record['extra'] = {'nested': [10**100, -(10**100)]}
        lock.write_bytes(encode_record(record))
        cases.append({'path': str(p), 'mode': mode,
                      'expected': str(next_generation(record) + (1 if mode == 'held' else 0))})
print(json.dumps(cases))
"#;
    let output = Command::new("uv")
        .env("UV_PROJECT_ENVIRONMENT", repo_venv())
        .args(["run", "--no-sync", "python", "-c", prepare])
        .arg(dir.path())
        .current_dir(&root)
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let cases: Vec<Value> = serde_json::from_slice(&output.stdout)?;
    for case in &cases {
        let path = Path::new(case["path"].as_str().expect("path"));
        // Decoding must preserve Python's checksum before any acquisition.
        let raw = fs::read(path.with_extension("pid.lock"))?;
        let prior = decode_record(&raw).expect("Python record");
        assert_eq!(encode_record(&prior)?, raw);
        match case["mode"].as_str().expect("mode") {
            "claim" => {
                drop(claim_pid_file(path, Role::Maintenance)?.expect("claim"));
            }
            "reserve" => {
                reserve_service_start(path, "launchd")?;
            }
            "convert" => {
                let payload: Value = serde_json::from_str(prior["reservation"].get())?;
                let nonce = Path::new(payload["nonce_path"].as_str().expect("nonce path"));
                drop(convert_or_acquire_service_claim(path, Some(nonce))?);
                assert!(!nonce.exists());
            }
            "held" => {
                let mut claim = claim_pid_file(path, Role::Maintenance)?.expect("claim");
                claim.into_service_reservation("launchd")?;
                assert!(claim.fileno().is_none());
            }
            _ => panic!("unexpected mode"),
        }
        let result =
            decode_record(&fs::read(path.with_extension("pid.lock"))?).expect("Rust record");
        assert_eq!(
            result["generation"].get(),
            case["expected"].as_str().expect("expected"),
            "{case}"
        );
    }
    let verify = r#"import json, sys
from pathlib import Path
from gobby.runner_pid_record import decode_record, encode_record
for case in json.loads(sys.argv[1]):
    p = Path(case['path'])
    raw = p.with_name(p.name + '.lock').read_bytes()
    record = decode_record(raw)
    assert record is not None, case
    assert record['generation'] == int(case['expected']), (case, record)
    assert encode_record(record) == raw, case
"#;
    let output = Command::new("uv")
        .env("UV_PROJECT_ENVIRONMENT", repo_venv())
        .args(["run", "--no-sync", "python", "-c", verify])
        .arg(serde_json::to_string(&cases)?)
        .current_dir(root)
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

#[test]
fn cleanup_preserves_matching_nonce_with_foreign_permissions() -> anyhow::Result<()> {
    let dir = TempDir::new()?;
    let path = dir.path().join("gobby.pid");
    let reserved = reserve_service_start(&path, "systemd")?;
    fs::set_permissions(&reserved.nonce_path, fs::Permissions::from_mode(0o644))?;
    assert_eq!(cancel_service_reservation(&path)?, ProbeState::Absent);
    assert_eq!(fs::read_to_string(&reserved.nonce_path)?, reserved.nonce);
    let mut stale = parse_record(RESERVATION)?;
    stale["reservation"]["nonce_path"] = json!(reserved.nonce_path);
    stale["reservation"]["nonce"] = json!(reserved.nonce);
    fs::write(path.with_extension("pid.lock"), encode_record(&stale)?)?;
    let claim = claim_pid_file(&path, Role::Maintenance)?.expect("stale admission");
    assert!(reserved.nonce_path.exists());
    drop(claim);
    Ok(())
}

#[test]
fn reservation_freshness_matches_python_coercions() {
    let base = json!({"boot_id":"boot","issued_at":" 100.25 ","age_bound_seconds":" 30 "});
    assert!(reservation_is_live(Some(&base), 130.0, "boot"));
    assert!(!reservation_is_live(Some(&base), 130.25, "boot"));
    assert!(!reservation_is_live(Some(&base), 100.0, "different"));
    assert!(reservation_is_live(Some(&base), 90.0, "boot"));
    let bad = json!({"boot_id":"boot","issued_at":[],"age_bound_seconds":30});
    assert!(!reservation_is_live(Some(&bad), 0.0, "boot"));
    let boolean = json!({"boot_id":"boot","issued_at":true,"age_bound_seconds":true});
    assert!(reservation_is_live(Some(&boolean), 1.5, "boot"));
    assert!(!reservation_is_live(Some(&boolean), 2.0, "boot"));
}

#[test]
fn rust_records_are_parsed_by_python() -> anyhow::Result<()> {
    let dir = TempDir::new()?;
    let path = dir.path().join("雪-😀.pid");
    let reserved = reserve_service_start(&path, "launchd")?;
    let script = r#"import sys
from pathlib import Path
from gobby.runner_pid_record import decode_record, encode_record
from gobby.runner_pid_file import probe_daemon_lock, ProbeState
p = Path(sys.argv[1]); raw = p.with_name(p.name + '.lock').read_bytes()
record = decode_record(raw)
assert record is not None and record['state'] == 'reservation'
assert encode_record(record) == raw
assert probe_daemon_lock(p).state is ProbeState.LIVE_RESERVATION
"#;
    let output = Command::new("uv")
        .env("UV_PROJECT_ENVIRONMENT", repo_venv())
        .args(["run", "--no-sync", "python", "-c", script])
        .arg(&path)
        .env(
            "DATABASE_URL",
            "postgresql://gobby_test:gobby_test@127.0.0.1:60892/gobby_test",
        )
        .env("GOBBY_TEST_PROTECT", "1")
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
        .stdin(Stdio::null())
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    cancel_service_reservation(&path)?;
    assert!(!reserved.nonce_path.exists());
    Ok(())
}
