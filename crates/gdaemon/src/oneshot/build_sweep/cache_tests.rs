use std::fs::{self, File};
use std::time::{Duration, UNIX_EPOCH};

use anyhow::Result;
use rustix::fs::{FlockOperation, flock};

use super::sweep;

#[test]
fn cache_apply_preserves_a_target_that_becomes_busy_after_ownership_snapshot() -> Result<()> {
    let home = tempfile::tempdir()?;
    let root = home.path().canonicalize()?.join("cache");
    let target = root.join("sandbox/cargo-target/orphan");
    let profile = target.join("debug");
    fs::create_dir_all(&profile)?;
    let artifact = profile.join("output");
    fs::write(&artifact, b"still in use")?;
    let lock = File::create(profile.join(".cargo-lock"))?;
    let then = UNIX_EPOCH + Duration::from_secs(946_684_800);
    lock.set_modified(then)?;
    for path in [&artifact, &profile, &target] {
        File::open(path)?.set_modified(then)?;
    }
    let checkout_snapshot = Vec::new();

    // A Cargo process can take a pre-existing profile lock without changing its mtime.
    flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
    let findings = sweep(&root, &checkout_snapshot, (946_771_201, 0), true);
    assert_eq!(findings.len(), 1);
    assert_eq!(
        findings[0].action, "refused",
        "a held Cargo lock must prevent removal"
    );
    assert_eq!(fs::read(artifact)?, b"still in use");
    Ok(())
}
