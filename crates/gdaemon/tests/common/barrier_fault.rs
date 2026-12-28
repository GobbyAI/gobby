//! Database faults for the native hook barrier classification.
//!
//! The step reads the database only for a drain that timed out, so each fault needs a residue
//! envelope that names the run and that no pass can settle.

use std::path::Path;

use postgres::Client;
use uuid::Uuid;

const DAEMON_LOG: &str = "logs/daemon.log";
const CLASSIFICATION_FAILED: &str = "recovery step hook_barrier_classification failed:";
/// Why the native classification failed when its update confirmed no fence.
const FENCE_UNRECORDED: &str = "agent run fence was not recorded";
/// The run metadata under [`spoil_fence`].
const SPOILED: &str = r#"["fixture"]"#;

fn connect(database_url: &str) -> Result<Client, String> {
    gobby_core::postgres::connect_readwrite_without_grant(database_url)
        .map_err(|_| "connect to the isolated fixture database".to_owned())
}

fn run_key(run_id: &str) -> Result<Uuid, String> {
    Uuid::parse_str(run_id).map_err(|_| "the fixture's run id is no UUID".to_owned())
}

/// Makes the run's fence unrecordable: an array takes the fence object in as an element, so the
/// update confirms no fence and its transaction rolls back. Every classification of a drain that
/// left the run unresolved fails until [`restore_fence`].
///
/// A trigger that refuses the update cannot do this: the daemon's schema check finds it.
pub fn spoil_fence(database_url: &str, run_id: &str) -> Result<(), String> {
    update_metadata(database_url, run_id, &format!("'{SPOILED}'::jsonb"))
}

/// Undoes [`spoil_fence`] on a run that was seeded without metadata.
pub fn restore_fence(database_url: &str, run_id: &str) -> Result<(), String> {
    update_metadata(database_url, run_id, "NULL")
}

/// The native classification's failure lines in the daemon log that carry `reason`.
pub fn classification_failures(home: &Path, reason: &str) -> usize {
    log_lines(home, DAEMON_LOG)
        .iter()
        .filter(|line| line.contains(CLASSIFICATION_FAILED) && line.contains(reason))
        .count()
}

/// Checks a run under [`spoil_fence`] after `ended` generations failed: each generation failed
/// its classification once for the missing fence, the row is as the fixture left it, and nothing
/// else in the daemon's logs failed a recovery step or complained about the run.
pub fn spoiled_fence_failures(
    home: &Path,
    database_url: &str,
    run_id: &str,
    ended: usize,
    boots: impl Fn() -> usize,
) -> Vec<String> {
    let mut failures = Vec::new();
    // `ended` was read before this count and the boots after it, so a generation that fails in
    // between breaks neither bound.
    let logged = classification_failures(home, FENCE_UNRECORDED);
    let booted = boots();
    if logged == 0 || logged < ended || logged > booted {
        failures.push(format!(
            "each generation failed its classification once with {FENCE_UNRECORDED:?}: {logged} \
             failure(s) for {ended} ended generation(s) and {booted} worker boot(s)"
        ));
    }
    let intact = run_key(run_id).and_then(|run| {
        connect(database_url)?
            .query_one(
                &format!(
                    "SELECT resume_metadata_json IS NOT DISTINCT FROM '{SPOILED}'::jsonb
                     FROM agent_runs WHERE id = $1"
                ),
                &[&run],
            )
            .map(|row| row.get::<_, bool>(0))
            .map_err(|error| format!("read the fixture run's metadata: {error}"))
    });
    if intact != Ok(true) {
        failures.push(format!(
            "the failed classification left the run's metadata at {SPOILED}: {intact:?}"
        ));
    }
    for log in [DAEMON_LOG, "logs/errors.log", "logs/daemon_error.log"] {
        failures.extend(log_lines(home, log).into_iter().filter_map(|line| {
            let own = line.contains(CLASSIFICATION_FAILED) && line.contains(FENCE_UNRECORDED);
            let step = line.contains("recovery step ") && line.contains(" failed:");
            let routine = line.contains(" - INFO ") || line.contains(" - DEBUG ");
            // A Python reader that takes the array for an object names its type, not the run.
            let tripped = line.contains("'list' object");
            (!own && (step || tripped || line.contains(run_id) && !routine))
                .then(|| format!("{log} reports another failure: {line}"))
        }));
    }
    failures
}

fn log_lines(home: &Path, log: &str) -> Vec<String> {
    std::fs::read_to_string(home.join(log))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

/// Makes the run's row unreadable for the native lookup only: its metadata gains a number that
/// PostgreSQL and Python hold and `serde_json` refuses as out of range.
pub fn break_lookup(database_url: &str, run_id: &str) -> Result<(), String> {
    update_metadata(
        database_url,
        run_id,
        "COALESCE(NULLIF(resume_metadata_json, 'null'::jsonb), '{}'::jsonb)
             || jsonb_build_object('fixture_number', 1e400::numeric)",
    )
}

/// Undoes [`break_lookup`].
pub fn restore_lookup(database_url: &str, run_id: &str) -> Result<(), String> {
    update_metadata(
        database_url,
        run_id,
        "NULLIF(resume_metadata_json - 'fixture_number', '{}'::jsonb)",
    )
}

fn update_metadata(database_url: &str, run_id: &str, value: &str) -> Result<(), String> {
    let updated = connect(database_url)?
        .execute(
            &format!("UPDATE agent_runs SET resume_metadata_json = {value} WHERE id = $1"),
            &[&run_key(run_id)?],
        )
        .map_err(|error| format!("change the fixture run's metadata: {error}"))?;
    if updated == 1 {
        Ok(())
    } else {
        Err(format!("{updated} fixture runs changed instead of one"))
    }
}

/// Whether the run is marked as pending reconciliation.
pub fn fenced(database_url: &str, run_id: &str) -> Result<bool, String> {
    connect(database_url)?
        .query_one(
            "SELECT COALESCE(resume_metadata_json -> 'reconciliation_pending' = 'true'::jsonb, false)
             FROM agent_runs WHERE id = $1",
            &[&run_key(run_id)?],
        )
        .map(|row| row.get(0))
        .map_err(|error| format!("read the fixture run's fence: {error}"))
}

/// A fixture transaction that holds a run's row, so the classification's plain read passes and
/// its fence update waits. Dropping it closes the connection and with it the lock, on a panic too.
pub struct FenceLatch {
    locker: Client,
    witness: Client,
    locker_pid: i32,
}

impl FenceLatch {
    pub fn hold(database_url: &str, run_id: &str) -> Result<Self, String> {
        let run = run_key(run_id)?;
        let mut locker = connect(database_url)?;
        let witness = connect(database_url)?;
        let failed = |error: postgres::Error| format!("hold the fixture run's row: {error}");
        let locker_pid = locker
            .query_one("SELECT pg_backend_pid()", &[])
            .map_err(failed)?
            .get(0);
        locker.batch_execute("BEGIN").map_err(failed)?;
        locker
            .query_one("SELECT 1 FROM agent_runs WHERE id = $1 FOR UPDATE", &[&run])
            .map_err(failed)?;
        Ok(Self {
            locker,
            witness,
            locker_pid,
        })
    }

    /// The backend whose fence update waits on the held row, if one does.
    pub fn waiting(&mut self) -> Option<i32> {
        self.witness
            .query_opt(
                "SELECT pid FROM pg_stat_activity
                 WHERE wait_event_type = 'Lock' AND $1 = ANY(pg_blocking_pids(pid))
                   AND query LIKE 'UPDATE agent_runs%reconciliation_pending%'",
                &[&self.locker_pid],
            )
            .expect("observe the fence update's row lock wait")
            .map(|row| row.get(0))
    }

    /// Ends the lock transaction; a waiting fence update goes on.
    pub fn release(mut self) {
        self.locker
            .batch_execute("ROLLBACK")
            .expect("release the fixture run's row");
    }
}

/// Whether the backend `pid` is gone.
pub fn backend_ended(database_url: &str, pid: i32) -> Result<bool, String> {
    connect(database_url)?
        .query_one(
            "SELECT NOT EXISTS (SELECT 1 FROM pg_stat_activity WHERE pid = $1)",
            &[&pid],
        )
        .map(|row| row.get(0))
        .map_err(|error| format!("look for the killed daemon's backend: {error}"))
}
