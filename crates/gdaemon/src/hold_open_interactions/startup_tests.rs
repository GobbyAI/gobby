//! Hub rows for the web-chat start: the one startup expiry, run through the R3 pre-spawn slot
//! `pending_interaction_expire`, and what it publishes (#27031, pair 5318/5319).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context as _, Result};
use gobby_core::bootstrap::{RouteBackend, RunMode};
use gobby_core::family::FamilyContext;
use gobby_core::family::lifecycle::{ActivationEntry, HookError};
use gobby_core::recovery_step::{
    NativeRecoveryStep, Reached, RecoveryProgress, RecoveryRegistry, RecoverySlot, Registration,
    StepInput, StepOutput,
};
use gobby_core::route_family::BoxFut;
use gobby_core::startup_step::StepOutcome;
use uuid::Uuid;

use super::db_tests::{Fixture, SESSION};
use super::startup::{FAMILY, WebChatStart, register};
use super::tests::{Bindings, Connections, Op, RecordingTurns, TurnCall};
use crate::front_door::FrontDoorState;
use crate::lifecycle::backend::SupervisorExit;
use crate::lifecycle::ownership::{OWNER_TABLE, OwnerKey, OwnerRow, OwnerSnapshot};
use crate::lifecycle::recovery::RECOVERY_ORDER;
use crate::lifecycle::recovery::driver::{RecoveryDriver, RecoveryRow};

const SLOT: RecoverySlot = RecoverySlot::PendingInteractionExpire;
const PENDING: (&str, Option<&str>, Option<serde_json::Value>, bool) =
    ("pending", None, None, false);

/// The startup row: records each readiness call the driver makes, in order.
#[derive(Default)]
struct Calls(Mutex<Vec<String>>);

impl Calls {
    fn seen(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn push(&self, call: String) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(call);
    }
}

impl RecoveryRow for Calls {
    fn pending(&self) {
        self.push("pending".into());
    }
    fn ready(&self) {
        self.push("ready".into());
    }
    fn record(&self, name: &'static str, outcome: StepOutcome) {
        self.push(format!("record {name} {outcome:?}"));
    }
}

/// The pre-spawn half of the recovery order over `native`, with the compiled order.
struct Harness {
    driver: RecoveryDriver,
    progress: RecoveryProgress,
    row: Calls,
}

impl Harness {
    fn new(native: Vec<Registration>) -> Self {
        let progress = RecoveryProgress::new();
        let driver = RecoveryDriver::new(
            RECOVERY_ORDER,
            native,
            Vec::new(),
            FamilyContext::unconfigured(),
            progress.clone(),
            RunMode::Hub,
            0,
        );
        Self {
            driver,
            progress,
            row: Calls::default(),
        }
    }

    /// One worker attempt's pre-spawn pass: an ordinary slot failure never stops the start.
    async fn attempt(&self) -> Result<Reached> {
        self.driver.begin_round(&self.row);
        self.driver
            .run_pre_spawn()
            .await
            .map_err(|failure| anyhow::anyhow!("fatal pre-spawn failure: {}", failure.message))?;
        let reached = self.progress.current();
        self.driver.note_spawned();
        Ok(reached)
    }

    fn end_lifetime(&self, exit: SupervisorExit) {
        self.driver.after_lifetime(&Ok(exit), &self.row);
    }
}

fn start(db: &Fixture, turns: &Arc<RecordingTurns>) -> Arc<WebChatStart> {
    WebChatStart::new(
        Arc::clone(&db.pool),
        Connections::new(false),
        Some(Bindings::new()),
        turns.clone(),
        None,
    )
}

/// The frozen registrations `register` leaves.
fn registered(start: &Arc<WebChatStart>) -> Result<Vec<Registration>> {
    let registry = RecoveryRegistry::default();
    register(&registry, Arc::clone(start))
        .map_err(|refused| anyhow::anyhow!("registration refused: {refused:?}"))?;
    Ok(registry.freeze())
}

fn resolves(turns: &RecordingTurns, id: Uuid) -> usize {
    let token = id.to_string();
    turns
        .calls()
        .iter()
        .filter(|call| matches!(call, TurnCall::Resolve { .. }) && call.token() == token)
        .count()
}

async fn assert_pending(db: &Fixture, id: Uuid) -> Result<()> {
    let (status, decision, response, resolved) = db.row(id).await?;
    assert_eq!(
        (status.as_str(), decision.as_deref(), response, resolved),
        PENDING,
        "the row stays pending"
    );
    Ok(())
}

async fn assert_expired(db: &Fixture, id: Uuid) -> Result<()> {
    assert_eq!(
        db.row(id).await?,
        ("expired".into(), Some("timeout".into()), None, true),
        "the row is expired"
    );
    Ok(())
}

/// Moves the table away so the expiry fails, and back.
async fn hide_table(db: &Fixture, hidden: bool) -> Result<()> {
    let sql = if hidden {
        "ALTER TABLE pending_interactions RENAME TO pending_interactions_hidden"
    } else {
        "ALTER TABLE pending_interactions_hidden RENAME TO pending_interactions"
    };
    db.admin.batch_execute(sql).await?;
    Ok(())
}

/// Row 1: the first run expires each row an earlier process left pending, once.
#[tokio::test]
async fn serial_db_first_run_expires_each_pending_row_once() -> Result<()> {
    let db = Fixture::new().await?;
    let first = db.create(SESSION, "tool", 300).await?;
    let second = db.create(SESSION, "question", 300).await?;
    let turns = RecordingTurns::new();
    let start = start(&db, &turns);
    let started = start
        .run()
        .await?
        .context("a configured start builds the binding")?;
    let mut expired: Vec<Uuid> = started.expired.iter().map(|row| row.id).collect();
    expired.sort();
    let mut wanted = vec![first, second];
    wanted.sort();
    assert_eq!(expired, wanted);
    assert_expired(&db, first).await?;
    assert_expired(&db, second).await?;
    assert_eq!(resolves(&turns, first), 1);
    assert_eq!(resolves(&turns, second), 1);
    Ok(())
}

/// Row 2: a later run returns the first run's binding and touches no row.
#[tokio::test]
async fn serial_db_second_run_touches_no_row() -> Result<()> {
    let db = Fixture::new().await?;
    let turns = RecordingTurns::new();
    let start = start(&db, &turns);
    let first = Arc::clone(
        &start
            .run()
            .await?
            .context("the first run builds the binding")?
            .store,
    );
    let live = db.create(SESSION, "tool", 300).await?;
    let again = start
        .run()
        .await?
        .context("a later run answers the same binding")?;
    assert!(Arc::ptr_eq(&first, &again.store), "one store per process");
    assert_pending(&db, live).await?;
    assert_eq!(resolves(&turns, live), 0);
    Ok(())
}

/// Row 3, #26936(b) item 13: nothing is bound while the expiry is in flight. The expiry is held
/// on the turn reducer as it abandons the leftover row's wait; `bound()` stays `None` until it is
/// released, and once bound the expiry is done.
#[tokio::test]
async fn serial_db_bound_is_none_until_expiry_completes() -> Result<()> {
    let db = Fixture::new().await?;
    let leftover = db.create(SESSION, "tool", 300).await?;
    let turns = RecordingTurns::new();
    let start = start(&db, &turns);
    assert!(
        start.bound().is_none(),
        "nothing is bound before the start runs"
    );
    let pause = turns.pause(Op::Resolve);
    let running = {
        let start = Arc::clone(&start);
        tokio::spawn(async move { start.run().await.map(|started| started.is_some()) })
    };
    tokio::time::timeout(Duration::from_secs(5), pause.arrived.notified())
        .await
        .context("the start's expiry reaches the turn reducer before it completes")?;
    assert!(
        start.bound().is_none(),
        "nothing is bound while the expiry is in flight"
    );
    pause.release.notify_one();
    let built = running.await.context("the start task joins")??;
    assert!(built, "a released start builds the binding");
    let bound = start.bound().context("a completed start is bound")?;
    assert_eq!(
        bound.expired.iter().map(|row| row.id).collect::<Vec<_>>(),
        vec![leftover]
    );
    assert_expired(&db, leftover).await?;
    Ok(())
}

/// Row 4: concurrent runs share one start: one store, one expiry.
#[tokio::test]
async fn serial_db_concurrent_runs_expire_once() -> Result<()> {
    let db = Fixture::new().await?;
    let leftover = db.create(SESSION, "tool", 300).await?;
    let turns = RecordingTurns::new();
    let start = start(&db, &turns);
    let (left, right) = tokio::join!(start.run(), start.run());
    let left = left?.context("one run builds the binding")?;
    let right = right?.context("the other answers the same binding")?;
    assert!(
        Arc::ptr_eq(&left.store, &right.store),
        "one store per process"
    );
    assert_eq!(resolves(&turns, leftover), 1, "one expiry");
    Ok(())
}

/// Row 5: the R3 pre-spawn slot runs the start; a respawn expires nothing more.
#[tokio::test]
async fn serial_db_pre_spawn_slot_runs_native_start_once_across_respawn() -> Result<()> {
    let db = Fixture::new().await?;
    let leftover = db.create(SESSION, "tool", 300).await?;
    let turns = RecordingTurns::new();
    let start = start(&db, &turns);
    let harness = Harness::new(registered(&start)?);
    let first = harness.attempt().await?;
    assert!(first.succeeded.contains(&SLOT), "{first:?}");
    assert_expired(&db, leftover).await?;
    let live = db.create(SESSION, "tool", 300).await?;
    let respawn = harness.attempt().await?;
    assert!(respawn.succeeded.contains(&SLOT), "{respawn:?}");
    assert_pending(&db, live).await?;
    Ok(())
}

/// Row 6, N-27031-1: a failed expiry fails the slot, is no fatal start failure, keeps readiness
/// closed and publishes nothing. Every later slot still runs with the failure carried:
/// `lifecycle/recovery/tests.rs::run_order_carries_this_attempts_pre_spawn_failures` seeds this
/// same failed slot and proves it.
#[tokio::test]
async fn serial_db_failed_expiry_records_slot_failed_and_publishes_nothing() -> Result<()> {
    let db = Fixture::new().await?;
    let turns = RecordingTurns::new();
    let start = start(&db, &turns);
    let harness = Harness::new(registered(&start)?);
    hide_table(&db, true).await?;
    // `attempt` turns an `Err(StartFailure)` from the pre-spawn pass into an error.
    let reached = harness.attempt().await;
    hide_table(&db, false).await?;
    let reached = reached.context("a failed expiry is no fatal start failure")?;
    assert!(reached.failed.contains(&SLOT), "{reached:?}");
    assert!(!reached.succeeded.contains(&SLOT), "{reached:?}");
    assert!(!reached.complete, "readiness stays closed: {reached:?}");
    let calls = harness.row.seen();
    assert!(calls.contains(&"pending".to_owned()), "{calls:?}");
    assert!(!calls.contains(&"ready".to_owned()), "{calls:?}");
    assert!(
        start.bound().is_none(),
        "a failed expiry publishes no store"
    );
    Ok(())
}

/// Row 7: a failed attempt is not kept; the next spawn retries and binds.
#[tokio::test]
async fn serial_db_failed_expiry_retries_on_next_spawn_and_binds() -> Result<()> {
    let db = Fixture::new().await?;
    let leftover = db.create(SESSION, "tool", 300).await?;
    let turns = RecordingTurns::new();
    let start = start(&db, &turns);
    let harness = Harness::new(registered(&start)?);
    hide_table(&db, true).await?;
    let failed = harness.attempt().await?;
    hide_table(&db, false).await?;
    assert!(failed.failed.contains(&SLOT), "{failed:?}");
    assert_pending(&db, leftover).await?;
    let retried = harness.attempt().await?;
    assert!(retried.succeeded.contains(&SLOT), "{retried:?}");
    assert_expired(&db, leftover).await?;
    assert!(start.bound().is_some(), "the retry binds");
    Ok(())
}

/// Row 8: an expiry with no row to expire is a success, distinct from a failure.
#[tokio::test]
async fn serial_db_zero_row_expiry_binds_and_succeeds() -> Result<()> {
    let db = Fixture::new().await?;
    let turns = RecordingTurns::new();
    let start = start(&db, &turns);
    let harness = Harness::new(registered(&start)?);
    let reached = harness.attempt().await?;
    assert!(reached.succeeded.contains(&SLOT), "{reached:?}");
    let bound = start.bound().context("a zero-row expiry binds")?;
    assert!(bound.expired.is_empty());
    Ok(())
}

/// Row 9: without a conversation lookup the slot succeeds, nothing is bound and no row is
/// touched. The success confers no interaction readiness: consumers require `bound()`.
#[tokio::test]
async fn serial_db_unconfigured_startup_binds_nothing_and_slot_succeeds() -> Result<()> {
    let db = Fixture::new().await?;
    let live = db.create(SESSION, "tool", 300).await?;
    let turns = RecordingTurns::new();
    let start = WebChatStart::new(
        Arc::clone(&db.pool),
        Connections::new(false),
        None,
        turns.clone(),
        None,
    );
    let harness = Harness::new(registered(&start)?);
    let reached = harness.attempt().await?;
    assert!(reached.succeeded.contains(&SLOT), "{reached:?}");
    assert!(
        start.bound().is_none(),
        "an unconfigured start binds nothing"
    );
    assert_pending(&db, live).await?;
    assert_eq!(turns.calls(), Vec::new());
    Ok(())
}

/// Counts entries into the registered step and delegates to it.
struct Counting {
    inner: Arc<dyn NativeRecoveryStep>,
    calls: Arc<AtomicUsize>,
}

impl NativeRecoveryStep for Counting {
    fn run<'a>(
        &'a self,
        ctx: &'a FamilyContext,
        input: StepInput<'a>,
    ) -> BoxFut<'a, Result<StepOutput, HookError>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.run(ctx, input)
    }
}

/// Row 15, D-27031-3: the driver forgets its once-per-process success at a standby, so the
/// next lease lifetime runs the step again; the process's start answers its first binding and
/// expires nothing.
#[tokio::test]
async fn serial_db_second_lease_lifetime_reruns_step_and_expires_nothing() -> Result<()> {
    let db = Fixture::new().await?;
    let leftover = db.create(SESSION, "tool", 300).await?;
    let turns = RecordingTurns::new();
    let start = start(&db, &turns);
    let registration = registered(&start)?
        .into_iter()
        .find(|entry| entry.slot == SLOT)
        .context("register installs the slot's step")?;
    assert_eq!(registration.family, FAMILY);
    let calls = Arc::new(AtomicUsize::new(0));
    let harness = Harness::new(vec![Registration {
        step: Arc::new(Counting {
            inner: registration.step.clone(),
            calls: Arc::clone(&calls),
        }),
        ..registration
    }]);
    let first = harness.attempt().await?;
    assert!(first.succeeded.contains(&SLOT), "{first:?}");
    assert_expired(&db, leftover).await?;
    let store = Arc::clone(&start.bound().context("the first lifetime binds")?.store);
    harness.end_lifetime(SupervisorExit::Standby);
    let live = db.create(SESSION, "tool", 300).await?;
    let second = harness.attempt().await?;
    assert!(second.succeeded.contains(&SLOT), "{second:?}");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "the step ran in both lifetimes"
    );
    assert_pending(&db, live).await?;
    let again = start
        .bound()
        .context("the second lifetime keeps the binding")?;
    assert!(Arc::ptr_eq(&store, &again.store), "one store per process");
    Ok(())
}

/// Row 16, D-27031-2: with the cohort's cut active and no registration the slot fails, nothing
/// is bound and no expiry runs.
#[tokio::test]
async fn serial_db_active_cut_without_registration_fails_slot_and_runs_no_expiry() -> Result<()> {
    let db = Fixture::new().await?;
    let leftover = db.create(SESSION, "tool", 300).await?;
    let turns = RecordingTurns::new();
    let start = start(&db, &turns);
    let production = OWNER_TABLE
        .iter()
        .find(|row| row.keys.contains(&OwnerKey::Recovery(SLOT)))
        .context("the owner table claims the pending interaction cohort")?;
    let active = OwnerRow {
        keys: production.keys,
        family: production.family,
        cut: |_| true,
    };
    let activation: [ActivationEntry<FrontDoorState>; 1] = [ActivationEntry {
        family: &gobby_chat::family::CHAT,
        backend: RouteBackend::Native,
    }];
    let owners = OwnerSnapshot::resolve(&[active], &activation, &FamilyContext::unconfigured())
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    let harness = Harness::new(Vec::new());
    harness.driver.install_owners(Arc::new(owners));
    let reached = harness.attempt().await?;
    assert!(reached.failed.contains(&SLOT), "{reached:?}");
    assert!(!reached.succeeded.contains(&SLOT), "{reached:?}");
    assert!(start.bound().is_none(), "nothing is bound");
    assert_pending(&db, leftover).await?;
    assert_eq!(resolves(&turns, leftover), 0, "no expiry ran");
    Ok(())
}
