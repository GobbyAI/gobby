use super::*;
use std::{
    collections::HashMap,
    sync::{Mutex, OnceLock},
};

type Callback = Box<dyn FnOnce() + Send>;
type Boundaries = HashMap<(PathBuf, &'static str), Callback>;

fn boundaries() -> &'static Mutex<Boundaries> {
    static BOUNDARIES: OnceLock<Mutex<Boundaries>> = OnceLock::new();
    BOUNDARIES.get_or_init(Mutex::default)
}

pub(super) fn at_boundary(path: &Path, boundary: &'static str) {
    let callback = boundaries()
        .lock()
        .unwrap()
        .remove(&(path.to_owned(), boundary));
    if let Some(callback) = callback {
        callback();
    }
}

fn replace_at(path: &Path, boundary: &'static str, marker: Option<PathBuf>) {
    let original = path.to_owned();
    let callback = Box::new(move || {
        let replacement = original.with_extension("replacement.tmp");
        fs::write(
            &replacement,
            br#"{"kind":"delivery-receipt","receipt_id":"new"}"#,
        )
        .unwrap();
        fs::rename(replacement, &original).unwrap();
        if let Some(marker) = marker {
            fs::write(marker, replacement_marker()).unwrap();
        }
    });
    assert!(
        boundaries()
            .lock()
            .unwrap()
            .insert((path.to_owned(), boundary), callback)
            .is_none()
    );
}

fn replacement_marker() -> &'static [u8] {
    br#"{"status":"processing","owner_token":"replacement-owner"}"#
}

fn fixture() -> Result<(tempfile::TempDir, PathBuf, SpoolIdentity, Ledger)> {
    let directory = tempfile::tempdir()?;
    let inbox = directory.path().join("hooks/inbox");
    fs::create_dir_all(&inbox)?;
    let path = inbox.join("hook.json");
    fs::write(&path, br#"{"hook_type":"PreToolUse"}"#)?;
    let (_, _, identity) = read_envelope(&path)?;
    let ledger = Ledger::new(inbox);
    Ok((directory, path, identity, ledger))
}

fn assert_replacement(path: &Path) {
    let bytes = fs::read(path).expect("producer replacement must remain at its original path");
    assert_eq!(bytes, br#"{"kind":"delivery-receipt","receipt_id":"new"}"#);
}

#[tokio::test]
async fn node_quarantine_retention_only_removes_expired_pairs() -> Result<()> {
    let (_directory, path, _, ledger) = fixture()?;
    let original_mtime = SystemTime::now() - Duration::from_secs(48 * 3600);
    File::open(&path)?.set_modified(original_mtime)?;
    let (_, _, identity) = read_envelope(&path)?;
    quarantine(&path, "superseded_hook", &identity).await?;
    assert!(
        !path.try_exists()?,
        "the spool writer must move the envelope"
    );

    let quarantine_dir = ledger.inbox.join("quarantine");
    let pair = fs::read_dir(&quarantine_dir)?.collect::<io::Result<Vec<_>>>()?;
    assert_eq!(
        pair.len(),
        2,
        "the spool writer must create a quarantine pair"
    );

    // A new envelope can occupy the original spool path while the pair ages.
    fs::write(&path, br#"{"hook_type":"PreToolUse"}"#)?;
    let (live, _, _) = read_envelope(&path)?;
    let anchor = SystemTime::now();
    let policy = QuarantinePolicy::from_settings(&BTreeMap::new());
    prune_quarantined_hooks(&ledger, anchor + Duration::from_secs(23 * 3600), policy).await?;
    for entry in &pair {
        assert!(
            entry.path().try_exists()?,
            "fresh quarantine member was pruned"
        );
    }

    prune_quarantined_hooks(&ledger, anchor + Duration::from_secs(25 * 3600), policy).await?;
    for entry in &pair {
        assert!(
            !entry.path().try_exists()?,
            "expired quarantine member was retained"
        );
    }
    assert_eq!(read_envelope(&path)?.0, live);
    Ok(())
}

#[tokio::test]
async fn drain_boundary_unlink_preserves_producer_replacement() -> Result<()> {
    let (_directory, path, identity, _ledger) = fixture()?;
    replace_at(&path, "unlink", None);
    unlink(&path, &identity).await?;
    assert_replacement(&path);
    Ok(())
}

#[tokio::test]
async fn drain_boundary_quarantine_preserves_producer_replacement() -> Result<()> {
    let (_directory, path, identity, _ledger) = fixture()?;
    replace_at(&path, "quarantine", None);
    quarantine(&path, "superseded_hook", &identity).await?;
    assert_replacement(&path);
    Ok(())
}

async fn marker_boundary(disposition: Disposition, boundary: &'static str) -> Result<Vec<u8>> {
    let (_directory, path, identity, ledger) = fixture()?;
    assert!(ledger.claim("hook").await?.is_some());
    let marker = fs::read_dir(ledger.inbox.join("processed"))?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .find(|path| {
            path.extension()
                .is_some_and(|extension| extension == "json")
        })
        .expect("claim created one marker");
    replace_at(&path, boundary, Some(marker.clone()));
    apply(&ledger, "hook", &path, disposition, &identity).await?;
    assert_replacement(&path);
    Ok(fs::read(marker).expect("replacement marker must remain owned"))
}

#[tokio::test]
async fn drain_boundary_requeued_preserves_replacement_marker() -> Result<()> {
    assert_eq!(
        marker_boundary(Disposition::Requeued, "forget").await?,
        replacement_marker()
    );
    Ok(())
}

#[tokio::test]
async fn drain_boundary_release_preserves_replacement_marker() -> Result<()> {
    assert_eq!(
        marker_boundary(Disposition::BelowFloor, "release").await?,
        replacement_marker()
    );
    Ok(())
}

#[test]
fn drain_claim_identity_mismatch_restores_captured_replacement() -> Result<()> {
    let (_directory, path, identity, _ledger) = fixture()?;
    replace_at(&path, "replacement", None);
    at_boundary(&path, "replacement");
    assert!(DrainClaim::take(&path, &identity)?.is_none());
    assert_replacement(&path);
    Ok(())
}

#[test]
fn drain_claim_recovery_preserves_newer_original() -> Result<()> {
    let (_directory, path, identity, ledger) = fixture()?;
    let claim = DrainClaim::take(&path, &identity)?.expect("original claimed");
    let private = claim.path.clone();
    replace_at(&path, "replacement", None);
    at_boundary(&path, "replacement");
    drop(claim);
    assert_replacement(&path);
    assert!(
        private.exists(),
        "older claim must survive a producer collision"
    );
    let lock = prepare_drain(&ledger.inbox)?.expect("first pass owns lock");
    assert_replacement(&path);
    assert!(private.exists());
    assert!(
        prepare_drain(&ledger.inbox)?.is_none(),
        "overlapping pass must skip recovery"
    );
    drop(lock);
    fs::remove_file(&path)?;
    let _lock = prepare_drain(&ledger.inbox)?.expect("later pass owns lock");
    assert_eq!(fs::read(&path)?, br#"{"hook_type":"PreToolUse"}"#);
    assert!(!private.exists(), "restored claim must be consumed once");
    Ok(())
}

#[test]
fn drain_claim_recovery_finishes_interrupted_restore() -> Result<()> {
    let (_directory, path, identity, ledger) = fixture()?;
    let claim = DrainClaim::take(&path, &identity)?.expect("original claimed");
    let private = claim.path.clone();
    // A crash after publication but before removing the private link.
    fs::hard_link(&private, &path)?;
    std::mem::forget(claim);
    let _lock = prepare_drain(&ledger.inbox)?.expect("recovery owns lock");
    assert_eq!(fs::read(&path)?, br#"{"hook_type":"PreToolUse"}"#);
    assert!(
        !private.exists(),
        "published claim must not be replayed twice"
    );
    Ok(())
}

#[tokio::test]
async fn drain_claim_cancelled_pass_keeps_detached_worker_lock() -> Result<()> {
    let (_directory, path, mut identity, ledger) = fixture()?;
    identity._drain_lock = Some(Arc::new(
        prepare_drain(&ledger.inbox)?.expect("pass owns lock"),
    ));
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (resume_tx, resume_rx) = std::sync::mpsc::channel();
    assert!(
        boundaries()
            .lock()
            .unwrap()
            .insert(
                (path.clone(), "unlink"),
                Box::new(move || {
                    entered_tx.send(()).unwrap();
                    resume_rx
                        .recv_timeout(Duration::from_secs(5))
                        .expect("test releases detached worker");
                })
            )
            .is_none()
    );
    let worker_path = path.clone();
    let pass = tokio::spawn(async move { unlink(&worker_path, &identity).await });
    tokio::time::timeout(Duration::from_secs(5), entered_rx).await??;
    pass.abort();
    assert!(pass.await.unwrap_err().is_cancelled());
    assert!(
        prepare_drain(&ledger.inbox)?.is_none(),
        "detached worker must still exclude a second pass"
    );
    resume_tx.send(())?;
    let lock_path = ledger.inbox.join(".drain.lock");
    // Blocking acquisition synchronizes with completion, without polling or sleeps.
    let finished = tokio::task::spawn_blocking(move || -> io::Result<File> {
        let lock = OpenOptions::new().read(true).write(true).open(lock_path)?;
        loop {
            // SAFETY: the descriptor is owned by lock for the whole flock call.
            if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } == 0 {
                return Ok(lock);
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    });
    let finished_lock = tokio::time::timeout(Duration::from_secs(5), finished).await???;
    drop(finished_lock);
    assert!(
        prepare_drain(&ledger.inbox)?.is_some(),
        "next pass can claim after worker completion"
    );
    assert!(!path.exists(), "detached worker completed the unlink");
    Ok(())
}

/// Dropping the drain lock frees it even while a child still holds a copy of its description,
/// so the next pass is never skipped because this process was starting a child.
#[test]
fn dropping_the_drain_lock_frees_it_while_a_child_holds_a_copy() -> Result<()> {
    use crate::nodes::mid_spawn::MidSpawnChild;

    let directory = tempfile::tempdir()?;
    let lock = prepare_drain(directory.path())?.expect("first pass owns lock");
    let child = MidSpawnChild::start()?;
    drop(lock);
    let again = prepare_drain(directory.path())?.is_some();
    child.finish()?;
    assert!(
        again,
        "the dropped drain lock stayed held through the child's copy"
    );
    Ok(())
}

#[test]
fn node_quarantine_policy_uses_machine_settings_and_historical_defaults() {
    use std::collections::BTreeMap;

    let defaults = QuarantinePolicy::from_settings(&BTreeMap::new());
    assert_eq!(defaults.interval, Duration::from_secs(3600));
    assert_eq!(defaults.retention, Duration::from_secs(86400));
    assert_eq!(defaults.scan_limit, 100_000);
    assert_eq!(defaults.sidecar_bytes, 65_536);

    let settings = BTreeMap::from([
        ("hooks.quarantine_interval_seconds".into(), "30".into()),
        ("hooks.quarantine_retention_seconds".into(), "120".into()),
        ("hooks.quarantine_scan_limit".into(), "45".into()),
        ("hooks.quarantine_sidecar_bytes".into(), "128".into()),
    ]);
    let policy = QuarantinePolicy::from_settings(&settings);
    assert_eq!(policy.interval, Duration::from_secs(30));
    assert_eq!(policy.retention, Duration::from_secs(120));
    assert_eq!(policy.scan_limit, 45);
    assert_eq!(policy.sidecar_bytes, 128);
}

#[tokio::test]
async fn node_quarantine_refuses_unmanaged_directory_links() -> Result<()> {
    use std::os::unix::fs::symlink;

    let (home, path, identity, ledger) = fixture()?;
    let unrelated = home.path().join("unrelated");
    fs::create_dir(&unrelated)?;
    symlink(&unrelated, ledger.inbox.join("quarantine"))?;
    let policy = QuarantinePolicy::from_settings(&BTreeMap::new());

    assert!(
        quarantine(&path, "superseded_hook", &identity)
            .await
            .is_err()
    );
    assert!(
        prune_quarantined_hooks(&ledger, SystemTime::now(), policy)
            .await
            .is_err()
    );
    assert!(path.try_exists()?);
    assert!(fs::read_dir(&unrelated)?.next().is_none());
    Ok(())
}

#[tokio::test]
async fn node_quarantine_registration_runs_a_pass_before_starting_heartbeat() -> Result<()> {
    let (_directory, _path, _identity, ledger) = fixture()?;
    let quarantine_dir = ledger.inbox.join("quarantine");
    fs::create_dir(&quarantine_dir)?;
    let old = quarantine_dir.join("n-1-old.json");
    let fresh = quarantine_dir.join("n-2-fresh.json");
    File::create(&old)?.set_modified(SystemTime::now() - Duration::from_secs(180))?;
    File::create(&fresh)?;
    let settings = BTreeMap::from([("hooks.quarantine_retention_seconds".into(), "120".into())]);
    let mut host = HeartbeatHost::new();

    register_quarantine_job(&mut host, &ledger, &settings).await?;

    assert!(!old.try_exists()?);
    assert!(fresh.try_exists()?);
    assert!(
        register_quarantine_job(&mut host, &ledger, &settings)
            .await
            .is_err()
    );
    Ok(())
}
