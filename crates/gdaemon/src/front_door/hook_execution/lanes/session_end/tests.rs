//! RED-A rows for the session-end lane's processor slot: the processor the lane builds, and its
//! transcript mirror over the worker's ops (record.md:8616; the 4044 mirror moved to L5).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context;
use chrono::Utc;
use gobby_agents::attention::AttentionStore;
use gobby_agents::messaging::wake::LiveWakeDispatcher;
use gobby_core::family::{ConfigEpoch, config_channel};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_core::write_fence::WriteFence;
use gobby_ingress::sessions::coordinator::SessionCoordinator;
use gobby_sessions::StatusWorker;
use gobby_sessions::activity_pulse::ActivityPulse;
use gobby_sessions::hook_rows::HookMutationScope;
use gobby_sessions::processor::Processor;
use gobby_sessions::transcript_service::TranscriptHost;
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{GuardMode, check_test_hub, database_url_for_tests};
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};
use uuid::Uuid;

use super::processor_with;
use crate::front_door::hook_execution::lanes::{LaneHandles, Lanes};
use crate::hook_handlers::composer::provider_recovery::RecoveryJobs;
use crate::lifecycle::stop::control::StopControl;
use crate::lifecycle::worker_exchange::ExchangeDriver;
use crate::lifecycle::worker_handshake::{ChannelError, WorkerChannel, WorkerSession};
use crate::lifecycle::worker_ops::{StopFlag, WorkerOpClient, WorkerOps};
use crate::mcp::registry_hook::NativeToolsSlot;
use crate::websocket::broker::{BroadcastBroker, BroadcastBrokerPublisher};

mod ends;

const HUB: &str = "5e5d0000-0000-4000-8000-000000000001";
const USER: &str = "5e5d0000-0000-4000-8000-000000000002";
const PROJECT: &str = "5e5d0000-0000-4000-8000-000000000003";
const SESSION: &str = "5e5d0000-0000-4000-8000-000000000004";
const SENTINEL: &str = "private-worker-text-5e5d";
const MIRROR: &str = "communications.mirror_session_message";
const RETRY: &str = "communications.retry_transcript_deliveries";
const START_OFFSET: &str = "communications.transcript_mirror_start_offset";

fn uuid(text: &str) -> Uuid {
    Uuid::parse_str(text).expect("a fixture uuid")
}

/// One isolated database with the hub machine, a project and a live Claude session whose
/// transcript is `transcript`.
fn database(transcript: &Path) -> anyhow::Result<RunDatabase> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|key| std::env::var(key).ok(), None)?;
    anyhow::ensure!(
        guard.mode == GuardMode::TestHub,
        "use the isolated test hub"
    );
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
    let mut client = connect_readwrite_without_grant(database.url())?;
    client.batch_execute(&format!(
        "INSERT INTO users (id, email, name, password_hash) VALUES
            ('{USER}', 'end-lane@example.invalid', 'Fixture', 'unused');
         INSERT INTO machines (id, owner_user_id) VALUES ('{HUB}', '{USER}');
         INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'end-lane-fixture');"
    ))?;
    let path = transcript.to_str().context("a UTF-8 transcript path")?;
    client.execute(
        "INSERT INTO sessions
            (id, external_id, machine_id, source, project_id, status, session_type,
             created_at, transcript_path)
         VALUES ($1, 'end-lane-live', $2, 'claude', $3, 'active', 'terminal', now(), $4)",
        &[&uuid(SESSION), &uuid(HUB), &uuid(PROJECT), &path],
    )?;
    Ok(database)
}

/// The Gobby home, the user's home and the live transcript under its Claude folder.
struct Homes {
    _dir: tempfile::TempDir,
    home: PathBuf,
    user_home: PathBuf,
    transcript: PathBuf,
}

fn homes() -> anyhow::Result<Homes> {
    let dir = tempfile::tempdir()?;
    let home = dir.path().join("gobby-home");
    let user_home = dir.path().join("user-home");
    let folder = user_home.join(".claude/projects/end-lane");
    std::fs::create_dir_all(&home)?;
    std::fs::create_dir_all(&folder)?;
    let transcript = folder.join(format!("{SESSION}.jsonl"));
    std::fs::write(
        &transcript,
        record("user", "history", "Before registration"),
    )?;
    Ok(Homes {
        _dir: dir,
        home,
        user_home,
        transcript,
    })
}

fn pool(database: &RunDatabase) -> anyhow::Result<Arc<Pool>> {
    Ok(Arc::new(Pool::build(
        database.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-end-lane-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?))
}

fn handles(pool: Arc<Pool>, homes: &Homes) -> LaneHandles {
    let (_publisher, config) = config_channel(ConfigEpoch::unpublished());
    LaneHandles {
        comms_mirror_read: None,
        attached_speech: None,
        transcripts: Arc::new(
            TranscriptHost::new(Arc::clone(&pool), homes.home.clone())
                .with_user_home(homes.user_home.clone()),
        ),
        stop: StopControl::new().0,
        attention: Arc::new(AttentionStore::new(
            Arc::clone(&pool),
            || (Utc::now(), Instant::now()),
            |_| Box::pin(async {}),
        )),
        pool,
        home: homes.home.clone(),
        user_home: homes.user_home.clone(),
        hub: uuid(HUB),
        config,
        publisher: Arc::new(BroadcastBrokerPublisher::new(BroadcastBroker::default())),
        worker_ops: Arc::new(WorkerOps::new(watch::channel(None).1)),
        activity: Arc::new(ActivityPulse::default()),
        tools: Arc::new(NativeToolsSlot::default()),
        status: Arc::new(StatusWorker(Arc::new(|_, _| {}))),
        wake: Arc::new(LiveWakeDispatcher::default()),
        recovery: Arc::new(RecoveryJobs::new()),
        drain: None,
        coordinator: Arc::new(SessionCoordinator::default()),
        hold_open_interactions: None,
        broker: BroadcastBroker::default(),
    }
}

/// One Claude transcript record with a single text block.
fn record(role: &str, id: &str, text: &str) -> String {
    format!(
        "{}\n",
        json!({
            "type": role,
            "timestamp": "2026-01-02T03:04:05Z",
            "message": {"id": id, "role": role, "content": [{"type": "text", "text": text}]},
        })
    )
}

fn append(path: &Path, text: &str) -> anyhow::Result<()> {
    use std::io::Write as _;
    let mut file = std::fs::OpenOptions::new().append(true).open(path)?;
    file.write_all(text.as_bytes())?;
    Ok(())
}

/// A worker that records each request body and answers by op: the mirror floor with `offset`,
/// a delivery lookup with false, and every other op with null. `fail` answers its op with an
/// owner failure whose message is private text.
struct ScriptedWorker {
    seen: mpsc::UnboundedSender<Value>,
    offset: u64,
    fail: Option<&'static str>,
}

impl WorkerChannel for ScriptedWorker {
    async fn exchange(&mut self, request: &[u8], _limit: usize) -> Result<Vec<u8>, ChannelError> {
        let frame: Value = serde_json::from_slice(request).map_err(|_| ChannelError)?;
        let body = frame["body"].clone();
        let op = body["op"].as_str().unwrap_or_default().to_owned();
        let _ = self.seen.send(body);
        let mut reply = json!({
            "protocol_version": frame["protocol_version"],
            "generation": frame["generation"],
            "operation_id": frame["operation_id"],
        });
        if self.fail == Some(op.as_str()) {
            reply["error"] = json!({"code": "op_failed", "message": SENTINEL});
        } else {
            reply["result"] = match op.as_str() {
                START_OFFSET => json!(self.offset),
                "communications.get_transcript_delivery" => json!(false),
                _ => Value::Null,
            };
        }
        serde_json::to_vec(&reply).map_err(|_| ChannelError)
    }
}

struct Worker {
    ops: WorkerOps<ScriptedWorker>,
    seen: mpsc::UnboundedReceiver<Value>,
    _driver: ExchangeDriver,
}

fn worker(fail: Option<&'static str>) -> anyhow::Result<Worker> {
    let (seen_tx, seen) = mpsc::unbounded_channel();
    let channel = ScriptedWorker {
        seen: seen_tx,
        offset: 0,
        fail,
    };
    let (retire, _retires) = mpsc::unbounded_channel();
    let session = WorkerSession::new(1).map_err(|_| anyhow::anyhow!("a nonzero generation"))?;
    let (driver, client) = ExchangeDriver::spawn(channel, session, retire.clone());
    let ops = WorkerOpClient::new(client, driver.generation(), StopFlag::new(), retire);
    Ok(Worker {
        ops: WorkerOps::new(watch::channel(Some(ops)).1),
        seen,
        _driver: driver,
    })
}

impl Worker {
    /// Every request body the worker has seen so far, in order.
    fn take(&mut self) -> Vec<Value> {
        let mut seen = Vec::new();
        while let Ok(body) = self.seen.try_recv() {
            seen.push(body);
        }
        seen
    }
}

fn ops(seen: &[Value]) -> Vec<&str> {
    seen.iter().filter_map(|body| body["op"].as_str()).collect()
}

fn params(body: &Value) -> &Value {
    &body["params"]
}

fn run(test: impl AsyncFnOnce(Homes, Arc<Pool>) -> anyhow::Result<()>) -> anyhow::Result<()> {
    let homes = homes()?;
    let database = database(&homes.transcript)?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = pool(&database)?;
            test(homes, pool).await
        })
}

pub(super) fn with_step_lock_lanes(
    test: impl AsyncFnOnce(
        Arc<Pool>,
        super::services::LaneEnd,
        Uuid,
        HookMutationScope,
    ) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    const DEPLOYMENT: &str = "end-lane-lock-fixture";
    let homes = homes()?;
    let db = database(&homes.transcript)?;
    connect_readwrite_without_grant(db.url())?.execute(
        "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
         VALUES ($1, 1, 'fixture')",
        &[&DEPLOYMENT],
    )?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Pool::build(
                db.url(),
                PoolSettings {
                    max_size: 3,
                    application_name: "gobby-gdaemon-end-locks".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?
            .with_fence(WriteFence::new(DEPLOYMENT, 1));
            let pool = Arc::new(pool);
            let lane = super::services::LaneEnd::new(&handles(Arc::clone(&pool), &homes));
            let scope = HookMutationScope {
                machine_id: uuid(HUB),
                project_id: uuid(PROJECT),
            };
            test(pool, lane, uuid(SESSION), scope).await
        })
}

/// Registers the live session and appends one assistant message closed by a user record.
async fn live_message(processor: &Processor, homes: &Homes) -> anyhow::Result<()> {
    processor
        .register(uuid(SESSION), &homes.transcript, "claude")
        .await
        .map_err(|error| anyhow::anyhow!("register the live session: {error:?}"))?;
    append(
        &homes.transcript,
        &record("assistant", "live", "After registration"),
    )?;
    append(&homes.transcript, &record("user", "live-question", "Next"))?;
    Ok(())
}

#[test]
fn built_lanes_hold_a_processor_that_registers_and_starts_nothing() -> anyhow::Result<()> {
    run(async |homes, pool| {
        let lanes = Lanes::build(handles(pool, &homes), None);
        let processor = lanes
            .processor()
            .context("the end lane fills the processor slot")?;
        assert!(
            !processor.is_running(),
            "building the lanes starts no processor"
        );
        assert_eq!(
            processor.state(uuid(SESSION)),
            None,
            "building the lanes registers no live session"
        );
        Ok(())
    })
}

#[test]
fn processor_mirrors_a_live_message_through_the_worker() -> anyhow::Result<()> {
    run(async |homes, pool| {
        let mut worker = worker(None)?;
        let handles = handles(pool, &homes);
        let processor = processor_with(&handles, worker.ops.clone())
            .context("the end lane builds the processor")?;
        live_message(&processor, &homes).await?;
        for _ in 0..2 {
            processor
                .process(uuid(SESSION), false)
                .await
                .map_err(|error| anyhow::anyhow!("a pass over the live message: {error:?}"))?;
        }
        let seen = worker.take();
        let names = ops(&seen);
        assert!(
            names.contains(&RETRY),
            "a pass retries held deliveries through the worker: {names:?}"
        );
        assert!(
            names.contains(&START_OFFSET),
            "a pass reads the mirror floor through the worker: {names:?}"
        );
        let mirrored: Vec<&Value> = seen
            .iter()
            .filter(|body| body["op"] == MIRROR)
            .map(params)
            .collect();
        let message = format!("{SESSION}-assistant-live");
        assert_eq!(mirrored.len(), 1, "one live message is mirrored: {names:?}");
        assert_eq!(mirrored[0]["session_id"], SESSION);
        assert_eq!(mirrored[0]["message_id"], message.as_str());
        assert_eq!(mirrored[0]["content"], "After registration");
        Ok(())
    })
}

#[test]
fn processor_mirror_owner_failure_fails_the_pass_closed() -> anyhow::Result<()> {
    run(async |homes, pool| {
        let mut worker = worker(Some(START_OFFSET))?;
        let handles = handles(pool, &homes);
        let processor = processor_with(&handles, worker.ops.clone())
            .context("the end lane builds the processor")?;
        live_message(&processor, &homes).await?;
        let error = processor
            .process(uuid(SESSION), false)
            .await
            .expect_err("a failed mirror floor read fails the pass");
        assert!(
            !format!("{error:?}").contains(SENTINEL),
            "the worker's own text stays out of the error"
        );
        let seen = worker.take();
        let names = ops(&seen);
        assert!(
            names.contains(&START_OFFSET),
            "the floor was asked of the worker: {names:?}"
        );
        assert!(
            !names.contains(&MIRROR),
            "nothing is mirrored under an unproved floor: {names:?}"
        );
        Ok(())
    })
}

#[test]
fn processor_without_a_worker_fails_the_pass_closed() -> anyhow::Result<()> {
    run(async |homes, pool| {
        let handles = handles(pool, &homes);
        let absent = WorkerOps::<ScriptedWorker>::new(watch::channel(None).1);
        let processor =
            processor_with(&handles, absent).context("the end lane builds the processor")?;
        live_message(&processor, &homes).await?;
        processor
            .process(uuid(SESSION), false)
            .await
            .expect_err("a pass with no worker fails before it mirrors anything");
        Ok(())
    })
}

/// The read position stays where it was, so the same processor sends the text once a lease is
/// held again.
#[test]
fn a_pass_under_a_lost_lease_mirrors_nothing_and_is_read_again() -> anyhow::Result<()> {
    run(async |homes, pool| {
        const DEPLOYMENT: &str = "endlanefixture01";
        pool.get()
            .await?
            .execute(
                "INSERT INTO deployment_runtime
                     (deployment_token, fencing_epoch, grant_signing_secret)
                 VALUES ($1, 1, 'fixture')",
                &[&DEPLOYMENT],
            )
            .await?;
        let fence = WriteFence::new(DEPLOYMENT, 1);
        pool.rebind_fence(fence.clone());
        let mut worker = worker(None)?;
        let handles = handles(Arc::clone(&pool), &homes);
        let processor = processor_with(&handles, worker.ops.clone())
            .context("the end lane builds the processor")?;
        live_message(&processor, &homes).await?;

        fence.mark_lost();
        let refused = processor.process(uuid(SESSION), false).await;
        let sent = worker.take();
        pool.rebind_fence(WriteFence::new(DEPLOYMENT, 1));
        for _ in 0..2 {
            processor
                .process(uuid(SESSION), false)
                .await
                .map_err(|error| anyhow::anyhow!("a pass under a held lease: {error:?}"))?;
        }

        assert!(refused.is_err(), "a pass under a lost lease fails");
        assert_eq!(ops(&sent), Vec::<&str>::new(), "the lost lease sent an op");
        let seen = worker.take();
        let mirrored = ops(&seen).into_iter().filter(|op| *op == MIRROR).count();
        assert_eq!(mirrored, 1, "the text is mirrored once");
        Ok(())
    })
}
