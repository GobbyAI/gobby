use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, ensure};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::write_fence::WriteFence;
use serde_json::json;
use tokio::sync::Notify;

use super::*;
use crate::hook_handlers::test_support::{with_hook_database, with_hook_database_on_prepared};

const OWNER: Uuid = Uuid::from_u128(2714701);
const MACHINE: Uuid = Uuid::from_u128(2714702);
const PROJECT: Uuid = Uuid::from_u128(2714703);
const SESSION: Uuid = Uuid::from_u128(2714704);
const OTHER: Uuid = Uuid::from_u128(2714705);
const GENERATION: &str = "27147000-0000-4000-8000-000000000001";
const NEXT_GENERATION: &str = "27147000-0000-4000-8000-000000000002";
const WAIT: Duration = Duration::from_secs(3);

macro_rules! config_boundaries {
    ($below:ident, $min:ident, $max:ident, $above:ident, $key:ident, $limit:literal, $get:expr) => {
        #[test]
        fn $below() {
            let values = Map::from_iter([($key.to_owned(), json!(0))]);
            assert_eq!(FailureWriterSettings::from_values(&values), Err($key));
        }

        #[test]
        fn $min() {
            let values = Map::from_iter([($key.to_owned(), json!(1))]);
            assert_eq!(FailureWriterSettings::from_values(&values).map($get), Ok(1));
        }

        #[test]
        fn $max() {
            let values = Map::from_iter([($key.to_owned(), json!($limit))]);
            assert_eq!(
                FailureWriterSettings::from_values(&values).map($get),
                Ok($limit)
            );
        }

        #[test]
        fn $above() {
            let values = Map::from_iter([($key.to_owned(), json!($limit + 1))]);
            assert_eq!(FailureWriterSettings::from_values(&values), Err($key));
        }
    };
}

config_boundaries!(
    writer_count_below_minimum_refuses,
    writer_count_at_minimum_is_effective,
    writer_count_at_maximum_is_effective,
    writer_count_above_maximum_refuses,
    WRITERS_KEY,
    16,
    |settings| settings.writers
);
config_boundaries!(
    queue_capacity_below_minimum_refuses,
    queue_capacity_at_minimum_is_effective,
    queue_capacity_at_maximum_is_effective,
    queue_capacity_above_maximum_refuses,
    QUEUE_CAPACITY_KEY,
    4096,
    |settings| settings.queue_capacity
);
config_boundaries!(
    deadline_below_minimum_refuses,
    deadline_at_minimum_is_effective,
    deadline_at_maximum_is_effective,
    deadline_above_maximum_refuses,
    DEADLINE_KEY,
    5000,
    |settings| settings.deadline.as_millis()
);

#[test]
fn absent_writer_settings_use_the_defaults() {
    assert_eq!(
        FailureWriterSettings::from_values(&Map::new()),
        Ok(FailureWriterSettings {
            writers: 4,
            queue_capacity: 256,
            deadline: Duration::from_secs(5),
        }),
    );
}

async fn seed(pool: &Pool) -> Result<()> {
    pool.get().await?.batch_execute(&format!(
        "INSERT INTO users (id, email, name, password_hash)
             VALUES ('{OWNER}', 'writer@example.test', 'Writer fixture', 'unused');
         INSERT INTO machines (id, owner_user_id) VALUES ('{MACHINE}', '{OWNER}');
         INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'writer fixture');
         INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status, created_at)
             VALUES ('{SESSION}', 'fixture-writer-first', '{MACHINE}', 'claude', '{PROJECT}', 1, 'active', to_timestamp(0)),
                    ('{OTHER}', 'fixture-writer-other', '{MACHINE}', 'claude', '{PROJECT}', 2, 'active', to_timestamp(0));
         INSERT INTO session_variables (session_id, variables) VALUES ('{SESSION}', '{{}}');
         INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
             VALUES ('{GENERATION}', 1, 'synthetic');"
    )).await?;
    pool.rebind_fence(WriteFence::new(GENERATION, 1));
    Ok(())
}

fn writer(pool: &Arc<Pool>, capacity: usize) -> Result<FailureWriter> {
    writer_with_deadline(pool, capacity, 5000)
}

fn writer_with_deadline(
    pool: &Arc<Pool>,
    capacity: usize,
    deadline_ms: u64,
) -> Result<FailureWriter> {
    let settings = FailureWriterSettings::from_values(&Map::from_iter([
        (WRITERS_KEY.to_owned(), json!(1)),
        (QUEUE_CAPACITY_KEY.to_owned(), json!(capacity)),
        (DEADLINE_KEY.to_owned(), json!(deadline_ms)),
    ]))
    .map_err(|key| anyhow::anyhow!("test config rejected {key}"))?;
    Ok(FailureWriter::new(Arc::clone(pool), settings)?)
}

fn failure(pool: &Pool, session: Uuid, target: &str) -> AdmittedFailure {
    AdmittedFailure {
        fence: pool.capture_fence(),
        session,
        project: PROJECT,
        machine: MACHINE,
        created_at: OffsetDateTime::UNIX_EPOCH,
        identity: OpenToolErrorIdentity {
            tool: "fixture-tool/service".to_owned(),
            target: target.to_owned(),
        },
    }
}

async fn errors(pool: &Pool, session: Uuid) -> Result<Value> {
    let row = pool.get().await?.query_opt(
        "SELECT variables->'open_tool_errors' FROM session_variables WHERE session_id = $1::text::uuid",
        &[&session.to_string()],
    ).await?;
    Ok(row
        .and_then(|row| row.get::<_, Option<Value>>(0))
        .unwrap_or(Value::Null))
}

#[derive(Default)]
struct Gate {
    entered: Notify,
    release: Notify,
    arrivals: AtomicU64,
    clock_offset_ms: AtomicU64,
}

impl Gate {
    fn install(self: &Arc<Self>, writer: &FailureWriter) {
        let clock = Arc::clone(self);
        let before_begin = Arc::clone(self);
        writer.install_test_hooks(WriterTestHooks {
            clock: Some(Arc::new(move || {
                Instant::now() + Duration::from_millis(clock.clock_offset_ms.load(Ordering::SeqCst))
            })),
            before_begin: Some(Arc::new(move || {
                let gate = Arc::clone(&before_begin);
                Box::pin(async move {
                    if gate.arrivals.fetch_add(1, Ordering::SeqCst) == 0 {
                        gate.entered.notify_one();
                        gate.release.notified().await;
                    }
                })
            })),
        });
    }

    async fn wait_for_first(&self, receipt: &mut oneshot::Receiver<()>) -> Result<()> {
        tokio::select! {
            () = self.entered.notified() => Ok(()),
            _ = receipt => anyhow::bail!("the accepted job settled before the pre-BEGIN seam"),
            () = tokio::time::sleep(WAIT) => anyhow::bail!("the accepted job missed the pre-BEGIN seam"),
        }
    }
}

async fn settle(receipt: oneshot::Receiver<()>) -> Result<()> {
    let _completion = tokio::time::timeout(WAIT, receipt)
        .await
        .context("the accepted job has no settlement")?;
    Ok(())
}

async fn lock_session_variables(
    client: &mut deadpool_postgres::ClientWrapper,
) -> Result<deadpool_postgres::Transaction<'_>> {
    let holder = client.transaction().await?;
    holder
        .query_one(
            "SELECT 1 FROM session_variables WHERE session_id = $1::text::uuid FOR UPDATE",
            &[&SESSION.to_string()],
        )
        .await?;
    Ok(holder)
}

async fn wait_for_row_lock(holder: &deadpool_postgres::Transaction<'_>) -> Result<()> {
    tokio::time::timeout(WAIT, async {
        loop {
            let row = holder
                .query_one(
                    "SELECT EXISTS (SELECT FROM pg_locks
                 WHERE NOT granted AND pg_backend_pid() = ANY (pg_blocking_pids(pid)))",
                    &[],
                )
                .await?;
            if row.get::<_, bool>(0) {
                return Ok::<_, tokio_postgres::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("the admitted writer never waited on the held row")??;
    Ok(())
}

fn failure_reply() -> Value {
    json!({
        "success": false,
        "error": "Workflow evaluation failed: SeamUnavailable",
        "error_code": "TOOL_BLOCKED",
        "server_name": "fixture-server",
        "tool_name": "fixture-tool",
    })
}

#[test]
fn ordinary_failure_and_elapsed_contend_for_one_admitted_receipt() -> Result<()> {
    with_hook_database(async |pool| {
        seed(&pool).await?;
        let writer = writer(&pool, 1)?;
        let receipt = FailureReceipt::default();
        receipt.arm(failure(&pool, SESSION, "one-admission"));
        let start = std::sync::Barrier::new(2);
        let taken = std::thread::scope(|scope| {
            let ordinary = scope.spawn(|| {
                start.wait();
                receipt.take().map(|failure| {
                    (
                        failure,
                        FailureKind::Evaluation(DriverError::SeamUnavailable),
                    )
                })
            });
            start.wait();
            let elapsed = receipt
                .take()
                .map(|failure| (failure, FailureKind::Elapsed));
            [
                ordinary.join().expect("ordinary receipt taker completed"),
                elapsed,
            ]
        });
        let mut taken = taken.into_iter().flatten();
        let (job, kind) = taken
            .next()
            .context("one branch consumes the armed receipt")?;
        ensure!(
            taken.next().is_none(),
            "the ordinary and elapsed branches share one receipt"
        );
        settle(
            writer
                .offer(job, kind)
                .context("the winner offers one job")?,
        )
        .await?;
        let recorded = errors(&pool, SESSION).await?;
        ensure!(recorded.as_array().is_some_and(|rows| rows.len() == 1));
        ensure!(recorded[0]["count"] == json!(1));
        Ok(())
    })
}

#[test]
fn exhausted_reply_budget_leaves_the_same_job_running_on_its_original_deadline() -> Result<()> {
    with_hook_database(async |pool| {
        seed(&pool).await?;
        let writer = writer(&pool, 1)?;
        let gate = Arc::new(Gate::default());
        gate.install(&writer);
        let original = failure_reply();
        let mut pending = writer
            .offer(
                failure(&pool, SESSION, "still-pending"),
                FailureKind::Elapsed,
            )
            .context("the computed failure enters the writer queue")?;
        gate.wait_for_first(&mut pending).await?;
        let answer = tokio::time::timeout(
            Duration::from_millis(100),
            writer.settle_reply(Some(pending), Instant::now(), original.clone()),
        )
        .await
        .context("an exhausted reply budget must not wait for a writer")?;
        ensure!(answer.to_string() == original.to_string());
        ensure!(
            errors(&pool, SESSION).await?.is_null(),
            "the response leaves before the held write"
        );
        gate.clock_offset_ms.store(5_001, Ordering::SeqCst);
        gate.release.notify_one();
        let counts = writer.shutdown(Instant::now() + WAIT).await;
        ensure!(
            counts
                == FailureLossCounts {
                    expiry: 1,
                    ..Default::default()
                }
        );
        ensure!(
            errors(&pool, SESSION).await?.is_null(),
            "handoff does not reset the original job deadline"
        );
        Ok(())
    })
}

#[test]
fn cap_rejects_only_the_new_offer_and_never_evicts_the_pending_job() -> Result<()> {
    with_hook_database(async |pool| {
        seed(&pool).await?;
        let writer = writer(&pool, 1)?;
        let gate = Arc::new(Gate::default());
        gate.install(&writer);
        let first = writer.offer(failure(&pool, SESSION, "first"), FailureKind::Elapsed);
        let mut first = first.context("the first admitted failure is accepted")?;
        gate.wait_for_first(&mut first).await?;
        let retained = writer.offer(failure(&pool, OTHER, "retained"), FailureKind::Elapsed);
        let rejected = writer.offer(failure(&pool, OTHER, "rejected"), FailureKind::Elapsed);
        ensure!(rejected.is_none(), "the offer at the hard cap is discarded");
        ensure!(
            writer.counts()
                == FailureLossCounts {
                    cap: 1,
                    ..Default::default()
                }
        );
        gate.release.notify_one();
        settle(first).await?;
        settle(retained.context("the existing pending job stays accepted")?).await?;
        let rows = errors(&pool, OTHER).await?;
        ensure!(rows.as_array().is_some_and(|rows| rows.len() == 1));
        ensure!(rows[0]["target_key"] == json!("retained"));
        ensure!(rows[0]["count"] == json!(1));
        Ok(())
    })
}

#[test]
fn expired_pending_job_counts_without_getting_to_begin() -> Result<()> {
    with_hook_database(async |pool| {
        seed(&pool).await?;
        let writer = writer(&pool, 1)?;
        let gate = Arc::new(Gate::default());
        gate.install(&writer);
        let mut first = writer
            .offer(failure(&pool, SESSION, "first"), FailureKind::Elapsed)
            .context("the first admitted failure is accepted")?;
        gate.wait_for_first(&mut first).await?;
        let pending = writer
            .offer(failure(&pool, OTHER, "pending"), FailureKind::Elapsed)
            .context("the second admitted failure is accepted into the queue")?;
        gate.clock_offset_ms.store(5_001, Ordering::SeqCst);
        gate.release.notify_one();
        settle(first).await?;
        settle(pending).await?;
        ensure!(
            gate.arrivals.load(Ordering::SeqCst) == 1,
            "an expired queued job never approaches BEGIN"
        );
        ensure!(
            errors(&pool, OTHER).await?.is_null(),
            "the expired job writes zero rows"
        );
        ensure!(
            writer.counts()
                == FailureLossCounts {
                    expiry: 2,
                    ..Default::default()
                }
        );
        Ok(())
    })
}

#[test]
fn shutdown_counts_active_and_pending_jobs_without_a_partial_write() -> Result<()> {
    with_hook_database(async |pool| {
        seed(&pool).await?;
        let writer = writer(&pool, 1)?;
        let mut client = pool.get().await?;
        let holder = lock_session_variables(&mut client).await?;
        let first = writer
            .offer(failure(&pool, SESSION, "active"), FailureKind::Elapsed)
            .context("the active failure is accepted")?;
        wait_for_row_lock(&holder).await?;
        let pending = writer
            .offer(failure(&pool, OTHER, "pending"), FailureKind::Elapsed)
            .context("the pending failure is accepted")?;
        let reply = failure_reply();
        let (returned, final_counts) = tokio::join!(
            writer.settle_reply(Some(first), Instant::now() + WAIT, reply.clone()),
            writer.shutdown(Instant::now()),
        );
        holder.rollback().await?;
        drop(client);
        settle(pending).await?;
        ensure!(
            returned == reply,
            "shutdown preserves the computed failure reply"
        );
        ensure!(
            final_counts
                == FailureLossCounts {
                    shutdown: 2,
                    ..Default::default()
                }
        );
        ensure!(
            writer.counts() == final_counts,
            "old-generation counts remain readable"
        );
        ensure!(errors(&pool, SESSION).await?.is_null());
        ensure!(errors(&pool, OTHER).await?.is_null());
        Ok(())
    })
}

#[test]
fn held_row_expires_inside_the_transaction_and_frees_the_slot_for_another_session() -> Result<()> {
    with_hook_database(async |pool| {
        seed(&pool).await?;
        let writer = writer_with_deadline(&pool, 1, 1_000)?;
        let mut client = pool.get().await?;
        let holder = lock_session_variables(&mut client).await?;
        let blocked = writer
            .offer(
                failure(&pool, SESSION, "held"),
                FailureKind::Evaluation(DriverError::SeamUnavailable),
            )
            .context("the failure for the held row is accepted")?;
        wait_for_row_lock(&holder).await?;
        settle(blocked).await?;
        let waiting: bool = holder
            .query_one(
                "SELECT EXISTS (SELECT FROM pg_locks
             WHERE NOT granted AND pg_backend_pid() = ANY (pg_blocking_pids(pid)))",
                &[],
            )
            .await?
            .get(0);
        ensure!(
            !waiting,
            "the database lock wait ends before the completion receipt"
        );
        ensure!(
            writer.counts()
                == FailureLossCounts {
                    expiry: 1,
                    ..Default::default()
                }
        );
        let other = writer
            .offer(failure(&pool, OTHER, "other"), FailureKind::Elapsed)
            .context("another session can use the released writer slot")?;
        settle(other).await?;
        holder.rollback().await?;
        drop(client);
        let recorded = errors(&pool, OTHER).await?;
        ensure!(recorded.as_array().is_some_and(|rows| rows.len() == 1));
        ensure!(recorded[0]["target_key"] == json!("other"));
        ensure!(recorded[0]["count"] == json!(1));
        ensure!(errors(&pool, SESSION).await?.is_null());
        Ok(())
    })
}

#[test]
fn exhausted_serve_pool_counts_expiry_with_no_record() -> Result<()> {
    with_hook_database(async |pool| {
        seed(&pool).await?;
        let writer = writer_with_deadline(&pool, 1, 250)?;
        let one = pool.get().await?;
        let two = pool.get().await?;
        let expired = writer
            .offer(
                failure(&pool, SESSION, "pool-exhausted"),
                FailureKind::Elapsed,
            )
            .context("an exhausted pool does not refuse admission to the writer queue")?;
        settle(expired).await?;
        ensure!(
            writer.counts()
                == FailureLossCounts {
                    expiry: 1,
                    ..Default::default()
                }
        );
        drop((one, two));
        ensure!(errors(&pool, SESSION).await?.is_null());
        Ok(())
    })
}

#[test]
fn old_queue_cannot_write_through_a_new_generation_fence() -> Result<()> {
    with_hook_database(async |pool| {
        seed(&pool).await?;
        let old = writer(&pool, 1)?;
        let gate = Arc::new(Gate::default());
        gate.install(&old);
        let mut first = old
            .offer(failure(&pool, SESSION, "old-active"), FailureKind::Elapsed)
            .context("the old active failure is accepted")?;
        gate.wait_for_first(&mut first).await?;
        let pending = old
            .offer(failure(&pool, OTHER, "old-pending"), FailureKind::Elapsed)
            .context("the old pending failure is accepted")?;
        pool.get().await?.batch_execute(&format!(
            "UPDATE deployment_runtime SET deployment_token = '{NEXT_GENERATION}', fencing_epoch = 2"
        )).await?;
        pool.rebind_fence(WriteFence::new(NEXT_GENERATION, 2));
        let current = writer(&pool, 1)?;
        gate.release.notify_one();
        settle(first).await?;
        settle(pending).await?;
        let current_job = current
            .offer(failure(&pool, OTHER, "current"), FailureKind::Elapsed)
            .context("the current generation accepts its own failure")?;
        settle(current_job).await?;
        ensure!(errors(&pool, SESSION).await?.is_null());
        let rows = errors(&pool, OTHER).await?;
        ensure!(rows.as_array().is_some_and(|rows| rows.len() == 1));
        ensure!(rows[0]["target_key"] == json!("current"));
        ensure!(
            old.counts()
                == FailureLossCounts {
                    shutdown: 2,
                    ..Default::default()
                }
        );
        ensure!(current.counts() == FailureLossCounts::default());
        Ok(())
    })
}

#[test]
fn a_one_connection_serve_pool_is_refused_before_workers_start() {
    let error = writer_permit_count(1).expect_err("the serve pool needs an audit checkout");
    assert_eq!(error, FailureWriterPoolSize { max_size: 1 });
    assert_eq!(
        error.to_string(),
        "Native pre-dispatch failure writer requires a serve pool of at least two connections (max_size=1)"
    );
    assert_eq!(writer_permit_count(2), Ok(1));
}

fn m2_writer(pool: &Arc<Pool>, writers: usize, queue_capacity: usize) -> Result<FailureWriter> {
    Ok(FailureWriter::new(
        Arc::clone(pool),
        FailureWriterSettings {
            writers,
            queue_capacity,
            deadline: Duration::from_secs(2),
        },
    )?)
}

async fn wait_for_jobs(writer: &FailureWriter, expected: (usize, usize)) -> Result<()> {
    tokio::time::timeout(WAIT, async {
        while writer.job_counts() != expected {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .context("the writer did not reach the expected active and pending counts")
}

#[test]
fn permit_wait_expires_and_cancels_before_a_checkout() -> Result<()> {
    with_hook_database(async |pool| {
        seed(&pool).await?;
        let writer = m2_writer(&pool, 1, 1)?;
        let held = writer.shared.permits.try_acquire()?;
        let before = pool.status();
        let (done, _) = oneshot::channel();
        let mut job = Job {
            failure: failure(&pool, SESSION, "permit-wait"),
            kind: FailureKind::Elapsed,
            not_after: Instant::now() + WAIT,
            done,
        };
        let mut waiting = Box::pin(writer.shared.persist(&job));
        std::future::poll_fn(|cx| {
            assert!(waiting.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        drop(waiting);
        ensure!(writer.shared.permits.available_permits() == 0);

        job.not_after = Instant::now() + Duration::from_millis(40);
        let result = tokio::time::timeout(Duration::from_millis(300), writer.shared.persist(&job))
            .await
            .context("the original permit-wait deadline bounds persistence")?;
        ensure!(matches!(result, Some(Loss::Expiry)));
        ensure!(Instant::now() >= job.not_after);
        let after = pool.status();
        ensure!(
            (after.size, after.available, after.waiting)
                == (before.size, before.available, before.waiting)
        );
        drop(held);
        let restored = writer.shared.permits.try_acquire()?;
        drop(restored);
        ensure!(errors(&pool, SESSION).await?.is_null());
        Ok(())
    })
}

#[test]
fn four_writer_jobs_are_active_while_only_one_may_use_the_pool() -> Result<()> {
    with_hook_database(async |pool| {
        seed(&pool).await?;
        let writer = m2_writer(&pool, 4, 1)?;
        let held = writer.shared.permits.try_acquire()?;
        let mut receipts = Vec::new();
        for index in 0..5 {
            receipts.push(
                writer
                    .offer(
                        failure(&pool, SESSION, &format!("failure-{index}")),
                        FailureKind::Elapsed,
                    )
                    .context("the failure is accepted without eviction")?,
            );
            if index < 4 {
                wait_for_jobs(&writer, (index + 1, 0)).await?;
            }
        }
        ensure!(writer.job_counts() == (4, 1));
        ensure!(writer.counts() == FailureLossCounts::default());
        ensure!(errors(&pool, SESSION).await?.is_null());
        drop(held);
        for receipt in receipts {
            settle(receipt).await?;
        }
        let recorded = errors(&pool, SESSION).await?;
        let rows = recorded.as_array().context("each job recorded a failure")?;
        ensure!(rows.len() == 5);
        for index in 0..5 {
            let target = json!(format!("failure-{index}"));
            ensure!(
                rows.iter()
                    .any(|row| row["target_key"] == target && row["count"] == json!(1))
            );
        }
        ensure!(writer.job_counts() == (0, 0));
        ensure!(writer.counts() == FailureLossCounts::default());
        Ok(())
    })
}

#[test]
fn ordinary_reply_keeps_its_cutoff_while_its_own_job_waits_for_a_permit() -> Result<()> {
    with_hook_database(async |pool| {
        seed(&pool).await?;
        let writer = m2_writer(&pool, 2, 1)?;
        let held = writer.shared.permits.try_acquire()?;
        let first = writer
            .offer(failure(&pool, SESSION, "earlier"), FailureKind::Elapsed)
            .context("earlier job accepted")?;
        wait_for_jobs(&writer, (1, 0)).await?;
        let own = writer
            .offer(
                failure(&pool, OTHER, "own"),
                FailureKind::Evaluation(DriverError::SeamUnavailable),
            )
            .context("own job accepted")?;
        wait_for_jobs(&writer, (2, 0)).await?;
        let reply = failure_reply();
        let cutoff = Instant::now() + Duration::from_millis(75);
        let margin = Duration::from_millis(175);
        let returned = tokio::time::timeout_at(
            cutoff + margin,
            writer.settle_reply(Some(own), cutoff, reply.clone()),
        )
        .await
        .context("ordinary reply exceeded the cutoff by more than 175 ms")?;
        ensure!(Instant::now() >= cutoff);
        ensure!(Instant::now() <= cutoff + margin);
        ensure!(returned == reply);
        ensure!(writer.job_counts() == (2, 0));
        ensure!(errors(&pool, OTHER).await?.is_null());
        drop(held);
        settle(first).await?;
        wait_for_jobs(&writer, (0, 0)).await?;
        let recorded = errors(&pool, OTHER).await?;
        ensure!(recorded.as_array().is_some_and(|rows| rows.len() == 1));
        ensure!(recorded[0]["target_key"] == json!("own"));
        ensure!(recorded[0]["count"] == json!(1));
        Ok(())
    })
}

#[test]
fn audit_elapsed_cutoff_and_cap_complete_while_writer_capacity_is_held() -> Result<()> {
    use gobby_workflows::engine::native_driver::{BlockAuditRow, DriverStore, HubDriverStore};

    with_hook_database(async |pool| {
        seed(&pool).await?;
        let writer = Arc::new(m2_writer(&pool, 1, 2)?);
        let held = writer.shared.permits.try_acquire()?;
        let checkout = pool.get().await?;
        let reply = failure_reply();
        let first = writer
            .offer(failure(&pool, SESSION, "active"), FailureKind::Elapsed)
            .context("initial job accepted")?;
        wait_for_jobs(&writer, (1, 0)).await?;
        let budget = Duration::from_millis(500);
        let audit = BlockAuditRow {
            rule_name: "proxy-evaluation-failure",
            condition: None,
            reason: "Workflow evaluation failed: SeamUnavailable",
        };
        tokio::time::timeout(
            budget,
            HubDriverStore::new(&pool).audit(OTHER, "-", "fixture-tool:service", &[audit]),
        )
        .await
        .context("gateway failure audit exceeded its budget with the writer bound held")?;
        let audits: i64 = tokio::time::timeout(budget, async {
            pool.get()
                .await?
                .query_one("SELECT count(*) FROM workflow_audit_log WHERE session_id = $1 AND rule_id = 'proxy-evaluation-failure'", &[&OTHER])
                .await
                .map(|row| row.get(0))
                .map_err(anyhow::Error::from)
        })
        .await??;
        ensure!(audits == 1);

        let elapsed = writer
            .offer(failure(&pool, OTHER, "elapsed"), FailureKind::Elapsed)
            .context("elapsed job accepted")?;
        let returned = tokio::time::timeout(
            budget,
            writer.settle_reply(Some(elapsed), Instant::now(), reply.clone()),
        )
        .await?;
        ensure!(returned == reply);

        let attempt = Arc::new(FailureAttempt::new(Arc::clone(&writer)));
        attempt.receipt.arm(failure(&pool, OTHER, "cutoff"));
        tokio::time::timeout(
            budget,
            crate::mcp::assert_known_cutoff_wire(attempt, &reply),
        )
        .await??;

        let cap = writer.offer(failure(&pool, OTHER, "cap"), FailureKind::Elapsed);
        ensure!(cap.is_none());
        let returned = tokio::time::timeout(
            budget,
            writer.settle_reply(cap, Instant::now() + WAIT, reply.clone()),
        )
        .await?;
        ensure!(returned == reply);
        ensure!(writer.job_counts() == (1, 2));
        ensure!(
            writer.counts()
                == FailureLossCounts {
                    cap: 1,
                    ..Default::default()
                }
        );
        drop(checkout);
        drop(held);
        settle(first).await?;
        wait_for_jobs(&writer, (0, 0)).await?;
        Ok(())
    })
}

#[test]
fn canceling_a_writer_after_checkout_releases_its_permit_without_writing() -> Result<()> {
    with_hook_database(async |pool| {
        seed(&pool).await?;
        let writer = m2_writer(&pool, 1, 1)?;
        let mut client = pool.get().await?;
        let holder = lock_session_variables(&mut client).await?;
        let (done, mut settled) = oneshot::channel();
        let job = Job {
            failure: failure(&pool, SESSION, "canceled-after-checkout"),
            kind: FailureKind::Elapsed,
            not_after: Instant::now() + Duration::from_secs(3),
            done,
        };
        let mut writing = Box::pin(writer.shared.persist(&job));
        tokio::select! {
            result = wait_for_row_lock(&holder) => result?,
            _ = &mut writing => anyhow::bail!("the writer settled before reaching the held row"),
        }
        ensure!(writer.shared.permits.available_permits() == 0);
        ensure!(pool.status().available == 0);

        drop(writing);
        ensure!(writer.shared.permits.available_permits() == 1);
        tokio::time::timeout_at(job.not_after + Duration::from_secs(1), async {
            let mut checks = tokio::time::interval(Duration::from_millis(10));
            loop {
                checks.tick().await;
                let waiting: bool = holder
                    .query_one(
                        "SELECT EXISTS (SELECT FROM pg_locks
                         WHERE NOT granted AND pg_backend_pid() = ANY (pg_blocking_pids(pid)))",
                        &[],
                    )
                    .await?
                    .get(0);
                if !waiting {
                    break Ok::<_, tokio_postgres::Error>(());
                }
            }
        })
        .await
        .context("the canceled write still waits after its statement deadline")??;

        let replacement = tokio::time::timeout(WAIT, pool.get()).await??;
        drop(replacement);
        ensure!(pool.status().available == 1);
        holder.rollback().await?;
        drop(client);
        ensure!(pool.status().available == 2);
        ensure!(errors(&pool, SESSION).await?.is_null());
        ensure!(matches!(
            settled.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        drop(job);
        ensure!(matches!(
            settled.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        ));
        Ok(())
    })
}

#[test]
fn unclassified_persistence_error_counts_one_failed_loss_without_a_record() -> Result<()> {
    with_hook_database_on_prepared(
        &mut tokio::runtime::Builder::new_current_thread(),
        |database_url| {
            let mut owner = connect_readwrite_without_grant(database_url)?;
            owner.batch_execute(
                "ALTER TABLE session_variables ADD CONSTRAINT fixture_reject_failure_record
                 CHECK (variables = '{}'::jsonb) NOT VALID",
            )?;
            Ok(())
        },
        async |pool| {
            seed(&pool).await?;
            let writer = writer(&pool, 1)?;
            let receipt = writer
                .offer(
                    failure(&pool, SESSION, "check-violation"),
                    FailureKind::Elapsed,
                )
                .context("the failure is accepted before the synthetic server error")?;
            tokio::time::timeout(WAIT, receipt)
                .await
                .context("the accepted job has no settlement")?
                .context("done dropped unsent")?;
            ensure!(errors(&pool, SESSION).await?.is_null());
            let counts = writer.counts();
            ensure!(
                counts
                    == FailureLossCounts {
                        failed: 1,
                        ..Default::default()
                    },
                "expected exactly one failed loss, got {counts:?}"
            );
            Ok(())
        },
    )
}
