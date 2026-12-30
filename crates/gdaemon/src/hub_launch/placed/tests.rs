use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use chrono::DateTime;
use gobby_agents::spawn_execute::{
    LaunchOutcome as Settled, PaneSettlement, PlacedLaunch as LaunchFacts, settle_placed_launch,
};
use gobby_agents::spawn_occupancy::SpawnOccupancy;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_terminals::leases::Registry;
use gobby_terminals::repository::{self, Backend, Ownership, State};
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{GuardMode, check_test_hub, database_url_for_tests};
use serde_json::json;
use uuid::Uuid;

use super::*;
use crate::hub_launch::HubLaunchReply;

const USER: Uuid = Uuid::from_u128(11);
const MACHINE: Uuid = Uuid::from_u128(12);
const PROJECT: Uuid = Uuid::from_u128(13);
const WORKSPACE: Uuid = Uuid::from_u128(14);
const TAB: Uuid = Uuid::from_u128(15);
const ATTEMPT: PlacementAttempt = PlacementAttempt {
    pane_id: Uuid::from_u128(16),
    terminal_id: Uuid::from_u128(17),
    attempt_id: Uuid::from_u128(18),
};
const SPAWN_TIMEOUT: Option<Duration> = Some(Duration::from_secs(30));

struct Fixture {
    _db: RunDatabase,
    pool: Pool,
    owner: SpawnOccupancy,
    locks: Registry,
}

impl Fixture {
    async fn new() -> Result<Self> {
        let url = database_url_for_tests()?;
        let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
        anyhow::ensure!(
            guard.mode == GuardMode::TestHub,
            "requires an isolated test database"
        );
        let db = tokio::task::spawn_blocking(move || {
            let identity = schema_identity();
            start_migrated_run_database(
                &guard,
                identity.runner_protocol_version,
                &identity.root_hash,
                |url| {
                    let mut client = connect_readwrite_without_grant(url)?;
                    SchemaRunner::new(&mut client, "public")?.apply()?;
                    Ok(())
                },
            )
        })
        .await??;
        let pool = Pool::build(
            db.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-placed-launch-test".into(),
                acquire_timeout: Duration::from_secs(2),
            },
        )?;
        pool.get()
            .await?
            .batch_execute(&format!(
                "INSERT INTO users (id, email, name, password_hash)
                     VALUES ('{USER}', 'placed@example.test', 'Fixture', 'fixture');
                 INSERT INTO machines (id, hostname, owner_user_id)
                     VALUES ('{MACHINE}', 'placed', '{USER}');
                 INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'Placed');
                 INSERT INTO workspaces (id, machine_id, ref, name)
                     VALUES ('{WORKSPACE}', '{MACHINE}', 1, 'Fixture');
                 INSERT INTO workspace_tabs (id, workspace_id, ref, project_id, position, layout)
                     VALUES ('{TAB}', '{WORKSPACE}', 1, '{PROJECT}', 0,
                             '{{\"kind\":\"pane\",\"pane_id\":\"{}\"}}');",
                ATTEMPT.pane_id,
            ))
            .await?;
        let owner = SpawnOccupancy::default();
        owner.initialize(&[])?;
        let (locks, _events) = Registry::new(1);
        Ok(Self {
            _db: db,
            pool,
            owner,
            locks,
        })
    }

    /// A lifecycle whose own budget would expire at once: only the capped spawn wait lets
    /// a dispatch finish.
    fn lifecycle(&self) -> PlacementLifecycle<'_> {
        PlacementLifecycle {
            pool: &self.pool,
            locks: &self.locks,
            owner: &self.owner,
            machine_id: MACHINE,
            project_id: PROJECT,
            spawn_budget: Duration::ZERO,
        }
    }

    async fn run(
        &self,
        spawn_timeout: Option<Duration>,
        launch: impl AsyncFnOnce(&Terminal) -> LaunchOutcome,
    ) -> Result<PlacedLaunch> {
        placed_launch(
            self.lifecycle(),
            spawn_timeout,
            ATTEMPT,
            &pending(),
            insert_pane,
            launch,
        )
        .await
    }

    async fn row(&self) -> Result<Terminal> {
        self.pool
            .transaction(None, async |tx| {
                repository::get(tx, ATTEMPT.terminal_id)
                    .await?
                    .context("durable terminal attempt missing")
            })
            .await
    }

    async fn record(&self, sql: &str) {
        self.pool
            .get()
            .await
            .expect("get fixture connection")
            .execute(sql, &[&ATTEMPT.terminal_id])
            .await
            .expect("record fixture worker outcome");
    }

    /// What the worker writes when the launched shell is live.
    async fn mark_live(&self) {
        self.record(
            "UPDATE terminals SET state='live',
             locator='{\"host_terminal_id\":\"fixture-slot\"}',
             locator_key='native:fixture-host:fixture-slot',host_epoch='fixture-host'
             WHERE id=$1",
        )
        .await;
    }

    /// Another attempt took the row over before this attempt settled.
    async fn supersede_attempt(&self) {
        self.record("UPDATE terminals SET attempt_generation=attempt_generation+1 WHERE id=$1")
            .await;
    }

    fn claims_held(&self) -> Result<bool> {
        let pane = self
            .owner
            .workspace_spawns_in_flight(&[ATTEMPT.pane_id])?
            .contains(&ATTEMPT.pane_id);
        let terminal = self
            .owner
            .terminal_spawns_in_doubt(&[ATTEMPT.terminal_id])?
            .contains(&ATTEMPT.terminal_id);
        assert_eq!(pane, terminal, "pane and terminal claims move together");
        Ok(pane)
    }
}

fn pending() -> Terminal {
    let now = DateTime::from_timestamp(1_795_000_000, 0).unwrap();
    Terminal {
        id: ATTEMPT.terminal_id,
        backend: Backend::Native,
        ownership: Ownership::Gobby,
        state: State::Pending,
        spawn_key: Some(ATTEMPT.terminal_id.to_string()),
        machine_id: MACHINE,
        project_id: PROJECT,
        session_id: None,
        agent_run_id: None,
        locator: None,
        locator_key: None,
        title: None,
        host_epoch: None,
        rows: None,
        cols: None,
        attempt_generation: 1,
        attempt_started_at: now,
        process: None,
        unresolved_writes: json!({}),
        automatic_write_quarantined_at: None,
        automatic_write_quarantine_action_key: None,
        created_at: now,
        updated_at: now,
        liveness_at: None,
    }
}

async fn insert_pane(tx: &Transaction<'_>) -> Result<()> {
    tx.execute(
        "INSERT INTO workspace_panes (id,tab_id,ref,owns_terminal)
         VALUES ($1,$2,1,true)",
        &[&ATTEMPT.pane_id, &TAB],
    )
    .await?;
    Ok(())
}

fn reply(success: bool, error: Option<&str>) -> LaunchOutcome {
    LaunchOutcome::HubReply(Box::new(HubLaunchReply {
        success,
        run_id: "fixture-run".to_owned(),
        child_session_id: Some("fixture-session".to_owned()),
        status: if success { "running" } else { "failed" }.to_owned(),
        pid: None,
        backend: Some("native".to_owned()),
        error: error.map(str::to_owned),
        error_detail: None,
        message: None,
        codex_session_id: None,
        terminal_id: Some(ATTEMPT.terminal_id.to_string()),
        locator: None,
        retryable_infrastructure: false,
        prior_attempt: None,
    }))
}

/// The lifecycle's pane outcome matches the settlement decision for the same launch.
fn agrees(placement: &SpawnPlacement, outcome: Settled) -> bool {
    let decided = settle_placed_launch(&LaunchFacts {
        outcome,
        bound_terminal: None,
        bind_error: None,
    })
    .pane;
    matches!(
        (placement, decided),
        (SpawnPlacement::Bound, PaneSettlement::Settle)
            | (
                SpawnPlacement::RolledBack(_),
                PaneSettlement::Release { .. }
            )
            | (SpawnPlacement::Retained, PaneSettlement::Hold)
    )
}

#[tokio::test]
async fn launched_reply_binds_without_compensation() -> Result<()> {
    let fixture = Fixture::new().await?;
    let result = fixture
        .run(SPAWN_TIMEOUT, async |_| {
            fixture.mark_live().await;
            reply(true, None)
        })
        .await?;
    assert!(
        matches!(result.placement, SpawnPlacement::Bound),
        "live launch binds"
    );
    assert!(agrees(&result.placement, Settled::Launched));
    assert!(!result.compensate_attempt);
    assert_eq!(result.placement_error, None);
    assert_eq!(result.error, None);
    assert!(!fixture.claims_held()?);
    assert_eq!(fixture.row().await?.state, State::Live);
    Ok(())
}

#[tokio::test]
async fn failed_reply_exits_the_attempt_and_compensates_with_the_worker_error() -> Result<()> {
    let fixture = Fixture::new().await?;
    let result = fixture
        .run(SPAWN_TIMEOUT, async |_| {
            reply(false, Some("fixture failure"))
        })
        .await?;
    assert!(
        matches!(result.placement, SpawnPlacement::RolledBack(_)),
        "failed launch rolls back"
    );
    assert!(agrees(&result.placement, Settled::Failed));
    assert!(result.compensate_attempt);
    assert_eq!(result.placement_error, None);
    assert_eq!(result.error.as_deref(), Some("fixture failure"));
    assert!(!fixture.claims_held()?);
    assert_eq!(fixture.row().await?.state, State::Exited);
    Ok(())
}

#[tokio::test]
async fn undispatched_launch_exits_the_attempt_and_compensates() -> Result<()> {
    let fixture = Fixture::new().await?;
    let result = fixture
        .run(SPAWN_TIMEOUT, async |_| LaunchOutcome::NotDispatched)
        .await?;
    assert!(
        matches!(result.placement, SpawnPlacement::RolledBack(_)),
        "undispatched launch rolls back"
    );
    assert!(agrees(&result.placement, Settled::NotDispatched));
    assert!(result.compensate_attempt);
    assert_eq!(result.placement_error, None);
    assert_eq!(result.error, None);
    assert!(!fixture.claims_held()?);
    assert_eq!(fixture.row().await?.state, State::Exited);
    Ok(())
}

/// The settled launch and its fixture, read for claims and the durable row after the
/// placement is checked.
async fn observe(outcome: LaunchOutcome, superseded: bool) -> Result<(PlacedLaunch, Fixture)> {
    let fixture = Fixture::new().await?;
    let result = fixture
        .run(SPAWN_TIMEOUT, async |_| {
            if superseded {
                fixture.supersede_attempt().await;
            }
            outcome
        })
        .await?;
    Ok((result, fixture))
}

#[tokio::test]
async fn launch_in_doubt_holds_without_compensation() -> Result<()> {
    let (result, fixture) = observe(LaunchOutcome::InDoubt, false).await?;
    assert!(
        matches!(result.placement, SpawnPlacement::Retained),
        "a launch in doubt holds the pane"
    );
    assert!(agrees(&result.placement, Settled::InDoubt));
    assert!(!result.compensate_attempt);
    assert_eq!((result.placement_error, result.error), (None, None));
    let (held, row) = (fixture.claims_held()?, fixture.row().await?);
    assert!(held);
    assert_eq!(row.state, State::Pending);
    Ok(())
}

#[tokio::test]
async fn node_acceptance_holds_without_compensation() -> Result<()> {
    let (result, fixture) = observe(LaunchOutcome::NodeAccepted(None), false).await?;
    assert!(
        matches!(result.placement, SpawnPlacement::Retained),
        "an accepted remote launch holds the pane"
    );
    assert!(agrees(&result.placement, Settled::InDoubt));
    assert!(!result.compensate_attempt);
    assert_eq!((result.placement_error, result.error), (None, None));
    let (held, row) = (fixture.claims_held()?, fixture.row().await?);
    assert!(held);
    assert_eq!(row.state, State::Pending);
    Ok(())
}

#[tokio::test]
async fn undispatched_launch_of_a_superseded_attempt_changes_nothing() -> Result<()> {
    let (result, fixture) = observe(LaunchOutcome::NotDispatched, true).await?;
    assert!(
        matches!(result.placement, SpawnPlacement::Retained),
        "a superseded attempt changes nothing"
    );
    assert!(!result.compensate_attempt);
    assert_eq!((result.placement_error, result.error), (None, None));
    let (held, row) = (fixture.claims_held()?, fixture.row().await?);
    assert!(held);
    assert_eq!((row.state, row.attempt_generation), (State::Pending, 2));
    Ok(())
}

#[tokio::test]
async fn failed_reply_for_a_superseded_attempt_changes_nothing() -> Result<()> {
    let (result, fixture) = observe(reply(false, Some("fixture failure")), true).await?;
    assert!(
        matches!(result.placement, SpawnPlacement::Retained),
        "a superseded attempt changes nothing"
    );
    assert!(!result.compensate_attempt);
    assert_eq!(result.placement_error, None);
    assert_eq!(result.error.as_deref(), Some("fixture failure"));
    let (held, row) = (fixture.claims_held()?, fixture.row().await?);
    assert!(held);
    assert_eq!((row.state, row.attempt_generation), (State::Pending, 2));
    Ok(())
}

#[tokio::test]
async fn spawn_timeout_caps_the_dispatch_wait() -> Result<()> {
    let fixture = Fixture::new().await?;
    let started = Instant::now();
    let result = fixture
        .run(Some(Duration::from_millis(50)), async |_| {
            std::future::pending::<LaunchOutcome>().await
        })
        .await?;
    assert!(
        matches!(result.placement, SpawnPlacement::Retained),
        "an unanswered dispatch holds the pane"
    );
    assert!(started.elapsed() < Duration::from_secs(4));
    assert!(!result.compensate_attempt);
    assert_eq!(result.placement_error, None);
    assert_eq!(result.error, None);
    assert!(fixture.claims_held()?);
    assert_eq!(fixture.row().await?.state, State::Pending);
    Ok(())
}
