//! The stop runtime the lane builds: its terminal over the turn composer, the worker
//! handoff and the session's transcript, and the provider resume it queues before it asks the
//! worker to wake the seat.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use anyhow::Context;
use chrono::{DateTime, Utc};
use gobby_agents::attention::AttentionStore;
use gobby_agents::host::{
    AttentionHost, NodeComposer, WakeEffect, WakeRoute, WakeState, WakeTerminal,
};
use gobby_agents::messaging::wake::{LiveWakeDispatcher, WAKE_PROMPT};
use gobby_agents::turn::{QueuedPromptObservation, ResumedTool, TurnEvidence, TurnTransition};
use gobby_core::domain_error::DomainError;
use gobby_core::family::{ConfigEpoch, config_channel};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_ingress::sessions::coordinator::SessionCoordinator;
use gobby_sessions::StatusWorker;
use gobby_sessions::activity_pulse::ActivityPulse;
use gobby_sessions::hook_rows::HookMutationScope;
use gobby_sessions::transcript_service::TranscriptHost;
use gobby_terminals::composer_ledger::BlockReason;
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{GuardMode, check_test_hub, database_url_for_tests};
use gobby_workflows::event::{
    HookEvent, HookEventType, SessionSource, TurnDisposition, WaitKind, WaitResolution,
};
use serde_json::{Map, Value, json};
use time::OffsetDateTime;
use tokio::sync::watch;
use uuid::Uuid;

use super::resume::NativeResume;
use super::*;
use crate::front_door::hook_execution::lanes::{LaneOverrides, Lanes};
use crate::hook_handlers::composer::provider_recovery::{RecoveryJobs, WakeBinding};
use crate::hook_handlers::composer::stop_ports::{NativeStop, StopBinding};
use crate::hook_handlers::stop::{
    RecoveryAttempt, StopPorts, WakeOutcome, resume_provider_failure,
};
use crate::lifecycle::stop::control::StopControl;
use crate::lifecycle::worker_ops::tests::{Answer, Rig, rig};
use crate::mcp::registry_hook::NativeToolsSlot;
use crate::wake_host::NativeWebChatWake;
use crate::websocket::broker::{BroadcastBroker, BroadcastBrokerPublisher};

#[cfg(unix)]
mod lost_lease;
#[cfg(unix)]
mod mirror_targets;

const HUB: Uuid = Uuid::from_u128(0x5709_0000_0000_4000_8000_0000_0000_0001);
const USER: Uuid = Uuid::from_u128(0x5709_0000_0000_4000_8000_0000_0000_0002);
const PROJECT: Uuid = Uuid::from_u128(0x5709_0000_0000_4000_8000_0000_0000_0003);
const SESSION: Uuid = Uuid::from_u128(0x5709_0000_0000_4000_8000_0000_0000_0004);
const JOB: Uuid = Uuid::from_u128(0x5709_0000_0000_4000_8000_0000_0000_0005);
const EXTERNAL: &str = "stop-lane-live";
const GENERATION: i64 = 8;
const PROMPT: &str = "Continue the interrupted work.";
const SUBMIT: &str = "submit_live_wakes";
const POLL: &str = "poll_live_wakes";
/// No admin statement before the case.
const PLAIN: &str = "";

/// The recorder behind both fake ports: each call with the binding it carried.
#[derive(Default)]
struct Recorder(Mutex<Vec<String>>);

impl Recorder {
    fn note(&self, binding: WakeBinding<'_>, call: String) {
        let call = format!("{} {} {call}", binding.session, binding.external_id);
        self.0.lock().unwrap().push(call);
    }

    fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

fn noted(call: &str) -> String {
    format!("{SESSION} {EXTERNAL} {call}")
}

fn unexpected<'a, T>() -> BoxFut<'a, anyhow::Result<T>> {
    Box::pin(async { anyhow::bail!("the stop runtime makes no such turn call") })
}

impl TurnComposer for Recorder {
    fn submitted<'a>(
        &'a self,
        _: WakeBinding<'a>,
        _: DateTime<Utc>,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        unexpected()
    }

    fn queued_submitted<'a>(
        &'a self,
        binding: WakeBinding<'a>,
        consumed_at: DateTime<Utc>,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        self.note(
            binding,
            format!("queued_submitted {}", consumed_at.to_rfc3339()),
        );
        Box::pin(async { Ok(()) })
    }

    fn clear_submit<'a>(
        &'a self,
        _: WakeBinding<'a>,
        _: DateTime<Utc>,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        unexpected()
    }

    fn open_wait<'a>(&'a self, _: WakeBinding<'a>) -> BoxFut<'a, anyhow::Result<()>> {
        unexpected()
    }

    fn close_wait<'a>(
        &'a self,
        binding: WakeBinding<'a>,
        resolution: WaitResolution,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        self.note(binding, format!("close_wait {resolution:?}"));
        Box::pin(async { Ok(()) })
    }

    fn hold<'a>(
        &'a self,
        binding: WakeBinding<'a>,
        reason: BlockReason,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        self.note(binding, format!("hold {reason:?}"));
        Box::pin(async { Ok(()) })
    }

    fn begin<'a>(
        &'a self,
        _: WakeBinding<'a>,
        _: TurnEvidence,
    ) -> BoxFut<'a, anyhow::Result<Option<TurnTransition>>> {
        unexpected()
    }

    fn resume<'a>(
        &'a self,
        _: WakeBinding<'a>,
        _: TurnEvidence,
        _: Option<ResumedTool>,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        unexpected()
    }

    fn end<'a>(
        &'a self,
        _: WakeBinding<'a>,
        _: TurnDisposition,
        _: TurnEvidence,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        unexpected()
    }

    fn enter<'a>(
        &'a self,
        _: WakeBinding<'a>,
        _: WaitKind,
        _: &'a str,
        _: TurnEvidence,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        unexpected()
    }

    fn resolve<'a>(
        &'a self,
        _: WakeBinding<'a>,
        _: &'a str,
        _: WaitResolution,
        _: TurnEvidence,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        unexpected()
    }

    fn generation<'a>(&'a self, _: WakeBinding<'a>) -> BoxFut<'a, anyhow::Result<Option<i64>>> {
        unexpected()
    }
}

impl WorkerHandoff for Recorder {
    fn after_tool<'a>(&'a self, binding: WakeBinding<'a>, _: &'a HookEvent) -> BoxFut<'a, ()> {
        self.note(binding, "handoff after_tool".into());
        Box::pin(async {})
    }

    fn stop<'a>(&'a self, binding: WakeBinding<'a>) -> BoxFut<'a, ()> {
        self.note(binding, "handoff stop".into());
        Box::pin(async {})
    }

    fn compact_boundary<'a>(&'a self, binding: WakeBinding<'a>) -> BoxFut<'a, ()> {
        self.note(binding, "handoff compact_boundary".into());
        Box::pin(async {})
    }

    fn codex_compact_watch<'a>(&'a self, binding: WakeBinding<'a>) -> BoxFut<'a, ()> {
        self.note(binding, "handoff codex_compact_watch".into());
        Box::pin(async {})
    }
}

/// Replaces the two ports the stop runtime takes from other lanes.
struct Overrides(Arc<Recorder>);

impl LaneOverrides for Overrides {
    fn turns(&self) -> Option<Arc<dyn TurnComposer>> {
        Some(Arc::clone(&self.0) as Arc<dyn TurnComposer>)
    }

    fn worker_handoff(&self) -> Option<Arc<dyn WorkerHandoff>> {
        Some(Arc::clone(&self.0) as Arc<dyn WorkerHandoff>)
    }
}

/// One isolated database with the hub machine, a project and a live Claude session whose
/// transcript is `transcript`. `admin` then runs with the owner's rights.
fn database(transcript: &Path, admin: &str) -> anyhow::Result<RunDatabase> {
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
            ('{USER}', 'stop-lane@example.invalid', 'Fixture', 'unused');
         INSERT INTO machines (id, owner_user_id) VALUES ('{HUB}', '{USER}');
         INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'stop-lane-fixture');"
    ))?;
    let path = transcript.to_str().context("a UTF-8 transcript path")?;
    client.execute(
        "INSERT INTO sessions
            (id, external_id, machine_id, source, project_id, status, session_type,
             created_at, transcript_path)
         VALUES ($1, $2, $3, 'claude', $4, 'idle', 'terminal', now(), $5)",
        &[&SESSION, &EXTERNAL, &HUB, &PROJECT, &path],
    )?;
    client.batch_execute(admin)?;
    Ok(database)
}

struct Fixture {
    handles: LaneHandles,
    recorder: Arc<Recorder>,
    transcript: PathBuf,
}

/// Runs one case over a fresh database, after `admin`.
fn run(admin: &str, case: impl AsyncFnOnce(Fixture) -> anyhow::Result<()>) -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let home = dir.path().join("gobby-home");
    let user_home = dir.path().join("user-home");
    let folder = user_home.join(".claude/projects/stop-lane");
    std::fs::create_dir_all(&home)?;
    std::fs::create_dir_all(&folder)?;
    let transcript = folder.join(format!("{SESSION}.jsonl"));
    let database = database(&transcript, admin)?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Arc::new(Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 3,
                    application_name: "gobby-gdaemon-stop-lane-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?);
            case(Fixture {
                handles: handles(pool, home, user_home),
                recorder: Arc::default(),
                transcript,
            })
            .await
        })
}

fn handles(pool: Arc<Pool>, home: PathBuf, user_home: PathBuf) -> LaneHandles {
    let (_publisher, config) = config_channel(ConfigEpoch::unpublished());
    LaneHandles {
        comms_mirror_read: None,
        attached_speech: None,
        transcripts: Arc::new(
            TranscriptHost::new(Arc::clone(&pool), home.clone()).with_user_home(user_home.clone()),
        ),
        stop: StopControl::new().0,
        attention: Arc::new(AttentionStore::new(
            Arc::clone(&pool),
            || (Utc::now(), Instant::now()),
            |_| Box::pin(async {}),
        )),
        pool,
        home,
        user_home,
        hub: HUB,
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

impl Fixture {
    fn pool(&self) -> &Pool {
        &self.handles.pool
    }

    /// The Stop ports over the runtime the lane builds with `rig` as its worker.
    fn stop(&self, rig: &Rig) -> anyhow::Result<NativeStop> {
        self.stop_with(WorkerOps::new(watch::channel(Some(rig.ops.clone())).1))
    }

    fn stop_with<C: WorkerChannel + Send + Sync + 'static>(
        &self,
        ops: WorkerOps<C>,
    ) -> anyhow::Result<NativeStop> {
        let processor = Lanes::build(self.handles.clone(), None)
            .processor()
            .cloned();
        let runtime = runtime_with(
            &self.handles,
            Arc::clone(&self.recorder) as Arc<dyn TurnComposer>,
            Arc::clone(&self.recorder) as Arc<dyn WorkerHandoff>,
            processor,
            ops,
        )
        .context("the stop lane builds its runtime")?;
        Ok(ports(runtime, EXTERNAL))
    }

    /// The Stop ports with the native resume over `host` in place of the worker shim; `rig`
    /// stays the worker so a test can see that it hears nothing.
    fn stop_native(&self, rig: &Rig, host: Arc<dyn AttentionHost>) -> anyhow::Result<NativeStop> {
        let worker = self.stop(rig)?.runtime;
        let resume = NativeResume::new(
            Arc::clone(&self.handles.pool),
            Arc::clone(&self.handles.wake),
            host,
            Arc::new(NativeWebChatWake),
        );
        let runtime = StopRuntime {
            pool: Arc::clone(&worker.pool),
            status: worker.status.clone(),
            processor: Arc::clone(&worker.processor),
            terminal: Arc::clone(&worker.terminal),
            attached_speech: worker.attached_speech.clone(),
            resume_wake: Arc::new(resume),
        };
        Ok(ports(Arc::new(runtime), EXTERNAL))
    }

    /// Stores one terminal provider failure, with no attention raised.
    async fn fail_turn(&self, attempts: u64) -> anyhow::Result<RecoveryAttempt> {
        let payload = json!({"turn_lifecycle": {
            "generation": GENERATION, "turn_state": "terminal", "provider_error": {
                "generation": GENERATION, "attempts": attempts, "error_type": "server_error",
                "message": "Synthetic provider failure", "retryable": true
            }
        }});
        self.pool()
            .get()
            .await?
            .execute(
                "INSERT INTO attention_states (entry_id, session_id, attention_id, payload)
                 VALUES ($1, $2, $1, $3)
                 ON CONFLICT (entry_id) DO UPDATE SET payload = EXCLUDED.payload,
                    state = NULL, reason = NULL, kind = NULL",
                &[
                    &format!("session:{SESSION}"),
                    &SESSION.to_string(),
                    &payload,
                ],
            )
            .await?;
        Ok(RecoveryAttempt {
            session: SESSION,
            generation: GENERATION,
            attempts,
        })
    }

    /// Whether the session's attention is blocked on a provider error.
    async fn blocked(&self) -> anyhow::Result<bool> {
        let row = self
            .pool()
            .get()
            .await?
            .query_one(
                "SELECT COALESCE(state = 'blocked' AND reason = 'provider_error', false)
                 FROM attention_states WHERE entry_id = $1",
                &[&format!("session:{SESSION}")],
            )
            .await?;
        Ok(row.try_get(0)?)
    }

    /// The completion ids of the session's undelivered resume rows, oldest first.
    async fn queued(&self) -> anyhow::Result<Vec<String>> {
        let rows = self
            .pool()
            .get()
            .await?
            .query(
                "SELECT metadata_json::jsonb ->> 'completion_id' FROM inter_session_messages
                 WHERE to_session = $1 AND from_session = $1 AND delivered_at IS NULL
                   AND message_type = 'provider_error_resume'
                 ORDER BY sent_at, id",
                &[&SESSION],
            )
            .await?;
        rows.iter().map(|row| Ok(row.try_get(0)?)).collect()
    }
}

fn ports(runtime: Arc<StopRuntime>, external_id: &str) -> NativeStop {
    NativeStop {
        runtime,
        binding: Some(StopBinding {
            session: SESSION,
            scope: HookMutationScope {
                machine_id: HUB,
                project_id: PROJECT,
            },
            source: "claude".into(),
            external_id: external_id.into(),
        }),
        jobs: Weak::new(),
        comms_mirror_read: None,
        suppress_status: false,
        debug_echo: false,
        now: DateTime::UNIX_EPOCH,
    }
}

fn binding() -> WakeBinding<'static> {
    WakeBinding {
        session: SESSION,
        scope: HookMutationScope {
            machine_id: HUB,
            project_id: PROJECT,
        },
        source: "claude",
        external_id: EXTERNAL,
    }
}

fn stop_event() -> HookEvent {
    HookEvent {
        event_type: HookEventType::Stop,
        source: SessionSource::Claude,
        session_id: EXTERNAL.into(),
        timestamp: OffsetDateTime::UNIX_EPOCH,
        data: Map::new(),
        machine_id: None,
        cwd: None,
        user_id: None,
        project_id: None,
        task_id: None,
        workflow_id: None,
        metadata: Map::new(),
        lifecycle: Default::default(),
    }
}

fn submitted() -> Answer {
    Answer::Reply(json!({"status": "submitted", "job_id": JOB}))
}

fn complete(mut outcome: Value) -> Answer {
    outcome["session_id"] = json!(SESSION);
    Answer::Reply(json!({"status": "complete", "outcomes": [outcome]}))
}

fn one_wake() -> Vec<(String, Value)> {
    vec![
        (SUBMIT.to_owned(), json!({"session_ids": [SESSION]})),
        (POLL.to_owned(), json!({"job_id": JOB})),
    ]
}

#[test]
fn the_stop_terminal_maps_each_write_to_one_port_call() -> anyhow::Result<()> {
    run(PLAIN, async |fixture| {
        let stop = fixture.stop(&rig([]))?;
        let at = DateTime::from_timestamp(1_767_323_045, 0).context("a fixture time")?;

        stop.record_queued_submit(SESSION, at).await?;
        assert_eq!(
            fixture.recorder.take(),
            [noted("queued_submitted 2026-01-02T03:04:05+00:00")]
        );

        stop.close_composer_wait(SESSION, WaitResolution::Abandoned)
            .await?;
        assert_eq!(fixture.recorder.take(), [noted("close_wait Abandoned")]);

        stop.block_composer(SESSION).await?;
        assert_eq!(fixture.recorder.take(), [noted("hold ProviderLimit")]);

        stop.schedule_staged_handoff(SESSION, &stop_event()).await?;
        assert_eq!(fixture.recorder.take(), [noted("handoff stop")]);
        Ok(())
    })
}

/// One Claude prompt record consumed from the queue.
fn queued_record() -> String {
    format!(
        "{}\n",
        json!({
            "type": "user", "promptSource": "queued", "promptId": "queued-prompt",
            "timestamp": "2026-01-02T03:04:05Z",
            "message": {"role": "user", "content": "Queued"},
        })
    )
}

#[cfg(unix)]
#[test]
fn no_queued_prompt_comes_from_outside_the_claude_folder() -> anyhow::Result<()> {
    run(PLAIN, async |fixture| {
        let stop = fixture.stop(&rig([]))?;
        let terminal = &stop.runtime.terminal;
        std::fs::write(&fixture.transcript, queued_record())?;
        let project = fixture.transcript.parent().context("a project folder")?;
        let elsewhere = fixture.handles.user_home.join("elsewhere");
        std::fs::rename(project, &elsewhere)?;
        std::os::unix::fs::symlink(&elsewhere, project)?;
        assert!(
            fixture.transcript.is_file(),
            "the stored path leads to a transcript"
        );
        let linked = terminal.queued_prompt(binding()).await.ok().flatten();

        let day = fixture.handles.user_home.join(".codex/sessions/2026/01/02");
        std::fs::create_dir_all(&day)?;
        let rollout = day.join("rollout.jsonl");
        std::fs::write(&rollout, queued_record())?;
        let path = rollout.to_str().context("a UTF-8 transcript path")?;
        fixture
            .pool()
            .get()
            .await?
            .execute(
                "UPDATE sessions SET transcript_path = $1 WHERE id = $2",
                &[&path, &SESSION],
            )
            .await?;
        let codex = terminal.queued_prompt(binding()).await.ok().flatten();
        assert_eq!((linked, codex), (None, None));
        Ok(())
    })
}

/// The Stop lane reads only the transcript itself, so a subagent folder linked out of every root,
/// which it never walks, hides no queued prompt.
#[cfg(unix)]
#[test]
fn a_subagent_folder_linked_out_of_the_roots_is_never_walked() -> anyhow::Result<()> {
    run(PLAIN, async |fixture| {
        let stop = fixture.stop(&rig([]))?;
        std::fs::write(&fixture.transcript, queued_record())?;
        let session = fixture.transcript.with_extension("");
        std::fs::create_dir_all(&session)?;
        let elsewhere = fixture.handles.user_home.join("elsewhere");
        std::fs::create_dir_all(&elsewhere)?;
        std::fs::write(elsewhere.join("agent-a.jsonl"), queued_record())?;
        std::os::unix::fs::symlink(&elsewhere, session.join("subagents"))?;
        let expected = QueuedPromptObservation {
            provider_turn_key: "queued-prompt".into(),
            submitted_at: DateTime::from_timestamp(1_767_323_045, 0).context("a fixture time")?,
        };
        let prompt = stop.runtime.terminal.queued_prompt(binding()).await?;
        assert_eq!(prompt, Some(expected));
        Ok(())
    })
}

#[test]
fn the_queued_prompt_comes_from_the_admitted_session_transcript() -> anyhow::Result<()> {
    run(PLAIN, async |fixture| {
        let stop = fixture.stop(&rig([]))?;
        let terminal = &stop.runtime.terminal;
        let none = terminal.queued_prompt(binding()).await.ok().flatten();
        assert_eq!(none, None, "a missing transcript holds no queued prompt");

        std::fs::write(&fixture.transcript, queued_record())?;
        let expected = QueuedPromptObservation {
            provider_turn_key: "queued-prompt".into(),
            submitted_at: DateTime::from_timestamp(1_767_323_045, 0).context("a fixture time")?,
        };
        assert_eq!(terminal.queued_prompt(binding()).await?, Some(expected));

        let stranger = WakeBinding {
            external_id: "another-session",
            ..binding()
        };
        let foreign = terminal.queued_prompt(stranger).await.ok().flatten();
        assert_eq!(foreign, None, "an unadmitted binding reads no transcript");
        Ok(())
    })
}

#[test]
fn built_lanes_give_the_stop_runtime_their_own_ports() -> anyhow::Result<()> {
    run(PLAIN, async |fixture| {
        let overrides = Arc::new(Overrides(Arc::clone(&fixture.recorder)));
        let lanes = Lanes::build(fixture.handles.clone(), Some(overrides));
        let runtime = lanes
            .stop_runtime()
            .context("the stop lane builds its runtime")?;
        let processor = lanes.processor().context("the end lane's processor")?;
        assert!(
            Arc::ptr_eq(&runtime.processor, processor),
            "the stop runtime shares the lanes' one processor"
        );

        let stop = ports(Arc::clone(runtime), EXTERNAL);
        stop.close_composer_wait(SESSION, WaitResolution::Resumed)
            .await?;
        stop.schedule_staged_handoff(SESSION, &stop_event()).await?;
        assert_eq!(
            fixture.recorder.take(),
            [noted("close_wait Resumed"), noted("handoff stop")]
        );
        Ok(())
    })
}

#[test]
fn a_resume_commits_its_row_before_it_asks_for_one_wake() -> anyhow::Result<()> {
    run(PLAIN, async |fixture| {
        let rig = rig([
            Answer::Held(json!({"status": "submitted", "job_id": JOB})),
            complete(json!({"delivered": true})),
        ]);
        let stop = fixture.stop(&rig)?;
        let attempt = fixture.fail_turn(2).await?;

        let at_submit = async {
            tokio::time::timeout(Duration::from_secs(5), async {
                while rig.worker.frames().is_empty() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .context("the resume asks the worker for a wake")?;
            let queued = fixture.queued().await;
            rig.worker.release();
            queued
        };
        let (outcome, at_submit) = tokio::join!(
            stop.wake_provider_recovery(attempt, "server_error", PROMPT),
            at_submit
        );

        assert_eq!(outcome?, WakeOutcome::Delivered);
        assert_eq!(
            at_submit?,
            ["provider-error:8:2"],
            "the row is committed while the worker still holds the submission"
        );
        assert_eq!(rig.worker.frames(), one_wake());
        let row = fixture
            .pool()
            .get()
            .await?
            .query_one(
                "SELECT content, metadata_json::jsonb ->> 'error_type'
                 FROM inter_session_messages WHERE to_session = $1",
                &[&SESSION],
            )
            .await?;
        assert_eq!(row.try_get::<_, String>(0)?, PROMPT);
        assert_eq!(row.try_get::<_, String>(1)?, "server_error");
        Ok(())
    })
}

/// An idle SDK seat with unread mail, whose resumer takes every wake and counts it.
#[derive(Default)]
struct SdkSeat {
    wakes: Mutex<Vec<String>>,
}

impl AttentionHost for SdkSeat {
    fn wake_state(&self, _session: Uuid) -> BoxFut<'_, Result<Option<WakeState>, DomainError>> {
        Box::pin(async {
            Ok(Some(WakeState {
                status: "idle".into(),
                route: WakeRoute::Sdk,
                spawned_run_id: None,
                pane_no_wakes: false,
                unread: true,
                debounced: false,
                handoff_pending: false,
                handoff_attempt: None,
            }))
        })
    }

    fn lock_terminal<'a>(&'a self, _: &'a str) -> BoxFut<'a, Option<Box<dyn WakeTerminal + 'a>>> {
        Box::pin(async { None })
    }

    fn node_composer<'a>(&'a self, _: &'a str, _: &'a str) -> BoxFut<'a, NodeComposer> {
        Box::pin(async { NodeComposer::Unknown })
    }

    fn wake_sdk<'a>(&'a self, _session: Uuid, prompt: &'a str) -> BoxFut<'a, WakeEffect> {
        Box::pin(async move {
            self.wakes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(prompt.to_owned());
            WakeEffect::Delivered(Utc::now())
        })
    }

    fn record_wake(&self, _session: Uuid, _sent_at: DateTime<Utc>) -> BoxFut<'_, ()> {
        Box::pin(async {})
    }
}

/// M14 native (C10): the provider resume commits its row and wakes through the daemon's own
/// `LiveWakeDispatcher` once, and the Python worker gets no request. Production keeps the
/// worker shim (the #26905 ruling) until activation, pinned by
/// a_resume_commits_its_row_before_it_asks_for_one_wake (C10b).
#[test]
fn a_resume_wakes_through_the_live_dispatcher_with_no_worker_request() -> anyhow::Result<()> {
    run(PLAIN, async |fixture| {
        let rig = rig([]);
        let seat = Arc::new(SdkSeat::default());
        let stop = fixture.stop_native(&rig, Arc::clone(&seat) as Arc<dyn AttentionHost>)?;
        let attempt = fixture.fail_turn(1).await?;

        let outcome = stop
            .wake_provider_recovery(attempt, "server_error", PROMPT)
            .await?;
        assert!(rig.worker.frames().is_empty(), "{:?}", rig.worker.frames());
        assert_eq!(outcome, WakeOutcome::Delivered);
        assert_eq!(fixture.queued().await?, ["provider-error:8:1"]);
        assert_eq!(
            *seat
                .wakes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            [WAKE_PROMPT],
            "one live wake"
        );
        Ok(())
    })
}

#[test]
fn an_active_or_debounced_seat_raises_no_block_and_keeps_its_row() -> anyhow::Result<()> {
    run(PLAIN, async |fixture| {
        for (attempts, skipped) in [(1, "session_active"), (2, "debounced")] {
            let rig = rig([
                submitted(),
                complete(json!({"delivered": false, "skipped": skipped})),
            ]);
            let stop = fixture.stop(&rig)?;
            let attempt = fixture.fail_turn(attempts).await?;

            assert!(resume_provider_failure(attempt, &stop).await.is_ok());
            assert!(!fixture.blocked().await?, "{skipped} raises no block");
            assert_eq!(rig.worker.frames(), one_wake(), "{skipped}");
        }
        assert_eq!(
            fixture.queued().await?,
            ["provider-error:8:1", "provider-error:8:2"]
        );
        Ok(())
    })
}

#[test]
fn a_wake_that_proves_no_delivery_raises_the_block() -> anyhow::Result<()> {
    run(PLAIN, async |fixture| {
        let pending = || Answer::Reply(json!({"status": "pending"}));
        // More pending answers than the completion budget can read.
        let never_done: Vec<_> = std::iter::once(submitted())
            .chain(std::iter::repeat_with(pending).take(60))
            .collect();
        let cases = [
            (
                "another skip",
                vec![
                    submitted(),
                    complete(json!({"delivered": false, "skipped": "session_awaiting_input"})),
                ],
            ),
            (
                "no capacity",
                vec![Answer::Reply(json!({"status": "capacity"}))],
            ),
            (
                "an op error",
                vec![Answer::Error("op_failed", "fixture worker refused")],
            ),
            ("a lost submission reply", vec![Answer::Lost]),
            ("a lost poll reply", vec![submitted(), Answer::Lost]),
            ("a wake that stays pending", never_done),
        ];
        for (attempts, (name, answers)) in (1..).zip(cases) {
            let scripted = answers.len();
            let rig = rig(answers);
            let stop = fixture.stop(&rig)?;
            let attempt = fixture.fail_turn(attempts).await?;

            assert!(resume_provider_failure(attempt, &stop).await.is_ok());
            assert!(fixture.blocked().await?, "{name} raises the block");
            let ops = rig.worker.ops();
            assert_eq!(
                ops.iter().filter(|op| *op == SUBMIT).count(),
                1,
                "{name} submits one wake"
            );
            assert!(
                ops.len() <= scripted,
                "{name} ends within its scripted answers"
            );
            assert_eq!(
                fixture.queued().await?.len(),
                usize::try_from(attempts)?,
                "{name} keeps its queued row"
            );
        }
        Ok(())
    })
}

#[test]
fn a_resume_with_no_worker_attached_keeps_its_row_and_raises_the_block() -> anyhow::Result<()> {
    run(PLAIN, async |fixture| {
        let stop = fixture.stop_with(WorkerOps::clone(&fixture.handles.worker_ops))?;
        let attempt = fixture.fail_turn(1).await?;

        let outcome = stop
            .wake_provider_recovery(attempt, "server_error", PROMPT)
            .await?;
        assert_eq!(outcome, WakeOutcome::Failed);
        assert!(resume_provider_failure(attempt, &stop).await.is_ok());
        assert!(fixture.blocked().await?, "no worker raises the block");
        assert_eq!(fixture.queued().await?, ["provider-error:8:1"]);
        Ok(())
    })
}

/// The check just before the persist: a reopened turn, a failure with no valid attempt count or an
/// unreadable turn stops the resume.
#[test]
fn a_resume_whose_failure_no_longer_stands_queues_nothing() -> anyhow::Result<()> {
    run(PLAIN, async |fixture| {
        let rig = rig([]);
        let stop = fixture.stop(&rig)?;
        let attempt = fixture.fail_turn(1).await?;
        let patch = async |path: &str, value: Value| -> anyhow::Result<()> {
            let updated = fixture
                .pool()
                .get()
                .await?
                .execute(
                    "UPDATE attention_states
                     SET payload = jsonb_set(payload, string_to_array($2, '.'), $3)
                     WHERE entry_id = $1",
                    &[&format!("session:{SESSION}"), &path, &value],
                )
                .await?;
            anyhow::ensure!(updated == 1, "the fixture failure is stored");
            Ok(())
        };

        patch("turn_lifecycle.turn_state", json!("open")).await?;
        let reopened = stop
            .wake_provider_recovery(attempt, "server_error", PROMPT)
            .await?;
        assert_eq!(reopened, WakeOutcome::ScopeChanged);

        patch("turn_lifecycle.turn_state", json!("terminal")).await?;
        patch("turn_lifecycle.provider_error.attempts", json!(-1)).await?;
        let absent = stop
            .wake_provider_recovery(attempt, "server_error", PROMPT)
            .await?;
        assert_eq!(absent, WakeOutcome::ScopeChanged);

        patch("turn_lifecycle.provider_error.attempts", json!(1)).await?;
        // Above `i64::MAX`, which no turn generation can hold.
        patch("turn_lifecycle.generation", json!(u64::MAX)).await?;
        let unreadable = stop
            .wake_provider_recovery(attempt, "server_error", PROMPT)
            .await;
        assert!(unreadable.is_err(), "an unreadable turn is an error");

        assert!(fixture.queued().await?.is_empty());
        assert!(rig.worker.frames().is_empty());
        Ok(())
    })
}

#[test]
fn a_resume_that_cannot_be_queued_fails_without_a_wake() -> anyhow::Result<()> {
    let refuse = "CREATE FUNCTION refuse_message() RETURNS trigger LANGUAGE plpgsql AS
            $$ BEGIN RAISE EXCEPTION 'fixture refuses the row'; END $$;
         CREATE TRIGGER refuse_message BEFORE INSERT ON inter_session_messages
            FOR EACH ROW EXECUTE FUNCTION refuse_message();";
    run(refuse, async |fixture| {
        let rig = rig([]);
        let stop = fixture.stop(&rig)?;
        let attempt = fixture.fail_turn(1).await?;

        assert!(resume_provider_failure(attempt, &stop).await.is_ok());
        assert!(fixture.blocked().await?, "a failed write raises the block");
        assert!(rig.worker.frames().is_empty());
        Ok(())
    })
}

#[test]
fn a_session_deleted_before_the_row_is_queued_fails_without_a_wake() -> anyhow::Result<()> {
    run(PLAIN, async |fixture| {
        let rig = rig([]);
        let stop = fixture.stop(&rig)?;
        let attempt = fixture.fail_turn(1).await?;

        // The uncommitted delete leaves the session admitted and holds the writer on its row.
        let holder = fixture.pool().get().await?;
        holder.batch_execute("BEGIN").await?;
        holder
            .execute("DELETE FROM sessions WHERE id = $1", &[&SESSION])
            .await?;
        let delete = async {
            let waiting = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let row = holder
                        .query_one(
                            "SELECT count(*) FROM pg_locks WHERE NOT granted
                               AND locktype = 'transactionid'
                               AND transactionid = pg_current_xact_id()::xid",
                            &[],
                        )
                        .await?;
                    if row.try_get::<_, i64>(0)? > 0 {
                        return anyhow::Ok(());
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await;
            holder.batch_execute("COMMIT").await?;
            waiting.context("the writer waits on the session row")?
        };
        let (outcome, deleted) = tokio::join!(
            stop.wake_provider_recovery(attempt, "server_error", PROMPT),
            delete
        );

        deleted?;
        assert_eq!(outcome?, WakeOutcome::Failed);
        assert!(rig.worker.frames().is_empty());
        Ok(())
    })
}

#[test]
fn a_superseded_resume_queues_nothing_and_asks_for_nothing() -> anyhow::Result<()> {
    run(PLAIN, async |fixture| {
        let rig = rig([]);
        let stop = fixture.stop(&rig)?;
        let attempt = fixture.fail_turn(2).await?;
        let stranger = ports(Arc::clone(&stop.runtime), "another-session");
        let cases = [
            ("an unadmitted binding", &stranger, attempt),
            (
                "a stale generation",
                &stop,
                RecoveryAttempt {
                    generation: GENERATION - 1,
                    ..attempt
                },
            ),
            (
                "changed attempts",
                &stop,
                RecoveryAttempt {
                    attempts: 1,
                    ..attempt
                },
            ),
        ];
        for (name, stop, attempt) in cases {
            let outcome = stop
                .wake_provider_recovery(attempt, "server_error", PROMPT)
                .await?;
            assert_eq!(outcome, WakeOutcome::ScopeChanged, "{name}");
        }
        assert!(fixture.queued().await?.is_empty());
        assert!(rig.worker.frames().is_empty());
        Ok(())
    })
}

/// Python's wake sends the live wake whether or not the notification already exists
/// (wake.py:288-306).
#[test]
fn a_replayed_resume_queues_no_second_row_and_still_asks_for_a_wake() -> anyhow::Result<()> {
    run(PLAIN, async |fixture| {
        let skipped = || complete(json!({"delivered": false, "skipped": "debounced"}));
        let rig = rig([submitted(), skipped(), submitted(), skipped()]);
        let stop = fixture.stop(&rig)?;
        let attempt = fixture.fail_turn(2).await?;

        for _ in 0..2 {
            assert!(resume_provider_failure(attempt, &stop).await.is_ok());
        }
        assert_eq!(fixture.queued().await?, ["provider-error:8:2"]);
        assert_eq!(rig.worker.frames(), [one_wake(), one_wake()].concat());
        Ok(())
    })
}
