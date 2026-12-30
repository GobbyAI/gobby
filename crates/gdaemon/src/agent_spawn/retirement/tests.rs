use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use gobby_agents::capture::TerminalIncarnation;
use gobby_agents::runs::RunStatus;
use gobby_agents::runs::completion::{CompletionDelivery, CompletionHandoff, CompletionRefusal};
use gobby_agents::termination::{
    EndedRunAction, EndedRunOutcome, EndedSessionRun, RunAttempt, terminate_ended_session_attempt,
};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_core::write_fence::WriteFence;
use gobby_test_support::database::start_migrated_run_database;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::{Map, json};
use tokio::sync::Notify;
use tokio::time::Instant;
use tokio_postgres::{Client, error::SqlState};

use super::super::SpawnIo;
use super::*;
use crate::hub_launch::composition::{AdmittedLaunch, LaunchReceipt};

const MACHINE: Uuid = Uuid::from_u128(1);
const PARENT: Uuid = Uuid::from_u128(2);
const CHILD: Uuid = Uuid::from_u128(3);
const RUN: Uuid = Uuid::from_u128(4);
const TERMINAL: Uuid = Uuid::from_u128(5);
const DEPLOYMENT: &str = "9700000000000001";

#[derive(Default)]
struct DeadTerminal(AtomicUsize);

impl SpawnIo for DeadTerminal {
    fn node_connected(&self, _: Uuid) -> bool {
        false
    }

    fn launch<'a>(&'a self, _: AdmittedLaunch<'a>, _: Instant) -> BoxFut<'a, LaunchReceipt> {
        panic!("recovery must never dispatch a second launch");
    }

    fn health(&self, run: Uuid, terminal: Uuid) -> BoxFut<'_, TerminalHealth> {
        assert_eq!((run, terminal), (RUN, TERMINAL));
        Box::pin(async { TerminalHealth::Dead { snapshot: None } })
    }

    fn compensate(&self, _: Uuid, _: bool) -> BoxFut<'_, bool> {
        Box::pin(async {
            self.0.fetch_add(1, Ordering::Relaxed);
            true
        })
    }

    fn stop_unsettled_launch(&self, _: Uuid, _: TerminalIncarnation) -> BoxFut<'_, bool> {
        Box::pin(async { false })
    }

    fn credential_authority_roots(&self) -> BoxFut<'_, Option<Vec<String>>> {
        Box::pin(async { None })
    }

    fn sandbox_settings(&self) -> Option<Arc<Map<String, Value>>> {
        None
    }

    fn local_endpoint<'a>(
        &'a self,
        _: Uuid,
        _: &'a str,
        _: &'a str,
    ) -> BoxFut<'a, Result<Option<crate::agent_spawn::SpawnEndpoint>, &'static str>> {
        panic!("recovery prepares no endpoint");
    }
}

#[derive(Default)]
struct WaitingParent {
    delivered: Mutex<Vec<CompletionHandoff>>,
    interrupt_next: AtomicBool,
    offered: Notify,
}

impl CompletionDelivery for WaitingParent {
    fn deliver_completion(
        &self,
        handoff: CompletionHandoff,
    ) -> BoxFut<'_, Result<(), CompletionRefusal>> {
        Box::pin(async move {
            if self.interrupt_next.swap(false, Ordering::Relaxed) {
                self.offered.notify_one();
                std::future::pending::<()>().await;
            }
            self.delivered.lock().unwrap().push(handoff);
            Ok(())
        })
    }
}

#[test]
fn a_recovered_spawn_end_hands_completion_to_its_waiting_parent_once() -> Result<()> {
    assert!(
        matches!(recover_completion(RecoveryCase::Uninterrupted)?.as_slice(), [CompletionHandoff::Existing { run_id, .. }] if *run_id == RUN)
    );
    Ok(())
}

#[test]
fn a_retired_lease_cannot_settle_or_deliver_an_uncertain_spawn() -> Result<()> {
    assert!(
        matches!(recover_completion(RecoveryCase::ReplacedLease)?.as_slice(), [CompletionHandoff::Existing { run_id, .. }] if *run_id == RUN)
    );
    Ok(())
}

#[test]
fn interrupted_retirement_retries_completion_without_repeating_cleanup() -> Result<()> {
    let delivered = recover_completion(RecoveryCase::InterruptedDelivery)?;
    assert_eq!(
        delivered,
        [CompletionHandoff::Existing {
            run_id: RUN,
            message: None
        }]
    );
    Ok(())
}

enum RecoveryCase {
    Uninterrupted,
    ReplacedLease,
    InterruptedDelivery,
}

fn recover_completion(case: RecoveryCase) -> Result<Vec<CompletionHandoff>> {
    with_spawn_fixture(async move |pool, host, parent, io| {
        let client = pool.get().await?;
        let host = if matches!(case, RecoveryCase::ReplacedLease) {
            pool.revoke_fence();
            client
                .execute(
                    "UPDATE deployment_runtime SET fencing_epoch = 2 WHERE deployment_token = $1",
                    &[&DEPLOYMENT],
                )
                .await?;
            pool.rebind_fence(WriteFence::new(DEPLOYMENT, 2));
            host.fence
                .clone()
                .scope(host.recover_unsettled(false))
                .await;
            let unchanged: String = client
                .query_one("SELECT status FROM agent_runs WHERE id = $1", &[&RUN])
                .await?
                .get(0);
            assert_eq!(unchanged, "pending");
            assert!(parent.delivered.lock().unwrap().is_empty());
            SpawnHost::new(Arc::clone(&pool), MACHINE, io.clone(), Duration::ZERO)
                .map_err(|error| anyhow::anyhow!(error))?
                .with_completion(Some(parent.clone()))
        } else {
            host
        };
        if matches!(case, RecoveryCase::InterruptedDelivery) {
            client
                .execute(
                    "INSERT INTO completion_subscribers (completion_id, session_id) VALUES ($1, $2)",
                    &[&RUN, &PARENT],
                )
                .await?;
            parent.interrupt_next.store(true, Ordering::Relaxed);
            {
                let recovery = host.fence.clone().scope(host.recover_unsettled(false));
                tokio::pin!(recovery);
                tokio::select! {
                    offered = tokio::time::timeout(Duration::from_secs(5), parent.offered.notified()) => {
                        offered?;
                    }
                    _ = &mut recovery => anyhow::bail!("recovery ended without offering a completion"),
                }
            }
            let retired = client
                .query_one(
                    "SELECT status, EXISTS (SELECT 1 FROM completion_subscribers
                     WHERE completion_id = $1 AND session_id = $2)
                     FROM agent_runs WHERE id = $1",
                    &[&RUN, &PARENT],
                )
                .await?;
            assert_eq!(retired.get::<_, String>(0), "cancelled");
            assert!(
                retired.get::<_, bool>(1),
                "the waiting parent is still subscribed"
            );
            assert!(parent.delivered.lock().unwrap().is_empty());
            assert_eq!(io.0.load(Ordering::Relaxed), 1, "cleanup already ran");
            host.fence
                .clone()
                .scope(async {
                    host.retry_retirements().await;
                    host.retry_retirements().await;
                })
                .await;
            assert_eq!(
                io.0.load(Ordering::Relaxed),
                1,
                "completion retry must not repeat cleanup"
            );
        } else {
            host.fence
                .clone()
                .scope(async {
                    host.recover_unsettled(false).await;
                    host.recover_unsettled(false).await;
                })
                .await;
        }
        let row = client
            .query_one(
                "SELECT status, parent_session_id FROM agent_runs WHERE id = $1",
                &[&RUN],
            )
            .await?;
        assert_eq!(
            (row.get::<_, String>(0).as_str(), row.get::<_, Uuid>(1)),
            ("cancelled", PARENT)
        );
        Ok(std::mem::take(&mut *parent.delivered.lock().unwrap()))
    })
}

fn with_spawn_fixture<T>(
    exercise: impl AsyncFnOnce(Arc<Pool>, SpawnHost, Arc<WaitingParent>, Arc<DeadTerminal>) -> Result<T>,
) -> Result<T> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let identity = schema_identity();
    let database = start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut client = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )?;
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Arc::new(Pool::build(database.url(), PoolSettings {
                max_size: 4,
                application_name: "gobby-gdaemon-retirement-fixture".into(),
                acquire_timeout: Duration::from_secs(1),
            })?);
            let client = pool.get().await?;
            let user = Uuid::from_u128(6);
            let project = Uuid::from_u128(7);
            client.batch_execute(&format!(
                "INSERT INTO users (id, email, name, password_hash)
                   VALUES ('{user}', 'retire@example.test', 'Synthetic', 'synthetic');
                 INSERT INTO machines (id, hostname, owner_user_id) VALUES ('{MACHINE}', 'retire-hub', '{user}');
                 INSERT INTO projects (id, name) VALUES ('{project}', 'retire-fixture');
                 INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
                   VALUES ('{PARENT}', 'retire-parent', '{MACHINE}', 'claude', '{project}', 1, 'active'),
                          ('{CHILD}', 'retire-child', '{MACHINE}', 'claude', '{project}', 2, 'active');
                 INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
                   VALUES ('{DEPLOYMENT}', 1, 'synthetic');"
            )).await?;
            pool.rebind_fence(WriteFence::new(DEPLOYMENT, 1));
            let parent = Arc::new(WaitingParent::default());
            let io = Arc::new(DeadTerminal::default());
            let host = SpawnHost::new(Arc::clone(&pool), MACHINE, io.clone(), Duration::ZERO)
                .map_err(|error| anyhow::anyhow!(error))?
                .with_completion(Some(parent.clone()));
            let metadata = json!({
                "native_spawn_phase": "uncertain",
                "spawn_host_generation": host.generation,
                "notify_parent_on_completion": true,
            });
            client.execute(
                "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                                         provider, prompt, status, resume_metadata_json)
                   VALUES ($1, $2, $3, $4, 'claude', 'Synthetic', 'pending', $5)",
                &[&RUN, &MACHINE, &PARENT, &CHILD, &metadata],
            ).await?;
            client.batch_execute(&format!(
                "INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id,
                                        project_id, session_id, agent_run_id)
                   VALUES ('{TERMINAL}', 'native', 'gobby', 'pending', 'fixture', '{MACHINE}',
                           '{project}', '{CHILD}', '{RUN}');
                 UPDATE agent_runs SET terminal_id = '{TERMINAL}' WHERE id = '{RUN}';
                 UPDATE sessions SET agent_run_id = '{RUN}', parent_session_id = '{PARENT}' WHERE id = '{CHILD}';"
            )).await?;

            drop(client);
            exercise(pool, host, parent, io).await
        });
    database.teardown()?;
    result
}

#[derive(Clone, Copy)]
enum SpawnSettlement {
    Started,
    Failed,
    ReserveFailedRecovery,
}

#[test]
fn spawn_started_leaves_session_unlocked_while_waiting_for_the_end() -> Result<()> {
    let (spawn_changed, outcome) = overlap_with_session_end(SpawnSettlement::Started)?;
    assert!(!spawn_changed);
    assert!(matches!(
        outcome,
        EndedRunOutcome::Terminated {
            status: RunStatus::Success
        }
    ));
    Ok(())
}

#[test]
fn spawn_failed_leaves_session_unlocked_while_waiting_for_the_end() -> Result<()> {
    let (spawn_changed, outcome) = overlap_with_session_end(SpawnSettlement::Failed)?;
    assert!(!spawn_changed);
    assert!(matches!(
        outcome,
        EndedRunOutcome::Terminated {
            status: RunStatus::Success
        }
    ));
    Ok(())
}

#[test]
fn reserve_failed_recovery_leaves_session_unlocked_while_waiting_for_the_end() -> Result<()> {
    let (spawn_changed, outcome) =
        overlap_with_session_end(SpawnSettlement::ReserveFailedRecovery)?;
    assert!(!spawn_changed);
    assert!(matches!(
        outcome,
        EndedRunOutcome::Terminated {
            status: RunStatus::Success
        }
    ));
    Ok(())
}

fn overlap_with_session_end(settlement: SpawnSettlement) -> Result<(bool, EndedRunOutcome)> {
    with_spawn_fixture(async move |pool, host, parent, _io| {
        let observer = pool.get().await?;
        let terminal = observer
            .query_one(
                "UPDATE terminals SET state = 'live', locator = '{\"host_terminal_id\":\"fixture-slot\"}',
                     locator_key = 'native:fixture-epoch:fixture-slot', host_epoch = 'fixture-epoch'
                 WHERE id = $1 RETURNING attempt_generation, host_epoch",
                &[&TERMINAL],
            )
            .await?;
        let bound = TerminalIncarnation {
            terminal_id: TERMINAL,
            attempt_generation: terminal.get(0),
            host_epoch: terminal.get(1),
        };
        let candidates = host
            .fence
            .clone()
            .scope(host.recovery_candidates(false))
            .await;
        let (attempt, metadata, _) = decode_attempt(
            MACHINE,
            candidates.first().context("spawn recovery candidate")?,
        )?;
        let mut holder = pool.get().await?;
        let terminal_lock = holder.transaction().await?;
        terminal_lock
            .query_one(
                "SELECT id FROM terminals WHERE id = $1 FOR UPDATE",
                &[&TERMINAL],
            )
            .await?;
        let holder_pid = terminal_lock
            .query_one("SELECT pg_backend_pid()", &[])
            .await?
            .get(0);

        let end_pool = Arc::clone(&pool);
        let end_delivery = Arc::clone(&parent);
        let fence = host.fence.clone();
        let end = tokio::spawn(async move {
            fence
                .scope(terminate_ended_session_attempt(
                    &end_pool,
                    &*end_delivery,
                    Arc::new(|_| {}),
                    &EndedSessionRun {
                        run_id: RUN,
                        session_id: CHILD,
                        action: EndedRunAction::Complete,
                        result: Some("the owning session ended"),
                        tool_calls_count: 1,
                        turns_used: 1,
                        sandbox_violations: None,
                        held_terminals: &[],
                    },
                    RunAttempt {
                        terminal_id: Some(TERMINAL),
                        started_at: None,
                    },
                ))
                .await
        });
        let end_pid = waiting_on(&observer, holder_pid)
            .await
            .context("end waiting on terminal")?;

        let spawn = tokio::spawn(async move {
            host.fence
                .clone()
                .scope(async {
                    let changed = match settlement {
                        SpawnSettlement::Started => {
                            pool.transaction(None, async |tx| {
                                settle::started(tx, &attempt, false, Some(1), Some(&bound), false)
                                    .await
                            })
                            .await?
                        }
                        SpawnSettlement::Failed => {
                            pool.transaction(None, async |tx| {
                                settle::failed(
                                    tx,
                                    &attempt,
                                    "error",
                                    "spawn failed",
                                    false,
                                    Some(&bound),
                                )
                                .await
                            })
                            .await?
                        }
                        SpawnSettlement::ReserveFailedRecovery => {
                            host.reserve_failed_recovery(&attempt, &bound).await
                        }
                    };
                    Ok::<_, anyhow::Error>(changed)
                })
                .await
        });
        let spawn_waiting = waiting_on(&observer, end_pid).await;
        let child_available = observer
            .query_one(
                "SELECT id FROM sessions WHERE id = $1 FOR UPDATE NOWAIT",
                &[&CHILD],
            )
            .await;
        terminal_lock.rollback().await?;
        let (ended, changed) =
            tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(end, spawn) })
                .await
                .context("end and spawn finishing after terminal release")?;

        spawn_waiting.context("spawn waiting on end's run")?;
        if let Err(locked) = child_available {
            assert_eq!(
                locked.code(),
                Some(&SqlState::LOCK_NOT_AVAILABLE),
                "{locked:?}"
            );
            panic!("spawn locked its session before the run (SQLSTATE 55P03)");
        }
        let ended = ended??;
        let changed = changed??;
        let row = observer
            .query_one(
                "SELECT r.status, r.result, r.error, r.resume_metadata_json, r.started_at IS NULL,
                    s.status, s.agent_run_id, t.state
             FROM agent_runs r JOIN sessions s ON s.id = r.child_session_id
             JOIN terminals t ON t.id = r.terminal_id WHERE r.id = $1",
                &[&RUN],
            )
            .await?;
        assert_eq!(row.get::<_, String>(0), "success");
        assert_eq!(row.get::<_, String>(1), "the owning session ended");
        assert_eq!(row.get::<_, Option<String>>(2), None);
        assert_eq!(row.get::<_, serde_json::Value>(3), metadata);
        assert!(
            row.get::<_, bool>(4),
            "the losing start did not record a start time"
        );
        assert_eq!(row.get::<_, String>(5), "expired");
        assert_eq!(row.get::<_, Uuid>(6), RUN);
        assert_eq!(row.get::<_, String>(7), "exited");
        let starts: i64 = observer.query_one(
            "SELECT count(*) FROM inter_session_messages WHERE from_session = $1 AND message_type = 'agent_started'",
            &[&CHILD],
        ).await?.get(0);
        assert_eq!(starts, 0);
        assert_eq!(parent.delivered.lock().unwrap().len(), 1);
        Ok((changed, ended))
    })
}

async fn waiting_on(observer: &Client, blocker_pid: i32) -> Result<i32> {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let waiting = observer
                .query_opt(
                    "SELECT pid FROM pg_stat_activity
                 WHERE datname = current_database() AND $1 = ANY(pg_blocking_pids(pid))",
                    &[&blocker_pid],
                )
                .await?;
            if let Some(row) = waiting {
                return Ok(row.get(0));
            }
            tokio::task::yield_now().await;
        }
    })
    .await?
}
