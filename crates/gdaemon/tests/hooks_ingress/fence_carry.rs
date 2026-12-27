//! RED 5163: a running hook keeps the write fence its request was admitted under, and a hook
//! whose guarded write was refused because authority ended is answered as a retry and kept for
//! replay, never finalized.
//!
//! A synthetic hook writes through the serve pool before and after a gate. While it waits, the
//! test revokes the pool's fence (a lifetime ends, the epoch unchanged), raises the epoch (a new
//! lifetime owns the hub), or rebinds the pool to the raised epoch (the lease is reacquired).
//! Each write records the epoch it committed under. Hub-backed: without DATABASE_URL naming the
//! isolated test hub each row prints a skip line.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::Response;
use gobby_core::family::{ConfigEpoch, Extensions as ContextExtensions};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_core::session_credential::SessionCredential;
use gobby_core::write_fence::WriteFence;
use gobby_daemon::front_door::FrontDoor;
use gobby_ingress::adapter_execution::{
    AdapterExecution, AdapterExecutionError, AdapterExecutionPort, AdapterOutcome,
    AdmittedDelivery, AnswerHold, PendingHold,
};
use gobby_ingress::{Door, Replay, ReplayOutcome};
use serde_json::{Map, Value, json};
use tokio::sync::Notify;
use tokio_postgres::NoTls;
use uuid::Uuid;

use super::{
    BOUND, DoorParts, HUB_MACHINE_ID, Home, PEER, door_with, envelope, hook_post, live_post,
    observe, unkeyed_resolver,
};

#[path = "fence_carry/lost_lease.rs"]
mod lost_lease;

/// The deployment whose fence the serve pool is armed with.
const TOKEN: &str = "fencecarry000001";
const SESSION: &str = "synthetic-fence-carry-session";
const VERDICT_HEADER: &str = "x-gobby-hook-verdict";

/// One hub-backed row: the run database, its serve pool armed at epoch 1, and an admin client.
struct Hub {
    _run: gobby_test_support::database::RunDatabase,
    url: String,
    /// The fence of the lease the pool was opened under.
    fence: WriteFence,
    pool: Arc<Pool>,
}

impl Hub {
    /// Fails without the isolated test hub: these rows never skip. The seed runs outside
    /// `runtime`; the pool is built in it.
    fn open(runtime: &tokio::runtime::Runtime) -> Self {
        let run = crate::fixture_database::ready_database()
            .expect("set DATABASE_URL to the isolated test hub");
        let url = run.url().to_owned();
        let mut client = connect_readwrite_without_grant(&url).expect("connect the run database");
        client
            .batch_execute(
                "CREATE TABLE fence_carry_writes (id text PRIMARY KEY, epoch bigint NOT NULL)",
            )
            .expect("the write table");
        client
            .execute(
                "INSERT INTO deployment_runtime \
                 (deployment_token, fencing_epoch, grant_signing_secret) \
                 VALUES ($1, 1, 'fixture-signing-placeholder')",
                &[&TOKEN],
            )
            .expect("the deployment row");
        let _entered = runtime.enter();
        let fence = WriteFence::new(TOKEN, 1);
        let pool = Pool::build(
            &url,
            PoolSettings {
                max_size: 4,
                application_name: "gobby-gdaemon-fence-carry-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .expect("the serve pool")
        .with_fence(fence.clone());
        Self {
            _run: run,
            url,
            fence,
            pool: Arc::new(pool),
        }
    }

    async fn admin(&self) -> tokio_postgres::Client {
        let (client, connection) = tokio_postgres::connect(&self.url, NoTls)
            .await
            .expect("the admin connection");
        tokio::spawn(connection);
        client
    }

    /// A new lifetime takes the hub: the epoch rises to `epoch`.
    async fn raise(&self, epoch: i64) {
        self.admin()
            .await
            .execute(
                "UPDATE deployment_runtime SET fencing_epoch = $1 WHERE deployment_token = $2",
                &[&epoch, &TOKEN],
            )
            .await
            .expect("raise the epoch");
    }

    /// The lease is reacquired: the epoch rises and the serve pool is bound to it.
    async fn reacquire(&self, epoch: i64) {
        self.raise(epoch).await;
        self.pool.rebind_fence(WriteFence::new(TOKEN, epoch));
    }

    /// Every committed write and the epoch it committed under, by id.
    async fn written(&self) -> Vec<(String, i64)> {
        self.admin()
            .await
            .query("SELECT id, epoch FROM fence_carry_writes ORDER BY id", &[])
            .await
            .expect("the writes")
            .iter()
            .map(|row| (row.get(0), row.get(1)))
            .collect()
    }

    /// The hooks-Native door over this hub's serve pool, its adapter `hook`.
    fn door(&self, home: &Path, hook: &Arc<FencedHook>, timeout: f64) -> FrontDoor {
        let mut extensions = ContextExtensions::new();
        extensions.insert(AdapterExecutionPort(
            Arc::clone(hook) as Arc<dyn AdapterExecution>
        ));
        let Value::Object(values) = json!({"hooks.adapter_timeout": timeout}) else {
            unreachable!("an object literal");
        };
        door_with(
            home,
            unkeyed_resolver(),
            DoorParts {
                serve_pool: Some(Arc::clone(&self.pool)),
                extensions,
                config: Some(ConfigEpoch {
                    revision: 1,
                    active_values: Arc::new(values),
                }),
            },
        )
    }
}

/// One guarded write through `pool`, recording the epoch it commits under.
async fn write(pool: &Pool, id: &str) -> Result<(), TransactionError> {
    pool.transaction(None, async |txn| {
        txn.execute(
            "INSERT INTO fence_carry_writes (id, epoch) \
             SELECT $1, fencing_epoch FROM deployment_runtime WHERE deployment_token = $2",
            &[&id, &TOKEN],
        )
        .await
    })
    .await
    .map(drop)
}

/// What one run of the hook does after its first write.
enum Act {
    /// Writes once more and answers `continue`, whatever the write did: a refused rule-store
    /// write the pass turned into an allow, or an audit write it ignores.
    Swallow,
    /// Writes once more and answers a safety block when the write fails, else an evaluated
    /// allow: a live decision whose rule pass failed closed.
    BlockOnError,
    /// Writes once more, then reports a rule evaluation timeout.
    EvaluationTimeout,
    /// Writes once more, then runs past every deadline.
    Stall,
    /// Answers `continue` with this hold, which writes once the test opens it.
    Held(Arc<WritingHold>),
    /// Writes once more and answers `continue` with a minted session credential, as a session
    /// claim settled after the refusal would.
    Minted,
    /// Writes once, ungated, and answers `continue`.
    Plain,
    /// Waits before its only write, then answers `continue`.
    WriteLate,
}

/// A hook that writes under the serve pool's fence. Gated acts write once, signal `started`, wait
/// for `release`, then follow their act.
struct FencedHook {
    pool: Arc<Pool>,
    runs: AtomicUsize,
    script: Mutex<VecDeque<Act>>,
    started: Notify,
    release: Notify,
}

impl FencedHook {
    fn new(hub: &Hub, acts: impl IntoIterator<Item = Act>) -> Arc<Self> {
        Arc::new(Self {
            pool: Arc::clone(&hub.pool),
            runs: AtomicUsize::new(0),
            script: Mutex::new(acts.into_iter().collect()),
            started: Notify::new(),
            release: Notify::new(),
        })
    }

    fn runs(&self) -> usize {
        self.runs.load(Ordering::SeqCst)
    }

    async fn wait_started(&self) {
        tokio::time::timeout(BOUND, self.started.notified())
            .await
            .expect("the hook never started");
    }

    fn open(&self) {
        self.release.notify_one();
    }
}

fn answer(response: Value, evaluated: bool) -> AdapterOutcome {
    let Value::Object(response) = response else {
        unreachable!("an object literal");
    };
    AdapterOutcome {
        response,
        evaluated,
        credential: None,
        hold: None,
        notice: None,
    }
}

fn allow() -> AdapterOutcome {
    answer(json!({"continue": true}), true)
}

fn safety_block() -> AdapterOutcome {
    answer(
        json!({"hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "deny",
            "permissionDecisionReason": "synthetic rule store failure",
        }}),
        true,
    )
}

impl AdapterExecution for FencedHook {
    fn execute(
        &self,
        _delivery: AdmittedDelivery,
    ) -> BoxFut<'_, Result<AdapterOutcome, AdapterExecutionError>> {
        let run = self.runs.fetch_add(1, Ordering::SeqCst) + 1;
        let act = self
            .script
            .lock()
            .expect("the script")
            .pop_front()
            .unwrap_or(Act::Plain);
        Box::pin(async move {
            if matches!(act, Act::WriteLate) {
                self.started.notify_one();
                self.release.notified().await;
                let _ = write(&self.pool, &format!("{run}-late")).await;
                return Ok(allow());
            }
            let before = write(&self.pool, &format!("{run}-before")).await;
            let gated = match act {
                Act::Plain => return Ok(allow()),
                Act::Held(hold) => {
                    let mut outcome = allow();
                    outcome.hold = Some(PendingHold(hold));
                    return Ok(outcome);
                }
                gated => gated,
            };
            assert!(before.is_ok(), "the admitted write commits: {before:?}");
            self.started.notify_one();
            self.release.notified().await;
            let after = write(&self.pool, &format!("{run}-after")).await;
            match gated {
                Act::BlockOnError if after.is_err() => Ok(safety_block()),
                Act::EvaluationTimeout => Err(AdapterExecutionError::EvaluationTimedOut {
                    message: "synthetic rule evaluation timeout".into(),
                }),
                Act::Stall => {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    Ok(allow())
                }
                Act::Minted => {
                    let mut outcome = allow();
                    outcome.credential = Some(SessionCredential {
                        token: "synthetic-minted-token".into(),
                        session_id: "5b6c7d8e-9f00-4a1b-8c2d-3e4f5a6b7c8d".into(),
                        project_id: "6c7d8e9f-0a11-4b2c-9d3e-4f5a6b7c8d9e".into(),
                        provider_session_id: SESSION.into(),
                    });
                    Ok(outcome)
                }
                _ => Ok(allow()),
            }
        })
    }
}

/// A held answer that writes once the test opens it, then keeps the answer.
struct WritingHold {
    pool: Arc<Pool>,
    started: Notify,
    release: Notify,
    pause_inside_write: bool,
}

impl AnswerHold for WritingHold {
    fn hold<'a>(
        &'a self,
        _response: &'a Map<String, Value>,
    ) -> BoxFut<'a, Result<Option<Map<String, Value>>, AdapterExecutionError>> {
        Box::pin(async move {
            if self.pause_inside_write {
                self.pool
                    .transaction(None, async |txn| {
                        txn.execute(
                            "INSERT INTO fence_carry_writes (id, epoch) VALUES ('held', 1)",
                            &[],
                        )
                        .await?;
                        self.started.notify_one();
                        self.release.notified().await;
                        Ok::<_, TransactionError>(())
                    })
                    .await
                    .expect("the hold commits under the captured lease");
            } else {
                self.started.notify_one();
                self.release.notified().await;
                let _ignored = write(&self.pool, "held").await;
            }
            Ok(None)
        })
    }
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("a runtime")
}

fn peer() -> SocketAddr {
    PEER.parse().expect("the peer address")
}

fn retry(kind: &str) -> Value {
    json!({"status": 503, "body": {"status": "retry", "retry_kind": kind}})
}

fn allowed() -> Value {
    json!({"status": 200, "body": {"continue": true}})
}

/// The envelope's marker status: `None` once its claim is released.
async fn marker(home: &Home, id: &str) -> Option<Value> {
    let marker = home.ledger().marker(id).await.expect("the marker read");
    marker.map(|marker| marker["status"].clone())
}

/// Status, body and verdict header of one live answer.
async fn verdict(response: Response<Body>) -> Value {
    let header = response
        .headers()
        .get(VERDICT_HEADER)
        .map(|value| json!(value.to_str().expect("an ASCII verdict header")));
    let mut observed = observe(response).await;
    observed["verdict"] = header.unwrap_or(Value::Null);
    observed
}

fn written(rows: &[(&str, i64)]) -> Vec<(String, i64)> {
    rows.iter()
        .map(|(id, epoch)| ((*id).to_owned(), *epoch))
        .collect()
}

/// Posts `id` as a Notification on a task, so the test can act while the hook runs.
fn post(door: &Arc<FrontDoor>, id: &str) -> tokio::task::JoinHandle<Value> {
    let (door, id) = (Arc::clone(door), id.to_owned());
    tokio::spawn(async move {
        let body = envelope(HUB_MACHINE_ID, json!("Notification"));
        observe(
            door.handle(hook_post(&id, &body, None), peer(), false)
                .await,
        )
        .await
    })
}

/// Posts a live BeforeTool decision on a task.
fn decide(door: &Arc<FrontDoor>, live_id: &str) -> tokio::task::JoinHandle<Value> {
    let (door, live_id) = (Arc::clone(door), live_id.to_owned());
    tokio::spawn(async move {
        let body = envelope(HUB_MACHINE_ID, json!("PreToolUse"));
        verdict(
            door.handle(live_post(&live_id, &body, SESSION), peer(), false)
                .await,
        )
        .await
    })
}

async fn ended(task: tokio::task::JoinHandle<Value>) -> Value {
    tokio::time::timeout(BOUND, task)
        .await
        .expect("the request never ended")
        .expect("the request panicked")
}

/// F1: the fence revoked while a hook runs, the epoch unchanged. Its later write commits under
/// the admitted epoch, and the hook is answered and finalized. RED: the write is refused.
#[test]
fn a_revoked_fence_keeps_the_running_hooks_admitted_epoch() {
    let runtime = runtime();
    let hub = Hub::open(&runtime);
    let home = Home::new(Some(HUB_MACHINE_ID));
    runtime.block_on(async {
        let hook = FencedHook::new(&hub, [Act::Swallow]);
        let door = Arc::new(hub.door(&home.path, &hook, 5.0));
        let id = "n-1767225600000-fence-carry-revoked";

        let request = post(&door, id);
        hook.wait_started().await;
        hub.pool.revoke_fence();
        hook.open();

        assert_eq!(ended(request).await, allowed());
        assert_eq!(marker(&home, id).await, Some(json!("processed")));
        assert_eq!(
            hub.written().await,
            written(&[("1-after", 1), ("1-before", 1)]),
            "the admitted hook's later write commits under epoch 1"
        );
    });
}

/// F2 and F6: the epoch raised while a hook runs. The hook ignores its refused write, yet the
/// door answers the retry `authority_ended`, releases the claim, and a redelivery under the new
/// lifetime runs the hook again. RED: 200, finalized, and the redelivery is answered from the
/// marker without a run.
#[test]
fn a_risen_epoch_answers_a_retry_and_keeps_the_hook_for_redelivery() {
    let runtime = runtime();
    let hub = Hub::open(&runtime);
    let home = Home::new(Some(HUB_MACHINE_ID));
    runtime.block_on(async {
        let hook = FencedHook::new(&hub, [Act::Swallow, Act::Plain]);
        let door = Arc::new(hub.door(&home.path, &hook, 5.0));
        let id = "n-1767225600000-fence-carry-raised";

        let request = post(&door, id);
        hook.wait_started().await;
        hub.raise(2).await;
        hook.open();
        let first = ended(request).await;
        let released = marker(&home, id).await;
        hub.pool.rebind_fence(WriteFence::new(TOKEN, 2));
        let second = ended(post(&door, id)).await;

        assert_eq!(first, retry("authority_ended"));
        assert_eq!(released, None, "the claim is released");
        assert_eq!(second, allowed());
        assert_eq!(hook.runs(), 2, "the redelivery ran the hook again");
        assert_eq!(
            hub.written().await,
            written(&[("1-before", 1), ("2-before", 2)]),
            "the refused write never lands"
        );
    });
}

/// F3: the epoch raised while a live BeforeTool decision runs, its rule pass failing closed.
/// The door answers the retry with no verdict header, so no allow and no stale block reach the
/// tool. RED: the block is answered 200 with the verdict header.
#[test]
fn a_live_decision_under_a_risen_epoch_answers_a_retry_without_a_verdict() {
    let runtime = runtime();
    let hub = Hub::open(&runtime);
    let home = Home::new(Some(HUB_MACHINE_ID));
    runtime.block_on(async {
        let hook = FencedHook::new(&hub, [Act::BlockOnError]);
        let door = Arc::new(hub.door(&home.path, &hook, 5.0));

        let request = decide(&door, "2d7e5b80-4c93-4fa0-b132-5e7d9c4f6a83");
        hook.wait_started().await;
        hub.raise(2).await;
        hook.open();

        let mut expected = retry("authority_ended");
        expected["verdict"] = Value::Null;
        assert_eq!(ended(request).await, expected);
    });
}

/// F4: the fence revoked while a live BeforeTool decision runs, the epoch unchanged. Its write
/// commits, so the real verdict is answered. RED: the refused write fails closed into a block.
#[test]
fn a_live_decision_under_a_revoked_fence_answers_its_real_verdict() {
    let runtime = runtime();
    let hub = Hub::open(&runtime);
    let home = Home::new(Some(HUB_MACHINE_ID));
    runtime.block_on(async {
        let hook = FencedHook::new(&hub, [Act::BlockOnError]);
        let door = Arc::new(hub.door(&home.path, &hook, 5.0));

        let request = decide(&door, "3e8f6c91-5da4-4ab1-8243-6f8eae5a7b94");
        hook.wait_started().await;
        hub.pool.revoke_fence();
        hook.open();

        let mut expected = allowed();
        expected["verdict"] = json!("evaluated");
        assert_eq!(ended(request).await, expected);
    });
}

/// F5: the lease reacquired while a hook runs. Its later write never lands under the new epoch;
/// the hook is answered as a retry and stays replayable. RED: the write commits under epoch 2.
#[test]
fn a_reacquired_lease_lends_the_running_hook_no_new_epoch() {
    let runtime = runtime();
    let hub = Hub::open(&runtime);
    let home = Home::new(Some(HUB_MACHINE_ID));
    runtime.block_on(async {
        let hook = FencedHook::new(&hub, [Act::Swallow]);
        let door = Arc::new(hub.door(&home.path, &hook, 5.0));
        let id = "n-1767225600000-fence-carry-reacquired";

        let request = post(&door, id);
        hook.wait_started().await;
        hub.pool.revoke_fence();
        hub.reacquire(2).await;
        hook.open();

        assert_eq!(ended(request).await, retry("authority_ended"));
        assert_eq!(
            marker(&home, id).await,
            None,
            "the envelope stays replayable"
        );
        assert_eq!(
            hub.written().await,
            written(&[("1-before", 1)]),
            "nothing lands under epoch 2"
        );
    });
}

/// F7: the epoch raised after the request timed out, while its worker still runs. The late
/// finalizer releases the claim instead of recording the answer. RED: the answer is recorded.
#[test]
fn a_late_worker_under_a_risen_epoch_releases_its_claim() {
    let runtime = runtime();
    let hub = Hub::open(&runtime);
    let home = Home::new(Some(HUB_MACHINE_ID));
    runtime.block_on(async {
        let hook = FencedHook::new(&hub, [Act::Swallow]);
        let door = Arc::new(hub.door(&home.path, &hook, 0.5));
        let id = "n-1767225600000-fence-carry-late";

        let request = post(&door, id);
        hook.wait_started().await;
        assert_eq!(ended(request).await, retry("adapter_timeout"));
        hub.raise(2).await;
        hook.open();
        let settled = tokio::time::timeout(BOUND, async {
            loop {
                let status = marker(&home, id).await;
                if status != Some(json!("processing")) {
                    return status;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the late worker never settled");

        assert_eq!(settled, None, "the late finalizer released the claim");
    });
}

/// F8: the epoch raised while a held answer waits, and the hold's own write is refused. The door
/// answers the retry and finalizes nothing. RED: 200, finalized.
#[test]
fn a_held_answer_under_a_risen_epoch_answers_a_retry() {
    let runtime = runtime();
    let hub = Hub::open(&runtime);
    let home = Home::new(Some(HUB_MACHINE_ID));
    runtime.block_on(async {
        let hold = Arc::new(WritingHold {
            pool: Arc::clone(&hub.pool),
            started: Notify::new(),
            release: Notify::new(),
            pause_inside_write: false,
        });
        let hook = FencedHook::new(&hub, [Act::Held(Arc::clone(&hold))]);
        let door = Arc::new(hub.door(&home.path, &hook, 5.0));
        let id = "n-1767225600000-fence-carry-held";

        let request = post(&door, id);
        tokio::time::timeout(BOUND, hold.started.notified())
            .await
            .expect("the hold never started");
        hub.raise(2).await;
        hold.release.notify_one();

        assert_eq!(ended(request).await, retry("authority_ended"));
        assert_eq!(marker(&home, id).await, None, "nothing is finalized");
    });
}

#[test]
fn a_held_write_keeps_its_captured_database_fence_until_commit() {
    let runtime = runtime();
    let hub = Hub::open(&runtime);
    let home = Home::new(Some(HUB_MACHINE_ID));
    runtime.block_on(async {
        let hold = Arc::new(WritingHold {
            pool: Arc::clone(&hub.pool),
            started: Notify::new(),
            release: Notify::new(),
            pause_inside_write: true,
        });
        let hook = FencedHook::new(&hub, [Act::Held(hold.clone())]);
        let door = Arc::new(hub.door(&home.path, &hook, 5.0));
        let answer = post(&door, "n-1767225600000-fence-carry-lease-order");
        tokio::time::timeout(BOUND, hold.started.notified())
            .await
            .expect("the hold reached its transaction barrier");

        let key = WriteFence::new(TOKEN, 1).key();
        let mut successor = hub.admin().await;
        let promotion = successor
            .transaction()
            .await
            .expect("successor transaction");
        let exclusive = |held: bool| if held { "available" } else { "owned by hold" };
        let available: bool = promotion
            .query_one("SELECT pg_try_advisory_xact_lock($1)", &[&key])
            .await
            .expect("try the lease fence")
            .get(0);
        assert!(
            !available,
            "captured fence is {} before commit",
            exclusive(available)
        );
        assert_eq!(hub.written().await, written(&[("1-before", 1)]));

        hold.release.notify_one();
        assert_eq!(ended(answer).await, allowed());
        let available: bool = promotion
            .query_one("SELECT pg_try_advisory_xact_lock($1)", &[&key])
            .await
            .expect("retry the lease fence")
            .get(0);
        assert!(available, "successor can acquire the fence after COMMIT");
        promotion
            .commit()
            .await
            .expect("release successor's lease fence");
        assert_eq!(
            hub.written().await,
            written(&[("1-before", 1), ("held", 1)])
        );
    });
}

/// F11 (guard): with no refusal the answer and the finalized marker are unchanged.
#[test]
fn a_hook_without_a_refusal_is_answered_as_before() {
    let runtime = runtime();
    let hub = Hub::open(&runtime);
    let home = Home::new(Some(HUB_MACHINE_ID));
    runtime.block_on(async {
        let hook = FencedHook::new(&hub, [Act::Swallow]);
        let door = Arc::new(hub.door(&home.path, &hook, 5.0));
        let id = "n-1767225600000-fence-carry-unrefused";

        let request = post(&door, id);
        hook.wait_started().await;
        hook.open();

        assert_eq!(ended(request).await, allowed());
        assert_eq!(marker(&home, id).await, Some(json!("processed")));
        assert_eq!(
            hub.written().await,
            written(&[("1-after", 1), ("1-before", 1)])
        );
    });
}

/// F12: a live BeforeTool decision whose write was refused, then the request times out. The
/// door answers `authority_ended`, never `adapter_timeout`, on which ghook lets an unspawned
/// seat's tool run. RED: `adapter_timeout`.
#[test]
fn a_refused_live_decision_that_times_out_answers_authority_ended() {
    let runtime = runtime();
    let hub = Hub::open(&runtime);
    let home = Home::new(Some(HUB_MACHINE_ID));
    runtime.block_on(async {
        let hook = FencedHook::new(&hub, [Act::Stall]);
        let door = Arc::new(hub.door(&home.path, &hook, 4.0));

        let request = decide(&door, "4f907da2-6eb5-4bc2-9354-7a9fbf6b8ca5");
        hook.wait_started().await;
        hub.raise(2).await;
        hook.open();

        let mut expected = retry("authority_ended");
        expected["verdict"] = Value::Null;
        assert_eq!(ended(request).await, expected);
    });
}

/// F13: a live BeforeTool decision whose write was refused, then its rule evaluation times out.
/// RED: `adapter_timeout`.
#[test]
fn a_refused_live_decision_whose_evaluation_times_out_answers_authority_ended() {
    let runtime = runtime();
    let hub = Hub::open(&runtime);
    let home = Home::new(Some(HUB_MACHINE_ID));
    runtime.block_on(async {
        let hook = FencedHook::new(&hub, [Act::EvaluationTimeout]);
        let door = Arc::new(hub.door(&home.path, &hook, 5.0));

        let request = decide(&door, "5a018eb3-7fc6-4cd3-a465-8baa0c7c9db6");
        hook.wait_started().await;
        hub.raise(2).await;
        hook.open();

        let mut expected = retry("authority_ended");
        expected["verdict"] = Value::Null;
        assert_eq!(ended(request).await, expected);
    });
}

/// F14: the epoch raised during an inbox replay run inside a capture of the serve pool, as the
/// binding that activates the drain must run it. The replay releases its claim and answers
/// `Failed`, so the drain keeps the file, and the next pass under the new lifetime runs it.
/// RED: `Settled`, finalized, and the next pass runs nothing.
#[test]
fn a_replay_under_a_risen_epoch_is_left_for_the_next_pass() {
    let runtime = runtime();
    let hub = Hub::open(&runtime);
    let home = Home::new(Some(HUB_MACHINE_ID));
    runtime.block_on(async {
        let hook = FencedHook::new(&hub, [Act::Swallow, Act::Plain]);
        let door = Arc::new(Door::default());
        let id = "n-1767225600000-fence-carry-replayed";
        let pass = |door: &Arc<Door>| {
            let (door, hook, ledger) = (Arc::clone(door), Arc::clone(&hook), home.ledger());
            let capture = hub.pool.capture_fence();
            tokio::spawn(capture.scope(async move {
                let body = envelope(HUB_MACHINE_ID, json!("Notification"));
                let replay = Replay {
                    ledger: &ledger,
                    envelope_id: id,
                    envelope: &body,
                    hub: Uuid::parse_str(HUB_MACHINE_ID).expect("the hub UUID"),
                    session: None,
                    timeout: Duration::from_secs(5),
                };
                door.replay(replay, move |delivery| {
                    Box::pin(async move { hook.execute(delivery).await })
                })
                .await
            }))
        };

        let first = pass(&door);
        hook.wait_started().await;
        hub.raise(2).await;
        hook.open();
        let first = tokio::time::timeout(BOUND, first)
            .await
            .expect("the replay never ended")
            .expect("the replay panicked");
        let released = marker(&home, id).await;
        hub.pool.rebind_fence(WriteFence::new(TOKEN, 2));
        let second = tokio::time::timeout(BOUND, pass(&door))
            .await
            .expect("the next pass never ended")
            .expect("the next pass panicked");

        assert_eq!(first, ReplayOutcome::Failed, "the drain keeps the file");
        assert_eq!(released, None, "the claim is released");
        assert_eq!(second, ReplayOutcome::Settled);
        assert_eq!(hook.runs(), 2, "the next pass ran the hook again");
    });
}

/// F15, the credential: a session credential minted after the refusal never leaves the daemon,
/// because the answer is the retry and a retry carries no credential. RED: 200 with the token.
#[test]
fn a_credential_minted_after_a_refusal_is_never_answered() {
    let runtime = runtime();
    let hub = Hub::open(&runtime);
    let home = Home::new(Some(HUB_MACHINE_ID));
    runtime.block_on(async {
        let hook = FencedHook::new(&hub, [Act::Minted]);
        let door = Arc::new(hub.door(&home.path, &hook, 5.0));
        let id = "n-1767225600000-fence-carry-minted";

        let request = post(&door, id);
        hook.wait_started().await;
        hub.raise(2).await;
        hook.open();

        assert_eq!(ended(request).await, retry("authority_ended"));
        assert_eq!(marker(&home, id).await, None);
    });
}
