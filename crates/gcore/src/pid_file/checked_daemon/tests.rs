use std::fs;

use anyhow::Context;
use serde_json::value::to_raw_value;

use super::{read_checked_daemon, recorded_daemon_generation};
use crate::pid_file::{
    ProbeState, Role, claim_pid_file, current_boot_id, probe_daemon_lock, read_record, suffixed,
    write_record,
};
use crate::process_identity::process_birth_identity;

#[test]
fn checks_the_recorded_birth_and_generation() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let pid_file = home.path().join("gobby.pid");
    let _claim = claim_pid_file(&pid_file, Role::Daemon)?.context("fixture claim refused")?;
    let lock_file = suffixed(&pid_file, ".lock");
    let before = fs::read(&lock_file)?;
    let actual = read_checked_daemon(&pid_file)?.context("live daemon identity not proven")?;
    let birth = process_birth_identity(std::process::id()).context("fixture birth unavailable")?;

    assert_eq!(actual.pid, std::process::id());
    assert_eq!(actual.boot_id, current_boot_id());
    assert_eq!(actual.generation, "1");
    assert_eq!(actual.birth_time_bits, birth.created_at.to_bits());
    assert_eq!(fs::read(&lock_file)?, before);
    Ok(())
}

#[test]
fn the_recorded_generation_never_blocks_a_claim() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let pid_file = home.path().join("gobby.pid");
    assert_eq!(recorded_daemon_generation(&pid_file)?, None);
    let mut claim = claim_pid_file(&pid_file, Role::Daemon)?.context("fixture claim refused")?;
    assert_eq!(recorded_daemon_generation(&pid_file)?.as_deref(), Some("1"));

    // A claim has no retry, so one refusal here would keep a real daemon from starting.
    let stop = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                let _ = recorded_daemon_generation(&pid_file);
            }
        });
        let claims = (0..20).try_for_each(|_| {
            claim.release();
            claim = claim_pid_file(&pid_file, Role::Daemon)?.context("a reader blocked a claim")?;
            anyhow::Ok(())
        });
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        claims
    })?;
    assert_eq!(
        recorded_daemon_generation(&pid_file)?.as_deref(),
        Some("21")
    );

    let lock_file = suffixed(&pid_file, ".lock");
    let record = fs::read(&lock_file)?;
    fs::write(&lock_file, &record[..record.len() / 2])?;
    assert_eq!(recorded_daemon_generation(&pid_file)?, None);
    Ok(())
}

#[test]
fn unproven_births_cannot_authorize_stop() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let pid_file = home.path().join("gobby.pid");
    let mut claim = claim_pid_file(&pid_file, Role::Daemon)?.context("fixture claim refused")?;
    let identity = read_checked_daemon(&pid_file)?.context("initial daemon identity not proven")?;
    let file = claim.file.as_mut().context("fixture lock missing")?;
    let mut record = read_record(file)?.context("fixture record missing")?;

    let stale = (f64::from_bits(identity.birth_time_bits) - 60.0).to_bits();
    record.insert("birth_time_bits".into(), to_raw_value(&stale)?);
    write_record(file, &record)?;
    assert_eq!(
        read_checked_daemon(&pid_file)?,
        None,
        "stale birth admitted"
    );

    record.insert("birth_time_bits".into(), to_raw_value("unreadable")?);
    write_record(file, &record)?;
    assert_eq!(
        read_checked_daemon(&pid_file)?,
        None,
        "malformed birth admitted"
    );

    record.remove("birth_time_bits");
    write_record(file, &record)?;
    assert_eq!(
        read_checked_daemon(&pid_file)?,
        None,
        "missing birth admitted"
    );
    assert_eq!(probe_daemon_lock(&pid_file)?, ProbeState::Daemon);
    Ok(())
}

#[test]
fn another_boot_cannot_authorize_stop() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let pid_file = home.path().join("gobby.pid");
    let mut claim = claim_pid_file(&pid_file, Role::Daemon)?.context("fixture claim refused")?;
    read_checked_daemon(&pid_file)?.context("initial daemon identity not proven")?;
    let file = claim.file.as_mut().context("fixture lock missing")?;
    let mut record = read_record(file)?.context("fixture record missing")?;
    record.insert("boot_id".into(), to_raw_value("another-boot")?);
    write_record(file, &record)?;

    assert_eq!(read_checked_daemon(&pid_file)?, None);
    Ok(())
}

#[test]
fn maintenance_lock_cannot_authorize_stop() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let pid_file = home.path().join("gobby.pid");
    let mut claim =
        claim_pid_file(&pid_file, Role::Maintenance)?.context("fixture claim refused")?;
    let file = claim.file.as_mut().context("fixture lock missing")?;
    let mut record = read_record(file)?.context("fixture record missing")?;
    let birth = process_birth_identity(std::process::id()).context("fixture birth unavailable")?;
    record.insert(
        "birth_time_bits".into(),
        to_raw_value(&birth.created_at.to_bits())?,
    );
    write_record(file, &record)?;
    fs::write(&pid_file, std::process::id().to_string())?;
    assert_eq!(probe_daemon_lock(&pid_file)?, ProbeState::Maintenance);

    assert_eq!(read_checked_daemon(&pid_file)?, None);
    Ok(())
}

#[test]
fn a_released_lock_cannot_authorize_stop() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let pid_file = home.path().join("gobby.pid");
    let mut claim = claim_pid_file(&pid_file, Role::Daemon)?.context("fixture claim refused")?;
    read_checked_daemon(&pid_file)?.context("initial daemon identity not proven")?;
    let lock_file = suffixed(&pid_file, ".lock");
    let before = fs::read(&lock_file)?;

    claim.release();

    assert_eq!(read_checked_daemon(&pid_file)?, None);
    assert_eq!(fs::read(&lock_file)?, before);
    assert!(pid_file.is_file());
    Ok(())
}
