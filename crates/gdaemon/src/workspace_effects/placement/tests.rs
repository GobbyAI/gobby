use std::cell::Cell;
use std::future::ready;
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::DateTime;
use gobby_agents::spawn_occupancy::{OccupancyError, SpawnClaim, SpawnResource};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::PoolSettings;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_terminals::repository::{self, Backend, Ownership, State};
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{GuardMode, check_test_hub, database_url_for_tests};
use serde_json::json;

use super::*;

#[path = "tests/coexistence.rs"]
mod coexistence;
#[path = "tests/layout_operations.rs"]
mod layout_operations;
#[cfg(unix)]
#[path = "tests/startup_restore.rs"]
mod startup_restore;
#[cfg(windows)]
#[path = "tests/startup_restore_windows.rs"]
mod startup_restore_windows;

const USER: Uuid = Uuid::from_u128(1);
const MACHINE: Uuid = Uuid::from_u128(2);
const PROJECT: Uuid = Uuid::from_u128(3);
const WORKSPACE: Uuid = Uuid::from_u128(4);
const TAB: Uuid = Uuid::from_u128(5);
const ATTEMPT: PlacementAttempt = PlacementAttempt {
    pane_id: Uuid::from_u128(6),
    terminal_id: Uuid::from_u128(7),
    attempt_id: Uuid::from_u128(8),
};

fn lifecycle<'a>(
    fixture: &'a Fixture,
    locks: &'a Registry,
    owner: &'a SpawnOccupancy,
) -> PlacementLifecycle<'a> {
    PlacementLifecycle {
        pool: &fixture.pool,
        locks,
        owner,
        machine_id: MACHINE,
        project_id: PROJECT,
        spawn_budget: Duration::from_secs(30),
    }
}

async fn seed_close(fixture: &Fixture, owns_terminal: bool) -> Result<Terminal> {
    let terminal = fixture.seed_attempt(State::Live).await?;
    fixture
        .pool
        .get()
        .await?
        .execute(
            "UPDATE workspace_panes SET terminal_id=$1, owns_terminal=$2 WHERE id=$3",
            &[&terminal.id, &owns_terminal, &ATTEMPT.pane_id],
        )
        .await?;
    Ok(terminal)
}

async fn close_fixture_tab(pool: &Pool) -> Result<storage::PlacementRemoval> {
    pool.transaction(None, async |tx| {
        let pane = tx
            .query_one(
                "DELETE FROM workspace_panes AS p WHERE id=$1 RETURNING to_jsonb(p)::text",
                &[&ATTEMPT.pane_id],
            )
            .await?;
        let tab = tx
            .query_one(
                "DELETE FROM workspace_tabs AS t WHERE id=$1 RETURNING to_jsonb(t)::text",
                &[&TAB],
            )
            .await?;
        Ok(storage::PlacementRemoval {
            workspace_id: WORKSPACE,
            change: json!({
                "removed_tabs": [serde_json::from_str::<serde_json::Value>(tab.try_get(0)?)?],
                "removed_panes": [serde_json::from_str::<serde_json::Value>(pane.try_get(0)?)?],
            }),
        })
    })
    .await
}

#[tokio::test]
async fn close_refuses_foreign_owned_target_before_layout_or_host_io() -> Result<()> {
    let fixture = Fixture::new().await?;
    let owner = ready_owner()?;
    let (locks, _events) = Registry::new(1);
    let terminal = seed_close(&fixture, true).await?;
    let foreign_scope = PlacementLifecycle {
        project_id: Uuid::from_u128(35),
        ..lifecycle(&fixture, &locks, &owner)
    };
    let result = foreign_scope
        .close(
            &[CloseTarget {
                terminal: &terminal,
                owns_terminal: true,
            }],
            async || panic!("foreign owned target must not commit a close"),
            async |_| panic!("foreign owned target must not publish"),
            async |_| panic!("foreign owned target must not dispatch a kill"),
        )
        .await;
    assert!(result.is_err(), "foreign owned target must be refused");
    assert_eq!(
        pane_binding(&fixture.pool).await?,
        Some((Some(terminal.id), true))
    );
    assert_eq!(read_attempt(&fixture.pool).await?, terminal);
    Ok(())
}

#[tokio::test]
async fn close_commits_layout_then_publishes_the_delta_before_kill() -> Result<()> {
    let fixture = Fixture::new().await?;
    let owner = ready_owner()?;
    let (locks, _events) = Registry::new(1);
    let terminal = seed_close(&fixture, true).await?;
    let reader = Fixture::connect(&fixture.db)?;
    let published = Cell::new(false);
    let killed = Cell::new(false);
    let result = lifecycle(&fixture, &locks, &owner)
        .close(
            &[CloseTarget {
                terminal: &terminal,
                owns_terminal: true,
            }],
            async || close_fixture_tab(&fixture.pool).await,
            async |change| {
                assert_eq!(pane_binding(&reader).await?, None);
                assert_eq!(change.workspace_id, WORKSPACE);
                assert_eq!(change.change["removed_tabs"][0]["id"], json!(TAB));
                assert_eq!(
                    change.change["removed_panes"][0]["id"],
                    json!(ATTEMPT.pane_id)
                );
                assert!(!published.replace(true));
                Ok(())
            },
            async |current| {
                assert!(published.get(), "publish must precede host kill");
                assert_eq!(current, &terminal);
                assert!(!killed.replace(true));
                Ok(())
            },
        )
        .await?;
    assert!(
        published.get() && killed.get(),
        "close must publish and kill the owned terminal"
    );
    assert_eq!(
        result.change["removed_panes"][0]["id"],
        json!(ATTEMPT.pane_id)
    );
    assert_eq!(read_attempt(&reader).await?.state, State::Exited);

    let rebound = Fixture::new().await?;
    let terminal = seed_close(&rebound, true).await?;
    let replacement_pane = Uuid::from_u128(36);
    lifecycle(&rebound, &locks, &owner)
        .close(
            &[CloseTarget {
                terminal: &terminal,
                owns_terminal: true,
            }],
            async || close_fixture_tab(&rebound.pool).await,
            async |_| {
                let layout = json!({"kind": "pane", "pane_id": replacement_pane}).to_string();
                rebound
                    .pool
                    .transaction(None, async |tx| {
                        tx.execute(
                    "INSERT INTO workspace_tabs (id,workspace_id,ref,project_id,position,layout)
                     VALUES ($1,$2,1,$3,0,$4::text::jsonb)",
                    &[&TAB, &WORKSPACE, &PROJECT, &layout],
                ).await?;
                        tx.execute(
                            "INSERT INTO workspace_panes (id,tab_id,ref,terminal_id,owns_terminal)
                     VALUES ($1,$2,1,$3,false)",
                            &[&replacement_pane, &TAB, &terminal.id],
                        )
                        .await?;
                        Ok(())
                    })
                    .await
            },
            async |_| panic!("a terminal adopted after the close commit must stay live"),
        )
        .await?;
    assert_eq!(read_attempt(&rebound.pool).await?, terminal);
    Ok(())
}

#[tokio::test]
async fn close_releases_an_adopted_terminal_without_killing_it() -> Result<()> {
    let owner = ready_owner()?;
    let (locks, _events) = Registry::new(1);
    // The committed removal also protects a pane whose preview was stale.
    for captured_ownership in [false, true] {
        let fixture = Fixture::new().await?;
        let terminal = seed_close(&fixture, false).await?;
        let result = lifecycle(&fixture, &locks, &owner)
            .close(
                &[CloseTarget {
                    terminal: &terminal,
                    owns_terminal: captured_ownership,
                }],
                async || close_fixture_tab(&fixture.pool).await,
                async |_| Ok(()),
                async |_| panic!("a close must not kill an adopted terminal"),
            )
            .await?;
        assert_eq!(
            result.change["removed_panes"][0]["id"],
            json!(ATTEMPT.pane_id)
        );
        assert_eq!(pane_binding(&fixture.pool).await?, None);
        assert_eq!(read_attempt(&fixture.pool).await?, terminal);
    }
    Ok(())
}

#[tokio::test]
async fn close_returns_committed_change_and_leaves_failed_kill_retryable() -> Result<()> {
    let fixture = Fixture::new().await?;
    let owner = ready_owner()?;
    let (locks, _events) = Registry::new(1);
    let terminal = seed_close(&fixture, true).await?;
    let result = lifecycle(&fixture, &locks, &owner)
        .close(
            &[CloseTarget {
                terminal: &terminal,
                owns_terminal: true,
            }],
            async || close_fixture_tab(&fixture.pool).await,
            async |_| Ok(()),
            async |_| Err(Uncertain),
        )
        .await?;
    assert_eq!(
        result.change["removed_panes"][0]["id"],
        json!(ATTEMPT.pane_id)
    );
    assert_eq!(pane_binding(&fixture.pool).await?, None);
    let orphan = read_attempt(&fixture.pool).await?;
    assert_eq!(orphan.state, State::Orphaned);
    assert_eq!(orphan.spawn_key, terminal.spawn_key);
    assert_eq!(orphan.attempt_generation, terminal.attempt_generation);
    assert_eq!(orphan.attempt_started_at, terminal.attempt_started_at);
    let retried = kill_after_guard(&fixture.pool, &locks, &owner, &orphan, true, async |_| {
        Ok(())
    })
    .await?;
    assert_eq!(retried, KillOutcome::Killed);
    assert_eq!(read_attempt(&fixture.pool).await?.state, State::Exited);
    Ok(())
}

#[tokio::test]
async fn lifecycle_refuses_foreign_scope_before_dispatch_or_reservation() -> Result<()> {
    let fixture = Fixture::new().await?;
    let owner = ready_owner()?;
    let (locks, _events) = Registry::new(1);
    let lifecycle = lifecycle(&fixture, &locks, &owner);
    for terminal in [
        Terminal {
            machine_id: Uuid::from_u128(31),
            ..pending()
        },
        Terminal {
            project_id: Uuid::from_u128(32),
            ..pending()
        },
    ] {
        let result = lifecycle
            .spawn(
                ATTEMPT,
                &terminal,
                async |_| anyhow::bail!("foreign scope must not reserve a pane"),
                async |_| panic!("foreign scope must not dispatch host I/O"),
            )
            .await?;
        assert!(
            matches!(result, SpawnPlacement::Refused),
            "foreign scope must be refused"
        );
        assert_eq!(pane_binding(&fixture.pool).await?, None);
        assert_claim_state(&owner, false)?;
    }
    Ok(())
}

#[tokio::test]
async fn lifecycle_adopts_same_scope_live_unheld_terminal_without_owned_claims() -> Result<()> {
    let fixture = Fixture::new().await?;
    let owner = ready_owner()?;
    let (locks, _events) = Registry::new(1);
    let lifecycle = lifecycle(&fixture, &locks, &owner);
    let terminal = Terminal {
        state: State::Live,
        locator: Some(json!({"host_terminal_id": "fixture-slot"})),
        locator_key: Some("native:fixture-host:fixture-slot".to_owned()),
        host_epoch: Some("fixture-host".to_owned()),
        ..pending()
    };
    fixture
        .pool
        .transaction(None, async |tx| repository::insert(tx, &terminal).await)
        .await?;
    let hold = claim(SpawnResource::Terminal(terminal.id));
    owner.mark(hold)?;
    assert!(
        !lifecycle
            .adopt(ATTEMPT.pane_id, terminal.id, insert_pane)
            .await?
    );
    assert_eq!(pane_binding(&fixture.pool).await?, None);
    assert!(owner.settle(hold)?);
    assert!(
        lifecycle
            .adopt(ATTEMPT.pane_id, terminal.id, insert_pane)
            .await?,
        "same-scope live unheld terminal should be adopted"
    );
    let reader = Fixture::connect(&fixture.db)?;
    assert_eq!(
        pane_binding(&reader).await?,
        Some((Some(terminal.id), false))
    );
    assert_eq!(read_attempt(&reader).await?, terminal);
    assert_claim_state(&owner, false)?;
    assert!(
        !lifecycle
            .adopt(Uuid::from_u128(33), terminal.id, async |_| {
                anyhow::bail!("an already bound terminal must not reserve another pane")
            })
            .await?
    );
    Ok(())
}

async fn fixture_dispatch_outcome(pool: &Pool, terminal_id: Uuid, state: State) -> Terminal {
    let client = pool.get().await.expect("get fixture connection");
    client
        .execute(
            "UPDATE terminals SET state=$2, locator='{\"host_terminal_id\":\"fixture-slot\"}',
             locator_key='native:fixture-host:fixture-slot',host_epoch='fixture-host'
         WHERE id=$1",
            &[&terminal_id, &state.as_str()],
        )
        .await
        .expect("record fixture host outcome");
    read_attempt(pool).await.expect("read durable host outcome")
}

#[tokio::test]
async fn lifecycle_commits_reservation_before_dispatch_and_binds_before_releasing_claims()
-> Result<()> {
    let fixture = Fixture::new().await?;
    let owner = ready_owner()?;
    let (locks, _events) = Registry::new(1);
    let lifecycle = lifecycle(&fixture, &locks, &owner);
    let reader = Fixture::connect(&fixture.db)?;
    let result = lifecycle
        .spawn(ATTEMPT, &pending(), insert_pane, async |durable| {
            assert_eq!(
                read_attempt(&reader)
                    .await
                    .expect("read committed pending row"),
                *durable
            );
            assert_eq!(durable.state, State::Pending);
            assert!(
                durable
                    .spawn_key
                    .as_deref()
                    .is_some_and(|key| key.starts_with("workspace:"))
            );
            assert_eq!(
                pane_binding(&reader).await.expect("read committed pane"),
                Some((None, true))
            );
            assert!(
                owner
                    .holds_all(&claims(ATTEMPT))
                    .expect("read exact claims")
            );
            Ok(fixture_dispatch_outcome(&reader, durable.id, State::Live).await)
        })
        .await?;
    assert!(
        matches!(result, SpawnPlacement::Bound),
        "confirmed live shell should bind"
    );
    assert_eq!(
        pane_binding(&reader).await?,
        Some((Some(ATTEMPT.terminal_id), true))
    );
    assert_claim_state(&owner, false)?;
    Ok(())
}

#[tokio::test]
async fn lifecycle_rolls_back_proven_exit_and_retains_cancelled_dispatch_claims() -> Result<()> {
    let fixture = Fixture::new().await?;
    let owner = ready_owner()?;
    let (locks, _events) = Registry::new(1);
    let placement = lifecycle(&fixture, &locks, &owner);
    let reader = Fixture::connect(&fixture.db)?;
    let result = placement
        .spawn(ATTEMPT, &pending(), insert_pane, async |durable| {
            Ok(fixture_dispatch_outcome(&reader, durable.id, State::Exited).await)
        })
        .await?;
    let SpawnPlacement::RolledBack(removal) = result else {
        anyhow::bail!("a durable exit should return the committed rollback delta");
    };
    assert_eq!(removal.workspace_id, WORKSPACE);
    assert_eq!(
        removal.change["removed_panes"][0]["id"],
        json!(ATTEMPT.pane_id)
    );
    assert_eq!(pane_binding(&reader).await?, None);
    assert_claim_state(&owner, false)?;

    let unknown_fixture = Fixture::new().await?;
    let unknown_owner = ready_owner()?;
    let placement = lifecycle(&unknown_fixture, &locks, &unknown_owner);
    let result = placement
        .spawn(ATTEMPT, &pending(), insert_pane, async |_| Err(Uncertain))
        .await?;
    assert!(matches!(result, SpawnPlacement::Retained));
    assert_eq!(
        pane_binding(&unknown_fixture.pool).await?,
        Some((None, true))
    );
    assert_eq!(
        read_attempt(&unknown_fixture.pool).await?.state,
        State::Pending
    );
    assert!(unknown_owner.holds_all(&claims(ATTEMPT))?);

    let timed_out_fixture = Fixture::new().await?;
    let timed_out_owner = ready_owner()?;
    let placement = PlacementLifecycle {
        spawn_budget: Duration::from_millis(10),
        ..lifecycle(&timed_out_fixture, &locks, &timed_out_owner)
    };
    let dispatch_started = Cell::new(false);
    let result = placement
        .spawn(ATTEMPT, &pending(), insert_pane, async |_| {
            dispatch_started.set(true);
            std::future::pending().await
        })
        .await?;
    assert!(dispatch_started.get());
    assert!(matches!(result, SpawnPlacement::Retained));
    assert_eq!(
        pane_binding(&timed_out_fixture.pool).await?,
        Some((None, true))
    );
    assert_eq!(
        read_attempt(&timed_out_fixture.pool).await?.state,
        State::Pending
    );
    assert!(timed_out_owner.holds_all(&claims(ATTEMPT))?);

    let cancelled_fixture = Fixture::new().await?;
    let placement = lifecycle(&cancelled_fixture, &locks, &owner);
    let received = tokio::sync::Notify::new();
    let terminal = pending();
    {
        let run = placement.spawn(ATTEMPT, &terminal, insert_pane, async |_| {
            received.notify_one();
            std::future::pending().await
        });
        tokio::pin!(run);
        tokio::select! {
            () = received.notified() => {},
            _ = &mut run => panic!("dispatch completed without a host outcome"),
        }
    }
    assert_eq!(
        pane_binding(&cancelled_fixture.pool).await?,
        Some((None, true))
    );
    assert_eq!(
        read_attempt(&cancelled_fixture.pool).await?.state,
        State::Pending
    );
    assert!(owner.holds_all(&claims(ATTEMPT))?);
    Ok(())
}

struct Fixture {
    db: RunDatabase,
    pool: Pool,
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
        let pool = Self::connect(&db)?;
        pool.get()
            .await?
            .batch_execute(&format!(
                "INSERT INTO users (id, email, name, password_hash)
                     VALUES ('{USER}', 'placement@example.test', 'Fixture', 'fixture');
                 INSERT INTO machines (id, hostname, owner_user_id)
                     VALUES ('{MACHINE}', 'placement', '{USER}');
                 INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'Placement');
                 INSERT INTO workspaces (id, machine_id, ref, name)
                     VALUES ('{WORKSPACE}', '{MACHINE}', 1, 'Fixture');
                 INSERT INTO workspace_tabs (id, workspace_id, ref, project_id, position, layout)
                     VALUES ('{TAB}', '{WORKSPACE}', 1, '{PROJECT}', 0,
                             '{{\"kind\":\"pane\",\"pane_id\":\"{}\"}}');",
                ATTEMPT.pane_id,
            ))
            .await?;
        Ok(Self { db, pool })
    }

    fn connect(db: &RunDatabase) -> Result<Pool> {
        Ok(Pool::build(
            db.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-workspace-placement-test".into(),
                acquire_timeout: Duration::from_secs(2),
            },
        )?)
    }

    async fn seed_attempt(&self, state: State) -> Result<Terminal> {
        let mut row = pending();
        row.spawn_key = Some(format!(
            "workspace:{}:{}",
            ATTEMPT.pane_id, ATTEMPT.attempt_id
        ));
        row.state = state;
        if state == State::Live {
            row.locator = Some(json!({"host_terminal_id": "fixture-slot"}));
            row.locator_key = Some("native:fixture-host:fixture-slot".to_owned());
            row.host_epoch = Some("fixture-host".to_owned());
        }
        self.pool
            .transaction(None, async |tx| {
                repository::insert(tx, &row).await?;
                insert_pane(tx).await
            })
            .await?;
        Ok(row)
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

async fn read_attempt(pool: &Pool) -> Result<Terminal> {
    pool.transaction(None, async |tx| {
        repository::get(tx, ATTEMPT.terminal_id)
            .await?
            .context("durable terminal attempt missing")
    })
    .await
}

fn claim(resource: SpawnResource) -> SpawnClaim {
    SpawnClaim {
        resource,
        attempt_id: ATTEMPT.attempt_id,
    }
}

fn ready_owner() -> Result<SpawnOccupancy> {
    let owner = SpawnOccupancy::default();
    owner.initialize(&[])?;
    Ok(owner)
}

#[tokio::test]
async fn marks_both_resources_before_pane_insert_and_persists_key_before_dispatch() -> Result<()> {
    let fixture = Fixture::new().await?;
    let owner = ready_owner()?;
    let (locks, _events) = Registry::new(1);
    reserve(
        &fixture.pool,
        &locks,
        &owner,
        ATTEMPT,
        &pending(),
        async |tx| {
            assert_eq!(
                owner.workspace_spawns_in_flight(&[ATTEMPT.pane_id])?,
                [ATTEMPT.pane_id],
                "pane must be held before insert"
            );
            assert_eq!(
                owner.terminal_spawns_in_doubt(&[ATTEMPT.terminal_id])?,
                [ATTEMPT.terminal_id],
                "terminal must be held before insert"
            );
            insert_pane(tx).await
        },
    )
    .await?;
    let dispatch_reader = Fixture::connect(&fixture.db)?;
    let terminal = read_attempt(&dispatch_reader).await?;
    assert_eq!(terminal.state, State::Pending);
    assert_eq!(
        terminal.spawn_key,
        Some(format!(
            "workspace:{}:{}",
            ATTEMPT.pane_id, ATTEMPT.attempt_id
        )),
    );
    assert!(!release_settled(&fixture.pool, &locks, &owner, ATTEMPT).await?);
    Ok(())
}

#[tokio::test]
async fn fresh_owner_recovers_exact_attempt_then_settles_only_after_durable_bind() -> Result<()> {
    let fixture = Fixture::new().await?;
    fixture.seed_attempt(State::Live).await?;
    let restarted_pool = Fixture::connect(&fixture.db)?;
    let (locks, _events) = Registry::new(1);
    let owner = SpawnOccupancy::default();
    restore(&restarted_pool, MACHINE, &owner, async {
        assert_eq!(
            owner.terminal_spawns_in_doubt(&[ATTEMPT.terminal_id]),
            Err(OccupancyError::Unavailable),
            "owner is closed during predecessor fencing and reconciliation"
        );
        assert_eq!(
            read_attempt(&restarted_pool).await?.host_epoch.as_deref(),
            Some("fixture-host")
        );
        Ok(Vec::new())
    })
    .await?;
    assert_eq!(
        owner.workspace_spawns_in_flight(&[ATTEMPT.pane_id])?,
        [ATTEMPT.pane_id],
        "restart must restore the durable pane claim"
    );
    assert_eq!(
        owner.terminal_spawns_in_doubt(&[ATTEMPT.terminal_id])?,
        [ATTEMPT.terminal_id]
    );
    assert!(!release_settled(&restarted_pool, &locks, &owner, ATTEMPT).await?);
    fixture
        .pool
        .get()
        .await?
        .execute(
            "UPDATE workspace_panes SET terminal_id=$1 WHERE id=$2",
            &[&ATTEMPT.terminal_id, &ATTEMPT.pane_id],
        )
        .await?;
    let stale = PlacementAttempt {
        attempt_id: Uuid::from_u128(9),
        ..ATTEMPT
    };
    assert!(!release_settled(&restarted_pool, &locks, &owner, stale).await?);
    assert_eq!(
        owner.terminal_spawns_in_doubt(&[ATTEMPT.terminal_id])?,
        [ATTEMPT.terminal_id]
    );
    assert!(release_settled(&restarted_pool, &locks, &owner, ATTEMPT).await?);
    assert!(
        owner
            .workspace_spawns_in_flight(&[ATTEMPT.pane_id])?
            .is_empty()
    );
    assert!(
        owner
            .terminal_spawns_in_doubt(&[ATTEMPT.terminal_id])?
            .is_empty()
    );
    Ok(())
}

#[tokio::test]
async fn failed_host_reconciliation_keeps_owner_closed() -> Result<()> {
    let fixture = Fixture::new().await?;
    fixture.seed_attempt(State::Pending).await?;
    let owner = SpawnOccupancy::default();
    assert!(
        restore(&fixture.pool, MACHINE, &owner, async {
            anyhow::bail!("scripted host reconciliation failure")
        })
        .await
        .is_err()
    );
    assert_eq!(
        owner.workspace_spawns_in_flight(&[ATTEMPT.pane_id]),
        Err(OccupancyError::Unavailable)
    );
    assert_eq!(
        owner.terminal_spawns_in_doubt(&[ATTEMPT.terminal_id]),
        Err(OccupancyError::Unavailable)
    );
    Ok(())
}

#[tokio::test]
async fn unreadable_database_snapshot_keeps_owner_closed() -> Result<()> {
    let fixture = Fixture::new().await?;
    let url = fixture.db.url();
    let separator = if url.contains('?') { '&' } else { '?' };
    let missing_relation_pool = Pool::build(
        &format!("{url}{separator}options=-csearch_path%3Dpg_catalog"),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-workspace-recovery-unreadable-test".into(),
            acquire_timeout: Duration::from_secs(2),
        },
    )?;
    let owner = SpawnOccupancy::default();
    assert!(
        restore(
            &missing_relation_pool,
            MACHINE,
            &owner,
            ready(Ok(Vec::new()))
        )
        .await
        .is_err(),
        "an unreadable snapshot must refuse restoration"
    );
    assert_eq!(
        owner.workspace_spawns_in_flight(&[ATTEMPT.pane_id]),
        Err(OccupancyError::Unavailable)
    );
    Ok(())
}

async fn host_kill(calls: &Cell<usize>) -> Result<(), Uncertain> {
    calls.set(calls.get() + 1);
    Ok(())
}

#[tokio::test]
async fn hold_acquired_between_guard_and_kill_never_dispatches_host_io() -> Result<()> {
    let fixture = Fixture::new().await?;
    fixture.seed_attempt(State::Live).await?;
    let captured = read_attempt(&fixture.pool).await?;
    let owner = ready_owner()?;
    let (locks, _events) = Registry::new(1);
    let held_lock = locks.lock(captured.id).await;
    assert!(owner.terminal_spawns_in_doubt(&[captured.id])?.is_empty());
    let calls = Cell::new(0);
    let operation = kill_after_guard(&fixture.pool, &locks, &owner, &captured, true, async |_| {
        host_kill(&calls).await
    });
    tokio::pin!(operation);
    tokio::select! {
        biased;
        _ = &mut operation => panic!("kill finished before acquiring the terminal lock"),
        () = ready(()) => {},
    }
    owner.mark(claim(SpawnResource::Terminal(captured.id)))?;
    drop(held_lock);
    let outcome = operation.await?;
    assert_eq!(calls.get(), 0, "fresh hold must refuse host I/O");
    assert_eq!(outcome, KillOutcome::Retained);
    let retained = read_attempt(&fixture.pool).await?;
    assert_eq!(retained.state, State::Orphaned);
    assert_eq!(retained.attempt_generation, captured.attempt_generation);
    assert_eq!(retained.attempt_started_at, captured.attempt_started_at);
    assert_eq!(retained.spawn_key, captured.spawn_key);
    Ok(())
}

#[tokio::test]
async fn adopted_terminal_and_unproven_pending_attempt_never_dispatch_host_io() -> Result<()> {
    let fixture = Fixture::new().await?;
    let pending = fixture.seed_attempt(State::Pending).await?;
    let owner = ready_owner()?;
    let (locks, _events) = Registry::new(1);
    let calls = Cell::new(0);
    kill_after_guard(&fixture.pool, &locks, &owner, &pending, false, async |_| {
        host_kill(&calls).await
    })
    .await?;
    assert_eq!(
        calls.get(),
        0,
        "an adopted terminal is never compensation-killed"
    );
    owner.mark(claim(SpawnResource::Terminal(pending.id)))?;
    kill_after_guard(&fixture.pool, &locks, &owner, &pending, true, async |_| {
        host_kill(&calls).await
    })
    .await?;
    assert_eq!(calls.get(), 0, "an unproven pending attempt is kept");
    assert_eq!(read_attempt(&fixture.pool).await?, pending);
    Ok(())
}

#[tokio::test]
async fn cancelled_dispatch_keeps_claims_until_rollback_is_durable() -> Result<()> {
    let fixture = Fixture::new().await?;
    let owner = ready_owner()?;
    let (locks, _events) = Registry::new(1);
    reserve(
        &fixture.pool,
        &locks,
        &owner,
        ATTEMPT,
        &pending(),
        insert_pane,
    )
    .await?;
    let host_received = Cell::new(false);
    {
        let client = async {
            host_received.set(true);
            std::future::pending::<()>().await;
        };
        tokio::pin!(client);
        tokio::select! {
            biased;
            () = &mut client => panic!("unsettled dispatch unexpectedly completed"),
            () = ready(()) => {},
        }
    }
    assert!(host_received.get());
    assert!(!release_settled(&fixture.pool, &locks, &owner, ATTEMPT).await?);
    assert_eq!(
        owner.workspace_spawns_in_flight(&[ATTEMPT.pane_id])?,
        [ATTEMPT.pane_id],
        "cancelling the dispatch waiter must retain the placement claim"
    );
    assert_eq!(
        owner.terminal_spawns_in_doubt(&[ATTEMPT.terminal_id])?,
        [ATTEMPT.terminal_id]
    );
    fixture
        .pool
        .transaction(None, async |tx| {
            tx.execute(
                "DELETE FROM workspace_panes WHERE id=$1",
                &[&ATTEMPT.pane_id],
            )
            .await?;
            tx.execute(
                "UPDATE terminals SET state='exited' WHERE id=$1",
                &[&ATTEMPT.terminal_id],
            )
            .await?;
            Ok::<_, anyhow::Error>(())
        })
        .await?;
    assert!(release_settled(&fixture.pool, &locks, &owner, ATTEMPT).await?);
    assert!(
        owner
            .workspace_spawns_in_flight(&[ATTEMPT.pane_id])?
            .is_empty()
    );
    assert!(
        owner
            .terminal_spawns_in_doubt(&[ATTEMPT.terminal_id])?
            .is_empty()
    );
    Ok(())
}

#[tokio::test]
async fn malformed_durable_key_keeps_both_owner_sets_closed() -> Result<()> {
    let fixture = Fixture::new().await?;
    fixture.seed_attempt(State::Pending).await?;
    fixture
        .pool
        .get()
        .await?
        .execute(
            "UPDATE terminals SET spawn_key='workspace:bad:key' WHERE id=$1",
            &[&ATTEMPT.terminal_id],
        )
        .await?;
    let owner = SpawnOccupancy::default();
    let result = restore(&fixture.pool, MACHINE, &owner, ready(Ok(Vec::new()))).await;
    assert!(matches!(
        result
            .unwrap_err()
            .downcast_ref::<storage::PlacementError>(),
        Some(storage::PlacementError::Identity)
    ));
    assert_eq!(
        owner.workspace_spawns_in_flight(&[ATTEMPT.pane_id]),
        Err(OccupancyError::Unavailable)
    );
    assert_eq!(
        owner.terminal_spawns_in_doubt(&[ATTEMPT.terminal_id]),
        Err(OccupancyError::Unavailable)
    );
    Ok(())
}

#[tokio::test]
async fn stale_kill_skips_replacement_and_current_kill_records_proof() -> Result<()> {
    let fixture = Fixture::new().await?;
    let captured = fixture.seed_attempt(State::Live).await?;
    fixture
        .pool
        .get()
        .await?
        .execute(
            "UPDATE terminals SET attempt_generation=attempt_generation+1 WHERE id=$1",
            &[&ATTEMPT.terminal_id],
        )
        .await?;
    let owner = ready_owner()?;
    let (locks, _events) = Registry::new(1);
    let calls = Cell::new(0);
    let outcome = kill_after_guard(&fixture.pool, &locks, &owner, &captured, true, async |_| {
        host_kill(&calls).await
    })
    .await?;
    assert_eq!(outcome, KillOutcome::Retained);
    assert_eq!(calls.get(), 0);
    let current = read_attempt(&fixture.pool).await?;
    assert_eq!(current.state, State::Live);
    let outcome = kill_after_guard(
        &fixture.pool,
        &locks,
        &owner,
        &current,
        true,
        async |target| {
            assert_eq!(target, &current);
            host_kill(&calls).await
        },
    )
    .await?;
    assert_eq!(outcome, KillOutcome::Killed);
    assert_eq!(calls.get(), 1);
    assert_eq!(read_attempt(&fixture.pool).await?.state, State::Exited);
    Ok(())
}

#[tokio::test]
async fn moved_pane_cannot_settle_or_restore_outside_terminal_scope() -> Result<()> {
    let fixture = Fixture::new().await?;
    fixture.seed_attempt(State::Live).await?;
    let owner = ready_owner()?;
    let (locks, _events) = Registry::new(1);
    for claim in claims(ATTEMPT) {
        owner.mark(claim)?;
    }
    let client = fixture.pool.get().await?;
    client
        .execute(
            "UPDATE workspace_panes SET terminal_id=$1 WHERE id=$2",
            &[&ATTEMPT.terminal_id, &ATTEMPT.pane_id],
        )
        .await?;
    let other_project = Uuid::from_u128(11);
    let other_machine = Uuid::from_u128(12);
    client
        .execute(
            "INSERT INTO projects (id,name) VALUES ($1,'Other')",
            &[&other_project],
        )
        .await?;
    client
        .execute(
            "INSERT INTO machines (id,hostname,owner_user_id) VALUES ($1,'other',$2)",
            &[&other_machine, &USER],
        )
        .await?;
    client
        .execute(
            "UPDATE workspace_tabs SET project_id=$1 WHERE id=$2",
            &[&other_project, &TAB],
        )
        .await?;
    assert_scope_refused(&fixture.pool, &locks, &owner).await?;
    client
        .execute(
            "UPDATE workspace_tabs SET project_id=$1 WHERE id=$2",
            &[&PROJECT, &TAB],
        )
        .await?;
    client
        .execute(
            "UPDATE workspaces SET machine_id=$1 WHERE id=$2",
            &[&other_machine, &WORKSPACE],
        )
        .await?;
    assert_scope_refused(&fixture.pool, &locks, &owner).await?;
    client
        .execute(
            "UPDATE workspaces SET machine_id=$1 WHERE id=$2",
            &[&MACHINE, &WORKSPACE],
        )
        .await?;
    client
        .execute(
            "UPDATE workspace_panes SET terminal_id=NULL, owns_terminal=false WHERE id=$1",
            &[&ATTEMPT.pane_id],
        )
        .await?;
    assert_scope_refused(&fixture.pool, &locks, &owner).await?;
    Ok(())
}

async fn assert_scope_refused(pool: &Pool, locks: &Registry, owner: &SpawnOccupancy) -> Result<()> {
    assert!(!release_settled(pool, locks, owner, ATTEMPT).await?);
    assert_eq!(
        owner.workspace_spawns_in_flight(&[ATTEMPT.pane_id])?,
        [ATTEMPT.pane_id]
    );
    assert_eq!(
        owner.terminal_spawns_in_doubt(&[ATTEMPT.terminal_id])?,
        [ATTEMPT.terminal_id]
    );
    let fresh = SpawnOccupancy::default();
    let result = restore(pool, MACHINE, &fresh, ready(Ok(Vec::new()))).await;
    assert!(matches!(
        result
            .unwrap_err()
            .downcast_ref::<storage::PlacementError>(),
        Some(storage::PlacementError::Identity)
    ));
    assert_eq!(
        fresh.workspace_spawns_in_flight(&[ATTEMPT.pane_id]),
        Err(OccupancyError::Unavailable)
    );
    Ok(())
}

fn marked_owner() -> Result<SpawnOccupancy> {
    let owner = ready_owner()?;
    for claim in claims(ATTEMPT) {
        owner.mark(claim)?;
    }
    Ok(owner)
}

fn assert_claim_state(owner: &SpawnOccupancy, held: bool) -> Result<()> {
    assert_eq!(
        owner
            .workspace_spawns_in_flight(&[ATTEMPT.pane_id])?
            .contains(&ATTEMPT.pane_id),
        held,
    );
    assert_eq!(
        owner
            .terminal_spawns_in_doubt(&[ATTEMPT.terminal_id])?
            .contains(&ATTEMPT.terminal_id),
        held,
    );
    Ok(())
}

async fn pane_binding(pool: &Pool) -> Result<Option<(Option<Uuid>, bool)>> {
    let row = pool
        .get()
        .await?
        .query_opt(
            "SELECT terminal_id, owns_terminal FROM workspace_panes WHERE id=$1",
            &[&ATTEMPT.pane_id],
        )
        .await?;
    row.map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
        .transpose()
}

#[tokio::test]
async fn owned_bind_commits_exact_live_attempt_before_releasing_both_claims() -> Result<()> {
    let fixture = Fixture::new().await?;
    let captured = fixture.seed_attempt(State::Live).await?;
    let owner = marked_owner()?;
    let (locks, _events) = Registry::new(1);
    assert_eq!(pane_binding(&fixture.pool).await?, Some((None, true)));
    assert!(
        bind_owned(&fixture.pool, &locks, &owner, ATTEMPT, &captured).await?,
        "exact owned live attempt should bind"
    );
    let reader = Fixture::connect(&fixture.db)?;
    assert_eq!(
        pane_binding(&reader).await?,
        Some((Some(captured.id), true))
    );
    assert_eq!(read_attempt(&reader).await?, captured);
    assert_claim_state(&owner, false)?;
    Ok(())
}

#[tokio::test]
async fn owned_bind_refuses_stale_scope_and_adopted_reservations() -> Result<()> {
    let fixture = Fixture::new().await?;
    let captured = fixture.seed_attempt(State::Live).await?;
    let owner = marked_owner()?;
    let (locks, _events) = Registry::new(1);
    let client = fixture.pool.get().await?;
    client
        .execute(
            "UPDATE terminals SET attempt_generation=attempt_generation+1 WHERE id=$1",
            &[&captured.id],
        )
        .await?;
    assert!(!bind_owned(&fixture.pool, &locks, &owner, ATTEMPT, &captured).await?);
    assert_eq!(pane_binding(&fixture.pool).await?, Some((None, true)));
    assert_claim_state(&owner, true)?;
    let replacement = read_attempt(&fixture.pool).await?;
    let foreign = Uuid::from_u128(13);
    client
        .execute(
            "INSERT INTO projects (id,name) VALUES ($1,'Foreign')",
            &[&foreign],
        )
        .await?;
    client
        .execute(
            "UPDATE workspace_tabs SET project_id=$1 WHERE id=$2",
            &[&foreign, &TAB],
        )
        .await?;
    assert!(!bind_owned(&fixture.pool, &locks, &owner, ATTEMPT, &replacement).await?);
    assert_eq!(pane_binding(&fixture.pool).await?, Some((None, true)));
    assert_claim_state(&owner, true)?;
    client
        .execute(
            "UPDATE workspace_tabs SET project_id=$1 WHERE id=$2",
            &[&PROJECT, &TAB],
        )
        .await?;
    client
        .execute(
            "UPDATE workspace_panes SET owns_terminal=false WHERE id=$1",
            &[&ATTEMPT.pane_id],
        )
        .await?;
    assert!(!bind_owned(&fixture.pool, &locks, &owner, ATTEMPT, &replacement).await?);
    assert_eq!(pane_binding(&fixture.pool).await?, Some((None, false)));
    assert_claim_state(&owner, true)?;
    drop(client);
    let mut other = pending();
    other.id = Uuid::from_u128(14);
    other.spawn_key = Some(other.id.to_string());
    fixture
        .pool
        .transaction(None, async |tx| {
            repository::insert(tx, &other).await?;
            tx.execute(
                "UPDATE workspace_panes SET terminal_id=$1,owns_terminal=true WHERE id=$2",
                &[&other.id, &ATTEMPT.pane_id],
            )
            .await?;
            Ok::<_, anyhow::Error>(())
        })
        .await?;
    assert!(!bind_owned(&fixture.pool, &locks, &owner, ATTEMPT, &replacement).await?);
    assert_eq!(
        pane_binding(&fixture.pool).await?,
        Some((Some(other.id), true))
    );
    assert_claim_state(&owner, true)?;
    Ok(())
}

#[tokio::test]
async fn proven_rollback_removes_pane_from_current_tab_and_returns_committed_delta() -> Result<()> {
    let fixture = Fixture::new().await?;
    let captured = fixture.seed_attempt(State::Live).await?;
    let owner = marked_owner()?;
    let (locks, _events) = Registry::new(1);
    let destination = Uuid::from_u128(21);
    let destination_tab = Uuid::from_u128(22);
    let source_sibling = Uuid::from_u128(23);
    let destination_sibling = Uuid::from_u128(24);
    let source_layout = json!({"kind": "pane", "pane_id": source_sibling});
    let remaining_layout = json!({"kind": "pane", "pane_id": destination_sibling});
    let split = json!({"kind":"split", "axis":"horizontal", "ratio":0.5,
        "children":[{"kind":"pane", "pane_id":ATTEMPT.pane_id}, remaining_layout.clone()]});
    fixture.pool.transaction(None, async |tx| {
        tx.execute("INSERT INTO workspaces (id,machine_id,ref,name) VALUES ($1,$2,2,'Destination')", &[&destination, &MACHINE]).await?;
        tx.execute("INSERT INTO workspace_tabs (id,workspace_id,ref,project_id,position,layout) VALUES ($1,$2,1,$3,0,$4::text::jsonb)", &[&destination_tab, &destination, &PROJECT, &split.to_string()]).await?;
        tx.execute("UPDATE workspace_panes SET tab_id=$1 WHERE id=$2", &[&destination_tab, &ATTEMPT.pane_id]).await?;
        tx.execute("INSERT INTO workspace_panes (id,tab_id,ref,owns_terminal) VALUES ($1,$2,1,false),($3,$4,2,false)", &[&source_sibling, &TAB, &destination_sibling, &destination_tab]).await?;
        tx.execute("UPDATE workspace_tabs SET layout=$1::text::jsonb WHERE id=$2", &[&source_layout.to_string(), &TAB]).await?;
        tx.execute("UPDATE workspace_tabs SET focused_pane_id=$1 WHERE id=$2", &[&ATTEMPT.pane_id, &destination_tab]).await?;
        tx.execute("UPDATE terminals SET state='exited' WHERE id=$1", &[&captured.id]).await?;
        Ok::<_, anyhow::Error>(())
    }).await?;
    let removal = rollback_owned(&fixture.pool, &locks, &owner, ATTEMPT, &captured)
        .await?
        .context("proven rollback should return a committed removal delta")?;
    assert_eq!(removal.workspace_id, destination);
    assert_eq!(
        removal.change["removed_panes"][0]["id"],
        json!(ATTEMPT.pane_id)
    );
    assert_eq!(removal.change["tabs"][0]["id"], json!(destination_tab));
    assert_eq!(removal.change["tabs"][0]["layout"], remaining_layout);
    let reader = Fixture::connect(&fixture.db)?;
    assert_eq!(pane_binding(&reader).await?, None);
    let client = reader.get().await?;
    let destination_row = client
        .query_one(
            "SELECT layout::text, focused_pane_id FROM workspace_tabs WHERE id=$1",
            &[&destination_tab],
        )
        .await?;
    let layout: String = destination_row.try_get(0)?;
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&layout)?,
        remaining_layout
    );
    assert_eq!(destination_row.try_get::<_, Option<Uuid>>(1)?, None);
    let old: String = client
        .query_one(
            "SELECT layout::text FROM workspace_tabs WHERE id=$1",
            &[&TAB],
        )
        .await?
        .try_get(0)?;
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&old)?,
        source_layout
    );
    assert_claim_state(&owner, false)?;
    Ok(())
}

#[tokio::test]
async fn rollback_refuses_pending_and_adopted_panes_without_release() -> Result<()> {
    let fixture = Fixture::new().await?;
    let captured = fixture.seed_attempt(State::Pending).await?;
    let owner = marked_owner()?;
    let (locks, _events) = Registry::new(1);
    assert!(
        rollback_owned(&fixture.pool, &locks, &owner, ATTEMPT, &captured)
            .await?
            .is_none()
    );
    assert_eq!(pane_binding(&fixture.pool).await?, Some((None, true)));
    assert_eq!(read_attempt(&fixture.pool).await?, captured);
    assert_claim_state(&owner, true)?;
    fixture
        .pool
        .transaction(None, async |tx| {
            tx.execute(
                "UPDATE terminals SET state='exited' WHERE id=$1",
                &[&captured.id],
            )
            .await?;
            tx.execute(
                "UPDATE workspace_panes SET owns_terminal=false WHERE id=$1",
                &[&ATTEMPT.pane_id],
            )
            .await?;
            Ok::<_, anyhow::Error>(())
        })
        .await?;
    assert!(
        rollback_owned(&fixture.pool, &locks, &owner, ATTEMPT, &captured)
            .await?
            .is_none()
    );
    assert_eq!(pane_binding(&fixture.pool).await?, Some((None, false)));
    assert_claim_state(&owner, true)?;
    Ok(())
}

#[tokio::test]
async fn owned_bind_refuses_claims_from_another_attempt() -> Result<()> {
    let fixture = Fixture::new().await?;
    let captured = fixture.seed_attempt(State::Live).await?;
    let (locks, _events) = Registry::new(1);
    for expected in mismatched_claim_pairs() {
        let owner = SpawnOccupancy::default();
        owner.initialize(&expected)?;
        assert!(!bind_owned(&fixture.pool, &locks, &owner, ATTEMPT, &captured).await?);
        assert_eq!(pane_binding(&fixture.pool).await?, Some((None, true)));
        for claim in expected {
            assert!(owner.settle(claim)?);
        }
    }
    Ok(())
}

#[tokio::test]
async fn proven_rollback_refuses_claims_from_another_attempt() -> Result<()> {
    let fixture = Fixture::new().await?;
    let captured = fixture.seed_attempt(State::Live).await?;
    let (locks, _events) = Registry::new(1);
    fixture
        .pool
        .get()
        .await?
        .execute(
            "UPDATE terminals SET state='exited' WHERE id=$1",
            &[&captured.id],
        )
        .await?;
    for expected in mismatched_claim_pairs() {
        let owner = SpawnOccupancy::default();
        owner.initialize(&expected)?;
        assert!(
            rollback_owned(&fixture.pool, &locks, &owner, ATTEMPT, &captured)
                .await?
                .is_none()
        );
        assert_eq!(pane_binding(&fixture.pool).await?, Some((None, true)));
        for claim in expected {
            assert!(owner.settle(claim)?);
        }
    }
    Ok(())
}

fn mismatched_claim_pairs() -> [[SpawnClaim; 2]; 2] {
    let [pane, terminal] = claims(ATTEMPT);
    let foreign_attempt = Uuid::from_u128(25);
    [
        [
            SpawnClaim {
                attempt_id: foreign_attempt,
                ..pane
            },
            terminal,
        ],
        [
            pane,
            SpawnClaim {
                attempt_id: foreign_attempt,
                ..terminal
            },
        ],
    ]
}

#[tokio::test]
async fn rollback_revalidates_attempt_scope_and_binding_before_removal() -> Result<()> {
    let fixture = Fixture::new().await?;
    let stale = fixture.seed_attempt(State::Live).await?;
    let owner = marked_owner()?;
    let (locks, _events) = Registry::new(1);
    let client = fixture.pool.get().await?;
    client.execute(
        "UPDATE terminals SET state='exited',attempt_generation=attempt_generation+1 WHERE id=$1",
        &[&stale.id],
    ).await?;
    assert!(
        rollback_owned(&fixture.pool, &locks, &owner, ATTEMPT, &stale)
            .await?
            .is_none()
    );
    assert_eq!(pane_binding(&fixture.pool).await?, Some((None, true)));
    assert_claim_state(&owner, true)?;

    let current = read_attempt(&fixture.pool).await?;
    let foreign_project = Uuid::from_u128(15);
    client
        .execute(
            "INSERT INTO projects (id,name) VALUES ($1,'Foreign')",
            &[&foreign_project],
        )
        .await?;
    client
        .execute(
            "UPDATE workspace_tabs SET project_id=$1 WHERE id=$2",
            &[&foreign_project, &TAB],
        )
        .await?;
    assert!(
        rollback_owned(&fixture.pool, &locks, &owner, ATTEMPT, &current)
            .await?
            .is_none()
    );
    assert_eq!(pane_binding(&fixture.pool).await?, Some((None, true)));
    assert_claim_state(&owner, true)?;

    client
        .execute(
            "UPDATE workspace_tabs SET project_id=$1 WHERE id=$2",
            &[&PROJECT, &TAB],
        )
        .await?;
    client
        .execute(
            "UPDATE workspace_panes SET terminal_id=$1 WHERE id=$2",
            &[&current.id, &ATTEMPT.pane_id],
        )
        .await?;
    assert!(
        rollback_owned(&fixture.pool, &locks, &owner, ATTEMPT, &current)
            .await?
            .is_none()
    );
    assert_eq!(
        pane_binding(&fixture.pool).await?,
        Some((Some(current.id), true))
    );
    assert_claim_state(&owner, true)?;
    Ok(())
}
