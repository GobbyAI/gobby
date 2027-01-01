//! The `SandboxReaping` slot over a hub (#27256): which runner and which root it may touch.
//! `tests/sandbox_reaper/sweep.rs` holds the rows of the file half.

use std::collections::BTreeMap;
use std::fs::{self, File};

use gobby_core::recovery_step::{RecoveryRegistry, RecoverySlot, StepTiming};

use super::*;
use crate::lifecycle::ownership::{OWNER_TABLE, OwnerKey};
use crate::nodes::agents::sandbox::reaper::StaleRoots;
use crate::run_cleanup::startup::{FAMILY, SandboxReaping, register};

const OLD: Duration = Duration::from_secs(2 * 60 * 60);
/// A chat's own run id, which no `agent_runs` row carries.
const CHAT: &str = "5e5d0000-0000-4000-8000-0000000000c1";

#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Logs {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Logs {
    /// Captures this thread's log lines while the guard lives.
    fn capture(&self) -> tracing::subscriber::DefaultGuard {
        let writer = self.clone();
        tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .without_time()
                .with_ansi(false)
                .with_writer(move || writer.clone())
                .finish(),
        )
    }

    fn lines(&self) -> Vec<String> {
        String::from_utf8_lossy(&self.0.lock().unwrap())
            .lines()
            .map(str::to_owned)
            .collect()
    }
}

/// The cleanup of a daemon that has just started.
fn cleanup(fixture: &Fixture) -> anyhow::Result<Arc<RunCleanup>> {
    installed(
        handles(Arc::clone(&fixture.pool), &fixture.homes),
        Arc::new(Deliveries::default()),
    )
    .get::<RunCleanup>()
    .context("the cleanup")
}

fn slot(cleanup: &Arc<RunCleanup>) -> anyhow::Result<SandboxReaping> {
    Ok(SandboxReaping::new(Arc::clone(cleanup), HUB.parse()?))
}

/// An old root of `run` with a violation log.
fn leftover(fixture: &Fixture, run: &str) -> anyhow::Result<PathBuf> {
    let root = fixture.homes.home.join("run/sandbox").join(run);
    fs::create_dir_all(root.join("logs"))?;
    fs::write(root.join("logs/violations.jsonl"), "{\"fixture\":1}\n")?;
    File::open(&root)?.set_modified(SystemTime::now() - OLD)?;
    Ok(root)
}

async fn set_status(fixture: &Fixture, run: &str, status: &str) -> anyhow::Result<()> {
    fixture
        .sql(&format!(
            "UPDATE agent_runs SET status = '{status}' WHERE id = '{run}'"
        ))
        .await
}

async fn recorded(fixture: &Fixture, run: &str) -> anyhow::Result<Value> {
    fixture
        .json(
            "SELECT jsonb_path_query_first(to_jsonb(r), '$.**.retained_violation_path')
             FROM agent_runs r WHERE id = $1",
            run,
        )
        .await
}

/// Row 10. A live web chat has a runner and no run row, so only its start tells it from an
/// orphan.
#[test]
fn a_runner_started_after_the_boot_is_no_orphan() -> anyhow::Result<()> {
    run(async |fixture| {
        seed_runs(&fixture).await?;
        let chat = Runner::spawn(&fixture.homes.home, CHAT)?;
        let cleanup = installed_since(
            handles(Arc::clone(&fixture.pool), &fixture.homes),
            Arc::new(Deliveries::default()),
            SystemTime::now() - Duration::from_secs(60),
        )
        .get::<RunCleanup>()
        .context("the cleanup")?;

        cleanup.reap_orphans(HUB.parse()?).await;

        assert!(chat.running(), "a live chat's runner stays");
        Ok(())
    })
}

/// Rows 10 and 14. The slot ends an earlier daemon's orphan and leaves an active run's runner.
/// A second round of the same process, and the unhealthy-run step after it, reap nothing more.
#[test]
fn the_slot_reaps_orphaned_runners_once_per_process() -> anyhow::Result<()> {
    run(async |fixture| {
        seed_runs(&fixture).await?;
        let home = &fixture.homes.home;
        let orphan = Runner::spawn(home, ORIGINAL_RUN)?;
        let active = Runner::spawn(home, OTHER_RUN)?;
        let cleanup = cleanup(&fixture)?;
        let slot = slot(&cleanup)?;

        slot.run().await;
        slot.swept().await;

        assert!(!orphan.running(), "the orphan is gone");
        assert!(active.running(), "an active run's runner stays");

        let second = Runner::spawn(home, ORIGINAL_RUN)?;
        let root = leftover(&fixture, ORIGINAL_RUN)?;
        slot.run().await;
        slot.swept().await;
        cleanup.reap_orphans(HUB.parse()?).await;

        assert!(second.running(), "the runners are reaped once");
        assert!(root.exists(), "the sweep runs once");
        Ok(())
    })
}

/// Rows 1, 3 and 9. An ended run's root goes and its log is recorded on that run. The root of
/// an active run stays, and a name that is no run id has no record.
#[test]
fn the_sweep_reaps_what_no_active_run_owns_and_records_the_kept_log() -> anyhow::Result<()> {
    run(async |fixture| {
        seed_runs(&fixture).await?;
        set_status(&fixture, RUN, "error").await?;
        let ended = leftover(&fixture, RUN)?;
        let active = leftover(&fixture, OTHER_RUN)?;
        let unknown = leftover(&fixture, "left-by-something-else")?;
        let logs = Logs::default();
        let _logging = logs.capture();
        let cleanup = cleanup(&fixture)?;

        cleanup.sweep_leftovers().await;

        assert!(!ended.exists() && !unknown.exists());
        assert!(active.exists(), "an active run's root stays");
        let kept = recorded(&fixture, RUN).await?;
        let kept = kept.as_str().context("the retained log's path")?;
        assert_eq!(fs::read_to_string(kept)?, "{\"fixture\":1}\n");
        assert_eq!(recorded(&fixture, OTHER_RUN).await?, Value::Null);
        let lines = logs.lines();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("INFO") && lines[0].contains("removed=2"));
        assert!(lines[0].contains("skipped=0"), "{lines:?}");

        cleanup.sweep_leftovers().await;
        assert_eq!(logs.lines().len(), 1, "an empty sweep logs nothing");
        Ok(())
    })
}

/// Row 4. The record of one run fails; the line names that run and no cause, and the next run
/// is still reaped and recorded.
#[test]
fn a_failed_record_is_logged_by_its_run_and_the_sweep_goes_on() -> anyhow::Result<()> {
    run(async |fixture| {
        seed_runs(&fixture).await?;
        set_status(&fixture, RUN, "error").await?;
        set_status(&fixture, OTHER_RUN, "error").await?;
        fixture
            .sql(&format!(
                "BEGIN;
                 SET LOCAL ROLE NONE;
                 CREATE FUNCTION refuse_record() RETURNS trigger LANGUAGE plpgsql AS
                     $$ BEGIN RAISE EXCEPTION 'fixture refusal'; END $$;
                 CREATE TRIGGER refuse_record BEFORE UPDATE ON agent_runs
                     FOR EACH ROW WHEN (OLD.id = '{RUN}') EXECUTE FUNCTION refuse_record();
                 COMMIT"
            ))
            .await?;
        let roots = [leftover(&fixture, RUN)?, leftover(&fixture, OTHER_RUN)?];
        let logs = Logs::default();
        let _logging = logs.capture();

        cleanup(&fixture)?.sweep_leftovers().await;

        assert!(roots.iter().all(|root| !root.exists()));
        assert_eq!(recorded(&fixture, RUN).await?, Value::Null);
        assert!(recorded(&fixture, OTHER_RUN).await?.is_string());
        let lines = logs.lines();
        let warned: Vec<_> = lines.iter().filter(|line| line.contains("WARN")).collect();
        assert_eq!(warned.len(), 1, "{lines:?}");
        assert!(warned[0].contains(RUN) && !warned[0].contains("fixture refusal"));
        Ok(())
    })
}

/// Row 11. The record of a kept log waits for a row lock another session holds, so the sweep
/// cannot end; the slot returns all the same.
#[test]
fn the_slot_does_not_wait_for_the_sweep() -> anyhow::Result<()> {
    run(async |fixture| {
        seed_runs(&fixture).await?;
        set_status(&fixture, RUN, "error").await?;
        let root = leftover(&fixture, RUN)?;
        let slot = slot(&cleanup(&fixture)?)?;
        let mut holder = fixture.pool.get().await?;
        let held = holder.transaction().await?;
        held.execute(
            "SELECT 1 FROM agent_runs WHERE id = $1 FOR UPDATE",
            &[&uuid(RUN)],
        )
        .await?;

        tokio::time::timeout(PROMPT, slot.run())
            .await
            .context("the slot waited for the sweep")?;
        let early = tokio::time::timeout(Duration::from_millis(200), slot.swept()).await;
        assert!(early.is_err(), "the sweep is still held");

        held.rollback().await?;
        tokio::time::timeout(PROMPT, slot.swept()).await?;
        assert!(!root.exists());
        assert!(recorded(&fixture, RUN).await?.is_string());
        Ok(())
    })
}

/// Row 12. A status that cannot be read keeps the run's root, counts it as skipped, and lets
/// the sweep and the start go on.
#[test]
fn a_failed_status_read_keeps_the_roots() -> anyhow::Result<()> {
    run(async |fixture| {
        seed_runs(&fixture).await?;
        set_status(&fixture, RUN, "error").await?;
        let root = leftover(&fixture, RUN)?;
        let cleanup = cleanup(&fixture)?;
        let logs = Logs::default();
        let _logging = logs.capture();
        fixture
            .sql(
                "BEGIN;
                 SET LOCAL ROLE NONE;
                 ALTER TABLE agent_runs RENAME TO agent_runs_hidden;
                 COMMIT",
            )
            .await?;

        cleanup.sweep_leftovers().await;

        assert!(root.exists(), "an unread run keeps its root");
        let lines = logs.lines();
        assert!(
            lines
                .iter()
                .any(|line| line.contains("INFO") && line.contains("skipped=1")),
            "{lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|line| line.contains("WARN") && line.contains(RUN)),
            "{lines:?}"
        );

        fixture
            .sql(
                "BEGIN;
                 SET LOCAL ROLE NONE;
                 ALTER TABLE agent_runs_hidden RENAME TO agent_runs;
                 COMMIT",
            )
            .await?;
        cleanup.sweep_leftovers().await;
        assert!(!root.exists(), "the read was the only reason");
        Ok(())
    })
}

/// Row 13. A deployment that was replaced removes and records nothing.
#[test]
fn a_replaced_deployment_sweeps_nothing() -> anyhow::Result<()> {
    run(async |fixture| {
        seed_runs(&fixture).await?;
        set_status(&fixture, RUN, "error").await?;
        let root = leftover(&fixture, RUN)?;
        let unknown = leftover(&fixture, "left-by-something-else")?;
        let cleanup = cleanup(&fixture)?;
        fixture
            .sql("UPDATE deployment_runtime SET fencing_epoch = 2")
            .await?;

        cleanup.sweep_leftovers().await;

        assert!(root.exists() && unknown.exists());
        assert_eq!(recorded(&fixture, RUN).await?, Value::Null);

        fixture
            .sql("UPDATE deployment_runtime SET fencing_epoch = 1")
            .await?;
        cleanup.sweep_leftovers().await;
        assert!(!root.exists() && !unknown.exists());
        Ok(())
    })
}

/// Row 16. A run that is resumed under its old id after the listing keeps its root.
#[test]
fn a_run_resumed_after_the_listing_keeps_its_root() -> anyhow::Result<()> {
    run(async |fixture| {
        seed_runs(&fixture).await?;
        set_status(&fixture, RUN, "error").await?;
        set_status(&fixture, OTHER_RUN, "error").await?;
        let resumed = leftover(&fixture, RUN)?;
        let ended = leftover(&fixture, OTHER_RUN)?;
        let stale = StaleRoots {
            by_name: BTreeMap::from([
                (RUN.to_owned(), vec![resumed.clone()]),
                (OTHER_RUN.to_owned(), vec![ended.clone()]),
            ]),
            ..StaleRoots::default()
        };
        set_status(&fixture, RUN, "running").await?;

        cleanup(&fixture)?.reap_leftovers(stale).await;

        assert!(resumed.exists(), "the resumed run keeps its root");
        assert!(!ended.exists());
        Ok(())
    })
}

/// Row 15. The slot has one native step and one owner row, whose cut is inactive, so the
/// worker keeps the slot.
#[test]
fn the_slot_is_registered_and_stays_the_workers() -> anyhow::Result<()> {
    run(async |fixture| {
        let registry = RecoveryRegistry::default();
        register(&registry, Arc::new(slot(&cleanup(&fixture)?)?))
            .map_err(|refused| anyhow::anyhow!("refused: {refused:?}"))?;
        let steps = registry.freeze();
        assert_eq!(steps.len(), 1);
        assert_eq!(steps[0].family, FAMILY);
        assert!(matches!(steps[0].slot, RecoverySlot::SandboxReaping));
        assert!(matches!(steps[0].timing, StepTiming::OncePerProcess));

        let key = OwnerKey::Recovery(RecoverySlot::SandboxReaping);
        let rows: Vec<_> = OWNER_TABLE
            .iter()
            .filter(|row| row.keys.contains(&key))
            .collect();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].family, FAMILY);
        assert!(!(rows[0].cut)(&FamilyContext::unconfigured()));
        Ok(())
    })
}
