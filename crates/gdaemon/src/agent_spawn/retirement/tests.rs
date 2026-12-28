use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use gobby_agents::capture::TerminalIncarnation;
use gobby_agents::runs::completion::{CompletionDelivery, CompletionHandoff, CompletionRefusal};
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
                max_size: 3,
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

            let host = if matches!(case, RecoveryCase::ReplacedLease) {
                pool.revoke_fence();
                client.execute(
                    "UPDATE deployment_runtime SET fencing_epoch = 2 WHERE deployment_token = $1",
                    &[&DEPLOYMENT],
                ).await?;
                pool.rebind_fence(WriteFence::new(DEPLOYMENT, 2));
                host.fence.clone().scope(host.recover_unsettled(false)).await;
                let unchanged: String = client
                    .query_one("SELECT status FROM agent_runs WHERE id = $1", &[&RUN])
                    .await?.get(0);
                assert_eq!(unchanged, "pending");
                assert!(parent.delivered.lock().unwrap().is_empty());
                SpawnHost::new(Arc::clone(&pool), MACHINE, io.clone(), Duration::ZERO)
                    .map_err(|error| anyhow::anyhow!(error))?
                    .with_completion(Some(parent.clone()))
            } else {
                host
            };
            if matches!(case, RecoveryCase::InterruptedDelivery) {
                client.execute(
                    "INSERT INTO completion_subscribers (completion_id, session_id) VALUES ($1, $2)",
                    &[&RUN, &PARENT],
                ).await?;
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
                let retired = client.query_one(
                    "SELECT status, EXISTS (SELECT 1 FROM completion_subscribers
                     WHERE completion_id = $1 AND session_id = $2)
                     FROM agent_runs WHERE id = $1",
                    &[&RUN, &PARENT],
                ).await?;
                assert_eq!(retired.get::<_, String>(0), "cancelled");
                assert!(retired.get::<_, bool>(1), "the waiting parent is still subscribed");
                assert!(parent.delivered.lock().unwrap().is_empty());
                assert_eq!(io.0.load(Ordering::Relaxed), 1, "cleanup already ran");
                host.fence.clone().scope(async {
                    host.retry_retirements().await;
                    host.retry_retirements().await;
                }).await;
                assert_eq!(io.0.load(Ordering::Relaxed), 1, "completion retry must not repeat cleanup");
            } else {
                host.fence.clone().scope(async {
                    host.recover_unsettled(false).await;
                    host.recover_unsettled(false).await;
                }).await;
            }
            let row = client.query_one("SELECT status, parent_session_id FROM agent_runs WHERE id = $1", &[&RUN]).await?;
            assert_eq!((row.get::<_, String>(0).as_str(), row.get::<_, Uuid>(1)), ("cancelled", PARENT));
            Ok::<_, anyhow::Error>(std::mem::take(&mut *parent.delivered.lock().unwrap()))
        });
    database.teardown()?;
    result
}
