//! RED 5139 item 2: the production host's pid, sec-23402-5139-Q2 with Q2-a. The pid is the one
//! the last successful open proved, and it counts only while the live process at that pid has
//! the start fingerprint that open read. Every other case answers `None`, so no group is
//! checked or signalled. No row reaches a real gterm host: each home is a fresh temporary
//! folder, where no host socket exists.

use gobby_terminals::host::{HostInfo, host_start_fingerprint};

use super::*;
use crate::run_terminal::GtermRunHost;

const FINGERPRINT: u64 = 1_700_000_000_123_456;

fn same(_pid: u32) -> Option<u64> {
    Some(FINGERPRINT)
}

fn reused(_pid: u32) -> Option<u64> {
    Some(FINGERPRINT + 1)
}

fn gone(_pid: u32) -> Option<u64> {
    None
}

fn proof(start_fingerprint: Option<u64>) -> HostInfo {
    HostInfo {
        pid: HOST_PID,
        epoch: EPOCH.to_owned(),
        version: "fixture".to_owned(),
        adopted: true,
        start_fingerprint,
    }
}

fn host(
    pool: &Arc<Pool>,
    home: &tempfile::TempDir,
    fingerprint: fn(u32) -> Option<u64>,
) -> GtermRunHost {
    GtermRunHost::with_fingerprint(
        Arc::clone(pool),
        home.path().to_path_buf(),
        MACHINE,
        fingerprint,
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_pid_is_known_before_an_open_proves_one() -> Result<()> {
    let hub = hub().await?;
    let home = tempfile::tempdir()?;
    let host = host(&hub.pool, &home, same);

    assert_eq!(host.pid(), None);
    assert_eq!(host.proven_epoch(), None);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_proven_pid_counts_while_its_start_fingerprint_matches() -> Result<()> {
    let hub = hub().await?;
    let home = tempfile::tempdir()?;
    let host = host(&hub.pool, &home, same);

    host.prove(&proof(Some(FINGERPRINT)));

    assert_eq!(host.pid(), Some(HOST_PID));
    assert_eq!(host.proven_epoch().as_deref(), Some(EPOCH));
    Ok(())
}

/// A reused pid, a pid with no live process, and a host whose start was never read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pid_whose_start_does_not_match_or_was_not_read_is_unknown() -> Result<()> {
    let hub = hub().await?;
    let home = tempfile::tempdir()?;
    for (case, fingerprint, recorded) in [
        (
            "reused",
            reused as fn(u32) -> Option<u64>,
            Some(FINGERPRINT),
        ),
        ("gone", gone, Some(FINGERPRINT)),
        ("unread", same, None),
    ] {
        let host = host(&hub.pool, &home, fingerprint);
        host.prove(&proof(recorded));
        assert_eq!(host.pid(), None, "{case}");
    }

    // A later open that read no start clears the pid an earlier one proved.
    let host = host(&hub.pool, &home, same);
    host.prove(&proof(Some(FINGERPRINT)));
    host.prove(&proof(None));
    assert_eq!(host.pid(), None, "cleared");
    Ok(())
}

/// No host listens under a fresh home, so the open fails. The pid and epoch the last
/// successful open proved stay, and the refusal names its kind only, never the home.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_open_keeps_the_last_proof_and_names_no_path() -> Result<()> {
    let hub = hub().await?;
    let home = tempfile::tempdir()?;
    let host = host(&hub.pool, &home, same);
    host.prove(&proof(Some(FINGERPRINT)));

    let Err(error) = host.open().await else {
        anyhow::bail!("a host opened under a fresh home");
    };

    let text = format!("{error:?} {error}");
    let home_text = home.path().to_string_lossy();
    assert!(!text.contains(home_text.as_ref()), "{text}");
    assert_eq!(host.pid(), Some(HOST_PID));
    assert_eq!(host.proven_epoch().as_deref(), Some(EPOCH));
    Ok(())
}

/// The 23402 row: a host whose stored start no longer matches the live pid gives no group
/// check or signal. The same group with the host's start still matching is stopped by
/// SIGTERM, so it is the pid alone that differs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_whose_start_changed_leaves_every_group_unchecked() -> Result<()> {
    let hub = hub().await?;
    let home = tempfile::tempdir()?;
    let bound = live_row(&hub.pool, fixture_process()).await?;

    let matching = host(&hub.pool, &home, same);
    matching.prove(&proof(Some(FINGERPRINT)));
    let groups = Arc::new(FakeGroups::alive(Some(TABLE_BORN)));
    let terminal = RunTerminals::new(Arc::clone(&hub.pool), Arc::new(matching), faked(&groups))
        .terminal(RUN, TERMINAL);
    assert_eq!(
        terminal.stop(Some(&bound), DEADLINE).await,
        Ok(Held::Attempt(StopOutcome::Confirmed)),
        "the matching host"
    );
    assert_eq!(groups.signals(), vec![(PGID_U32, Signal::Term)]);

    let changed = host(&hub.pool, &home, reused);
    changed.prove(&proof(Some(FINGERPRINT)));
    let groups = Arc::new(FakeGroups::alive(Some(TABLE_BORN)));
    let terminal = RunTerminals::new(Arc::clone(&hub.pool), Arc::new(changed), faked(&groups))
        .terminal(RUN, TERMINAL);
    let present = terminal.present(Some(&bound)).await;
    let stopped = terminal.stop(Some(&bound), DEADLINE).await;
    let sent = groups.sent.lock().expect("sent").clone();
    assert_eq!(
        (present, stopped, sent),
        (
            Err(failure("presence_unproven")),
            Err(failure("stop_unproven")),
            Vec::new()
        ),
        "the changed host"
    );
    Ok(())
}

#[test]
fn the_live_start_fingerprint_reads_this_process_and_no_pid_zero() {
    let own = std::process::id();
    let first = host_start_fingerprint(own);
    assert!(first.is_some(), "this process has a start");
    assert_eq!(host_start_fingerprint(own), first, "a start does not move");
    assert_eq!(host_start_fingerprint(0), None);
}
