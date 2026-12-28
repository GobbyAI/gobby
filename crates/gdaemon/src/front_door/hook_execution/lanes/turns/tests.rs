//! The turn composer on a migrated run database, with a fake worker that records each composer
//! op it is sent. Python's turn helpers (event_handlers/_base.py:118-261) are the oracle: the
//! reducer half runs first, its error is logged and swallowed, and the composer half still runs.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::Result;
use chrono::{DateTime, TimeZone, Utc};
use gobby_agents::attention::AttentionStore;
use gobby_agents::messaging::wake::LiveWakeDispatcher;
use gobby_agents::turn::{ResumedTool, TurnEvidence};
use gobby_core::family::{ConfigEpoch, config_channel};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_ingress::sessions::coordinator::SessionCoordinator;
use gobby_sessions::StatusWorker;
use gobby_sessions::activity_pulse::ActivityPulse;
use gobby_sessions::hook_rows::HookMutationScope;
use gobby_sessions::transcript_service::{HubTranscripts, TranscriptHost};
use gobby_sessions::transcripts::paths::TranscriptFolders;
use gobby_terminals::composer_ledger::BlockReason;
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use gobby_workflows::event::{TurnDisposition, WaitKind, WaitResolution};
use serde_json::{Value, json};
use tokio::runtime::Runtime;
use tokio::sync::watch;
use tokio::time::Instant;
use uuid::Uuid;

use super::super::{LaneHandles, Lanes, TurnComposer};
use super::worker::WorkerTurnComposer;
use crate::hook_handlers::composer::provider_recovery::{RecoveryJobs, WakeBinding};
use crate::lifecycle::stop::control::StopControl;
use crate::lifecycle::worker_exchange::QUEUE_DEPTH;
use crate::lifecycle::worker_ops::tests::{Answer, FakeWorker, Rig, rig, rig_at};
use crate::lifecycle::worker_ops::{ComposerOp, WorkerOps};
use crate::mcp::registry_hook::NativeToolsSlot;
use crate::websocket::broker::{BroadcastBroker, BroadcastBrokerPublisher};

#[path = "tests/hung_worker.rs"]
mod hung_worker;
#[path = "tests/lost_lease.rs"]
mod lost_lease;
#[path = "tests/worker_gap.rs"]
mod worker_gap;

const OWNER: &str = "0b5c6d7e-8f90-4a1b-8c2d-3e4f5a6b7c8d";
const MACHINE: &str = "7a1e2b3c-4d5e-4f60-8172-839405162738";
const PROJECT: &str = "5d0c0e4e-1f2a-4b3c-8d4e-5f6a7b8c9d0e";
const SESSION: &str = "11111111-2222-4333-8444-555555555555";
const EXTERNAL: &str = "claude-external-1";
/// The one warning a failed composer op logs.
const OP_FAILED: &str = "Turn composer op failed";
/// The one warning a failed reducer write logs.
const REDUCER_FAILED: &str = "Turn reducer write failed";

/// A migrated run database holding one idle Claude session, and a home for its transcript.
struct Hub {
    database: RunDatabase,
    pool: Arc<Pool>,
    home: tempfile::TempDir,
}

impl Hub {
    fn new() -> Result<Self> {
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
        let hub = Self {
            pool: Arc::new(Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-turn-composer-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?),
            database,
            home: tempfile::tempdir()?,
        };
        hub.sql(&format!(
            "INSERT INTO users (id, email, name, password_hash) VALUES
                 ('{OWNER}', 'turn-composer@gobby.local', 'Turn Composer', 'unused');
             INSERT INTO machines (id, owner_user_id) VALUES ('{MACHINE}', '{OWNER}');
             INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'turn-composer');
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, status)
                 VALUES ('{SESSION}', '{EXTERNAL}', '{MACHINE}', 'claude', '{PROJECT}', 'idle');"
        ))?;
        Ok(hub)
    }

    fn sql(&self, statements: &str) -> Result<()> {
        connect_readwrite_without_grant(self.database.url())?.batch_execute(statements)?;
        Ok(())
    }

    fn status(&self) -> Result<Option<String>> {
        let mut client = connect_readwrite_without_grant(self.database.url())?;
        let row = client.query_one(
            "SELECT status FROM sessions WHERE id = $1::text::uuid",
            &[&SESSION],
        )?;
        Ok(row.get(0))
    }

    /// The stored turn lifecycle, or `None` without an attention row.
    fn lifecycle(&self) -> Result<Option<Value>> {
        let mut client = connect_readwrite_without_grant(self.database.url())?;
        let row = client.query_opt(
            "SELECT (payload -> 'turn_lifecycle')::text FROM attention_states WHERE entry_id = $1",
            &[&format!("session:{SESSION}")],
        )?;
        let text: Option<String> = row.and_then(|row| row.get(0));
        Ok(text.map(|text| serde_json::from_str(&text)).transpose()?)
    }

    /// The Claude project folder that holds the session's transcript.
    fn project(&self) -> PathBuf {
        self.home.path().join(".claude/projects/project")
    }

    /// Appends a Claude prompt record consumed from the queue to the session's transcript.
    fn queued_prompt(&self, prompt_id: &str, second: u32) -> Result<()> {
        let path = self.project().join("transcript.jsonl");
        std::fs::create_dir_all(self.project())?;
        let record = json!({
            "type": "user",
            "promptSource": "queued",
            "promptId": prompt_id,
            "timestamp": format!("2026-01-01T00:00:{second:02}Z"),
            "message": {"role": "user", "content": "queued synthetic prompt"},
        });
        let mut text = std::fs::read_to_string(&path).unwrap_or_default();
        text.push_str(&format!("{record}\n"));
        std::fs::write(&path, text)?;
        self.sql(&format!(
            "UPDATE sessions SET transcript_path = '{}' WHERE id = '{SESSION}';",
            path.display()
        ))
    }
}

fn runtime() -> Result<Runtime> {
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?)
}

/// A fake worker answering `answers` in order, then null, spawned on `runtime`.
fn worker(runtime: &Runtime, answers: Vec<Answer>) -> Rig {
    let _entered = runtime.enter();
    rig(answers)
}

fn composer(hub: &Hub, worker: &Rig) -> WorkerTurnComposer<FakeWorker> {
    composer_on(hub, worker, MACHINE)
}

/// The composer of the hub whose machine is `machine`.
fn composer_on(hub: &Hub, worker: &Rig, machine: &str) -> WorkerTurnComposer<FakeWorker> {
    let transcripts = HubTranscripts {
        hub: Uuid::parse_str(machine).expect("a fixture machine id"),
        folders: TranscriptFolders::new(hub.home.path(), None),
    };
    WorkerTurnComposer::new(
        Arc::clone(&hub.pool),
        WorkerOps::new(watch::channel(Some(worker.ops.clone())).1),
        Arc::new(|_| {}),
        Arc::new(move || Some(transcripts.clone())),
    )
}

fn binding() -> Result<WakeBinding<'static>> {
    Ok(WakeBinding {
        session: Uuid::parse_str(SESSION)?,
        scope: HookMutationScope {
            machine_id: Uuid::parse_str(MACHINE)?,
            project_id: Uuid::parse_str(PROJECT)?,
        },
        source: "claude",
        external_id: EXTERNAL,
    })
}

fn at(second: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, second)
        .single()
        .unwrap_or_default()
}

/// Claude evidence for the provider turn `key` at `second` past the fixture minute.
fn evidence(key: &str, second: u32) -> TurnEvidence {
    TurnEvidence {
        source: "claude".to_owned(),
        generation: None,
        provider_turn_key: Some(key.to_owned()),
        request_id: None,
        cursor: None,
        event_time: at(second),
    }
}

/// One composer op as the worker reads it: the admitted session's five facts and `extra`. A submit
/// record always carries `submitted_at`, null when it is of the present.
fn op(name: &str, extra: &[(&str, &str)]) -> (String, Value) {
    let mut params = json!({
        "session_id": SESSION,
        "machine_id": MACHINE,
        "project_id": PROJECT,
        "source": "claude",
        "external_id": EXTERNAL,
    });
    if name == "composer.record_submit" {
        params["submitted_at"] = Value::Null;
    }
    for (key, value) in extra {
        params[*key] = json!(value);
    }
    (name.to_owned(), params)
}

fn close(outcome: &str) -> (String, Value) {
    op("composer.close_wait", &[("outcome", outcome)])
}

fn queued_submit(consumed_at: &str) -> (String, Value) {
    op(
        "composer.record_queued_submit",
        &[("consumed_at", consumed_at)],
    )
}

fn text(lifecycle: &Option<Value>, key: &str) -> Option<String> {
    lifecycle
        .as_ref()
        .and_then(|lifecycle| lifecycle[key].as_str())
        .map(str::to_owned)
}

#[test]
fn begin_opens_the_turn_and_calls_no_op() -> Result<()> {
    let hub = Hub::new()?;
    let runtime = runtime()?;
    let worker = worker(&runtime, Vec::new());
    let composer = composer(&hub, &worker);
    let transition = runtime.block_on(composer.begin(binding()?, evidence("prompt-1", 0)))?;
    let Some(transition) = transition else {
        panic!("begin returns the reducer's transition, got none");
    };
    assert_eq!(
        (
            transition.applied,
            transition.generation,
            transition.status.as_deref()
        ),
        (true, 1, Some("active"))
    );
    let lifecycle = hub.lifecycle()?;
    assert_eq!(
        (
            text(&lifecycle, "turn_state"),
            text(&lifecycle, "provider_turn_key")
        ),
        (Some("open".to_owned()), Some("prompt-1".to_owned()))
    );
    assert_eq!(hub.status()?.as_deref(), Some("active"));
    assert_eq!(worker.worker.frames(), Vec::<(String, Value)>::new());
    Ok(())
}

#[test]
fn resume_adopts_a_queued_prompt_then_closes_the_wait() -> Result<()> {
    let hub = Hub::new()?;
    let runtime = runtime()?;
    let worker = worker(&runtime, Vec::new());
    let composer = composer(&hub, &worker);
    runtime.block_on(composer.begin(binding()?, evidence("prompt-1", 0)))?;
    hub.queued_prompt("prompt-2", 5)?;
    runtime.block_on(composer.resume(binding()?, evidence("prompt-2", 10), None))?;
    assert_eq!(
        worker.worker.frames(),
        [queued_submit("2026-01-01T00:00:05+00:00"), close("resumed")]
    );
    assert_eq!(
        text(&hub.lifecycle()?, "provider_turn_key").as_deref(),
        Some("prompt-2")
    );
    Ok(())
}

/// The worker ops of a resume over a readable transcript that holds a queued prompt, on the hub
/// whose machine is `machine`.
fn ops_over_a_queued_prompt(
    machine: &str,
    change: impl FnOnce(&Hub) -> Result<()>,
) -> Result<Vec<(String, Value)>> {
    let hub = Hub::new()?;
    let runtime = runtime()?;
    let worker = worker(&runtime, Vec::new());
    let composer = composer_on(&hub, &worker, machine);
    runtime.block_on(composer.begin(binding()?, evidence("prompt-1", 0)))?;
    hub.queued_prompt("prompt-2", 5)?;
    change(&hub)?;
    let transcript = hub.project().join("transcript.jsonl");
    assert!(
        transcript.is_file(),
        "the stored path leads to a transcript"
    );
    runtime.block_on(composer.resume(binding()?, evidence("prompt-2", 10), None))?;
    Ok(worker.worker.frames())
}

#[cfg(unix)]
#[test]
fn resume_adopts_no_prompt_from_a_folder_linked_out_of_the_root() -> Result<()> {
    let ops = ops_over_a_queued_prompt(MACHINE, |hub| {
        let elsewhere = hub.home.path().join("elsewhere");
        std::fs::rename(hub.project(), &elsewhere)?;
        Ok(std::os::unix::fs::symlink(&elsewhere, hub.project())?)
    })?;
    assert_eq!(ops, [close("resumed")]);
    Ok(())
}

#[test]
fn resume_adopts_no_prompt_for_another_machines_session() -> Result<()> {
    let another_hub = "8b2f3c4d-5e6f-4071-9283-94a516273849";
    let ops = ops_over_a_queued_prompt(another_hub, |_| Ok(()))?;
    assert_eq!(ops, [close("resumed")]);
    Ok(())
}

#[test]
fn resume_without_a_queued_prompt_only_closes_the_wait() -> Result<()> {
    let hub = Hub::new()?;
    let runtime = runtime()?;
    let worker = worker(&runtime, Vec::new());
    let composer = composer(&hub, &worker);
    runtime.block_on(async {
        composer.begin(binding()?, evidence("prompt-1", 0)).await?;
        composer
            .resume(
                binding()?,
                evidence("prompt-1", 10),
                Some(ResumedTool::Start),
            )
            .await
    })?;
    assert_eq!(worker.worker.frames(), [close("resumed")]);
    assert_eq!(hub.status()?.as_deref(), Some("active"));
    Ok(())
}

/// _base.py:149-165: completed closes as resumed, ended_non_user as ambiguous and
/// user_interrupted as abandoned without settling the queued prompt it adopted; unknown closes
/// nothing. A completed end that adopts a queued prompt settles it first.
#[test]
fn end_closes_the_wait_by_disposition() -> Result<()> {
    let hub = Hub::new()?;
    let runtime = runtime()?;
    let worker = worker(&runtime, vec![Answer::Reply(json!(true)); 5]);
    let composer = composer(&hub, &worker);
    let mut observed = Vec::new();
    let mut seen = 0;
    let mut phase = |name: &str, observed: &mut Vec<_>| -> Result<()> {
        let frames = worker.worker.frames();
        observed.push((name.to_owned(), hub.status()?, frames[seen..].to_vec()));
        seen = frames.len();
        Ok(())
    };
    let end = |disposition, key, second| {
        runtime.block_on(composer.end(binding()?, disposition, evidence(key, second)))
    };
    let begin = |key, second| -> Result<()> {
        runtime.block_on(composer.begin(binding()?, evidence(key, second)))?;
        Ok(())
    };

    begin("prompt-1", 0)?;
    end(TurnDisposition::Completed, "prompt-1", 10)?;
    phase("completed", &mut observed)?;
    begin("prompt-3", 20)?;
    end(TurnDisposition::EndedNonUser, "prompt-3", 30)?;
    phase("ended_non_user", &mut observed)?;
    begin("prompt-4", 40)?;
    hub.queued_prompt("prompt-5", 45)?;
    end(TurnDisposition::UserInterrupted, "prompt-5", 50)?;
    phase("user_interrupted", &mut observed)?;
    end(TurnDisposition::Unknown, "prompt-5", 51)?;
    phase("unknown", &mut observed)?;
    begin("prompt-6", 53)?;
    hub.queued_prompt("prompt-7", 55)?;
    end(TurnDisposition::Completed, "prompt-7", 57)?;
    phase("completed adopting", &mut observed)?;

    let expected = [
        ("completed", "idle", vec![close("resumed")]),
        ("ended_non_user", "idle", vec![close("ambiguous")]),
        ("user_interrupted", "interrupted", vec![close("abandoned")]),
        ("unknown", "interrupted", Vec::new()),
        (
            "completed adopting",
            "idle",
            vec![queued_submit("2026-01-01T00:00:55+00:00"), close("resumed")],
        ),
    ]
    .map(|(name, status, frames)| (name.to_owned(), Some(status.to_owned()), frames));
    assert_eq!(observed, expected);
    Ok(())
}

/// _base.py:167-212: an entered wait opens the composer's dialog and its resolution closes it.
/// A hook without a wait token touches neither.
#[test]
fn enter_opens_and_resolve_closes_the_wait() -> Result<()> {
    let hub = Hub::new()?;
    let runtime = runtime()?;
    let worker = worker(&runtime, Vec::new());
    let composer = composer(&hub, &worker);
    runtime.block_on(composer.begin(binding()?, evidence("prompt-1", 0)))?;
    runtime.block_on(composer.enter(
        binding()?,
        WaitKind::Approval,
        "wait-1",
        evidence("prompt-1", 1),
    ))?;
    let entered = (hub.status()?, worker.worker.frames());
    runtime.block_on(composer.resolve(
        binding()?,
        "wait-1",
        WaitResolution::Abandoned,
        evidence("prompt-1", 2),
    ))?;
    let resolved = (hub.status()?, worker.worker.frames());
    runtime.block_on(async {
        composer
            .enter(binding()?, WaitKind::Input, "", evidence("prompt-1", 3))
            .await?;
        composer
            .resolve(
                binding()?,
                "",
                WaitResolution::Resumed,
                evidence("prompt-1", 4),
            )
            .await
    })?;
    let untokened = (hub.status()?, worker.worker.frames());
    let open = op("composer.open_wait", &[]);
    assert_eq!(
        [entered, resolved, untokened],
        [
            (Some("awaiting_approval".to_owned()), vec![open.clone()]),
            (
                Some("idle".to_owned()),
                vec![open.clone(), close("abandoned")]
            ),
            (Some("idle".to_owned()), vec![open, close("abandoned")]),
        ]
    );
    Ok(())
}

/// The op contract with the worker: strict params, the five admitted facts plus each op's one
/// declared extra, and no terminal, pane or text. Only a provider limit holds the composer.
#[test]
fn every_op_sends_exactly_the_admitted_facts_and_its_extra() -> Result<()> {
    let hub = Hub::new()?;
    let runtime = runtime()?;
    let worker = worker(&runtime, vec![Answer::Reply(json!(true)); 8]);
    let composer = composer(&hub, &worker);
    runtime.block_on(async {
        let binding = binding()?;
        composer.submitted(binding, at(5)).await?;
        composer.clear_submit(binding, at(6)).await?;
        composer.queued_submitted(binding, at(7)).await?;
        composer.open_wait(binding).await?;
        for resolution in [
            WaitResolution::Resumed,
            WaitResolution::Abandoned,
            WaitResolution::Ambiguous,
        ] {
            composer.close_wait(binding, resolution).await?;
        }
        for reason in [
            BlockReason::Gap,
            BlockReason::Interrupt,
            BlockReason::ProviderLimit,
            BlockReason::Untracked,
        ] {
            composer.hold(binding, reason).await?;
        }
        anyhow::Ok(())
    })?;
    assert_eq!(
        worker.worker.frames(),
        [
            op("composer.record_submit", &[]),
            op("composer.record_submit", &[]),
            queued_submit("2026-01-01T00:00:07+00:00"),
            op("composer.open_wait", &[]),
            close("resumed"),
            close("abandoned"),
            close("ambiguous"),
            op("composer.block", &[("reason", "provider_limit")]),
        ]
    );
    Ok(())
}

/// Every warning logged on this thread while the guard is held: its message and the names of
/// any other fields.
#[derive(Clone, Default)]
struct Warnings(Arc<Mutex<Vec<Warning>>>);

/// One warning: its message and the names of its other fields.
type Warning = (String, Vec<String>);

impl Warnings {
    fn capture() -> (Self, tracing::subscriber::DefaultGuard) {
        use tracing_subscriber::layer::SubscriberExt as _;
        let warnings = Self::default();
        let subscriber = tracing_subscriber::Registry::default().with(warnings.clone());
        (warnings, tracing::subscriber::set_default(subscriber))
    }

    fn taken(&self) -> Vec<Warning> {
        std::mem::take(&mut *self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

#[derive(Default)]
struct Fields {
    message: String,
    others: Vec<String>,
}

impl tracing::field::Visit for Fields {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.message = format!("{value:?}");
        } else {
            self.others.push(format!("{}={value:?}", field.name()));
        }
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Warnings {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        if *event.metadata().level() != tracing::Level::WARN {
            return;
        }
        let mut fields = Fields::default();
        event.record(&mut fields);
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((fields.message, fields.others));
    }
}

fn warned(message: &str, times: usize) -> Vec<(String, Vec<String>)> {
    vec![(message.to_owned(), Vec::new()); times]
}

/// The one warning of a failed op: which op, whose seat and the fixed class of the failure.
fn failed(op: ComposerOp, kind: &str) -> Warning {
    (
        OP_FAILED.to_owned(),
        vec![
            format!("op={:?}", op.name()),
            format!("session={SESSION}"),
            format!("kind={kind:?}"),
        ],
    )
}

/// The contract's error side: a worker error and a reply other than true each return Ok after one
/// warning that names the op, the session and the class, and never the
/// worker's own text.
#[test]
fn a_failed_or_refused_op_warns_once_with_its_class_and_succeeds() -> Result<()> {
    let hub = Hub::new()?;
    let runtime = runtime()?;
    let worker = worker(
        &runtime,
        vec![
            Answer::Error("op_failed", "composer guard mismatch"),
            Answer::Reply(json!(false)),
            Answer::Reply(json!(true)),
        ],
    );
    let attached = composer(&hub, &worker);
    let detached = WorkerTurnComposer::new(
        Arc::clone(&hub.pool),
        WorkerOps::<FakeWorker>::new(watch::channel(None).1),
        Arc::new(|_| {}),
        Arc::new(|| None),
    );
    let (warnings, _guard) = Warnings::capture();
    let results = runtime.block_on(async {
        let binding = binding()?;
        anyhow::Ok([
            attached.submitted(binding, at(5)).await.is_ok(),
            attached.open_wait(binding).await.is_ok(),
            attached.clear_submit(binding, at(5)).await.is_ok(),
            detached.open_wait(binding).await.is_ok(),
        ])
    })?;
    assert_eq!(results, [true; 4]);
    assert_eq!(
        warnings.taken(),
        [
            failed(ComposerOp::RecordSubmit, "op_failed"),
            failed(ComposerOp::OpenWait, "answered_false"),
            failed(ComposerOp::OpenWait, "no_worker"),
        ]
    );
    Ok(())
}

/// The worker answers a close false when the seat has no open dialog, which is the usual case,
/// and Python logs nothing then.
#[test]
fn a_close_with_no_open_dialog_is_silent() -> Result<()> {
    let hub = Hub::new()?;
    let runtime = runtime()?;
    let worker = worker(&runtime, vec![Answer::Reply(json!(false))]);
    let composer = composer(&hub, &worker);
    let (warnings, _guard) = Warnings::capture();
    runtime.block_on(async {
        composer
            .close_wait(binding()?, WaitResolution::Resumed)
            .await
    })?;
    assert_eq!(worker.worker.frames(), [close("resumed")]);
    assert_eq!(warnings.taken(), warned(OP_FAILED, 0));
    Ok(())
}

/// _base.py:122-212: a reducer failure is logged and swallowed, and the composer half runs as
/// if the write had applied. A stored generation past i64 fails every reducer write.
#[test]
fn a_reducer_error_still_runs_the_composer_half() -> Result<()> {
    let hub = Hub::new()?;
    hub.sql(&format!(
        "INSERT INTO attention_states (entry_id, session_id, attention_id, since, payload)
             VALUES ('session:{SESSION}', '{SESSION}', 'attention-1', now(),
                     '{{\"turn_lifecycle\": {{\"generation\": 99999999999999999999}}}}');"
    ))?;
    let runtime = runtime()?;
    let worker = worker(&runtime, vec![Answer::Reply(json!(true)); 4]);
    let composer = composer(&hub, &worker);
    let (warnings, _guard) = Warnings::capture();
    let began = runtime.block_on(async {
        let binding = binding()?;
        let began = composer.begin(binding, evidence("prompt-1", 0)).await?;
        composer
            .resume(binding, evidence("prompt-1", 1), None)
            .await?;
        composer
            .end(binding, TurnDisposition::Completed, evidence("prompt-1", 2))
            .await?;
        composer
            .enter(
                binding,
                WaitKind::Approval,
                "wait-1",
                evidence("prompt-1", 3),
            )
            .await?;
        composer
            .resolve(
                binding,
                "wait-1",
                WaitResolution::Abandoned,
                evidence("prompt-1", 4),
            )
            .await?;
        anyhow::Ok(began)
    })?;
    assert_eq!(began, None);
    assert_eq!(
        worker.worker.frames(),
        [
            close("resumed"),
            close("resumed"),
            op("composer.open_wait", &[]),
            close("abandoned"),
        ]
    );
    assert_eq!(warnings.taken(), warned(REDUCER_FAILED, 5));
    assert_eq!(hub.status()?.as_deref(), Some("idle"));
    Ok(())
}

/// L5's attested turns read the open generation through the composer; the read sends no op.
#[test]
fn generation_reads_the_open_turn_without_an_op() -> Result<()> {
    let hub = Hub::new()?;
    let runtime = runtime()?;
    let worker = worker(&runtime, Vec::new());
    let composer = composer(&hub, &worker);
    let generations = runtime.block_on(async {
        let binding = binding()?;
        let before = composer.generation(binding).await?;
        composer.begin(binding, evidence("prompt-1", 0)).await?;
        let first = composer.generation(binding).await?;
        composer.begin(binding, evidence("prompt-2", 1)).await?;
        let second = composer.generation(binding).await?;
        anyhow::Ok([before, first, second])
    })?;
    assert_eq!(generations, [None, Some(1), Some(2)]);
    assert_eq!(worker.worker.frames(), Vec::<(String, Value)>::new());
    Ok(())
}

/// The lanes context's turns slot is this lane's composer over serve's handles: with no worker
/// attached, the reducer half still writes and reads back.
#[test]
fn the_lanes_turns_slot_is_the_worker_composer() -> Result<()> {
    let hub = Hub::new()?;
    let (_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let handles = LaneHandles {
        comms_mirror_read: None,
        attached_speech: None,
        pool: Arc::clone(&hub.pool),
        home: hub.home.path().to_path_buf(),
        user_home: hub.home.path().to_path_buf(),
        hub: Uuid::parse_str(MACHINE)?,
        config,
        publisher: Arc::new(BroadcastBrokerPublisher::new(BroadcastBroker::default())),
        worker_ops: Arc::new(WorkerOps::new(watch::channel(None).1)),
        activity: Arc::new(ActivityPulse::default()),
        transcripts: Arc::new(TranscriptHost::new(
            Arc::clone(&hub.pool),
            hub.home.path().to_path_buf(),
        )),
        stop: StopControl::new().0,
        attention: Arc::new(AttentionStore::new(
            Arc::clone(&hub.pool),
            || (Utc::now(), std::time::Instant::now()),
            |_| Box::pin(async {}),
        )),
        tools: Arc::new(NativeToolsSlot::default()),
        status: Arc::new(StatusWorker(Arc::new(|_, _| {}))),
        wake: Arc::new(LiveWakeDispatcher::default()),
        recovery: Arc::new(RecoveryJobs::new()),
        drain: None,
        coordinator: Arc::new(SessionCoordinator::default()),
        hold_open_interactions: None,
        broker: BroadcastBroker::default(),
    };
    let lanes = Lanes::build(handles, None);
    let runtime = runtime()?;
    let (applied, generation) = runtime.block_on(async {
        let binding = binding()?;
        let transition = lanes
            .turns()
            .begin(binding, evidence("prompt-1", 0))
            .await?;
        let generation = lanes.turns().generation(binding).await?;
        anyhow::Ok((transition.map(|transition| transition.applied), generation))
    })?;
    assert_eq!((applied, generation), (Some(true), Some(1)));
    assert_eq!(hub.status()?.as_deref(), Some("active"));
    Ok(())
}

/// A paused clock, for rows that run an op to its deadline and touch no database.
fn paused_runtime() -> Result<Runtime> {
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()?)
}

/// How many probe frames [`fill_link`] sends: one in flight and a full queue.
const PROBES: usize = QUEUE_DEPTH + 1;

/// Fills the worker's link until the fake's first, held, answer is released.
async fn fill_link(worker: &Rig) {
    for _ in 0..PROBES {
        let ops = worker.ops.clone();
        tokio::spawn(async move {
            let far = Instant::now() + Duration::from_secs(100);
            let _ = ops.invoke("probe.op", json!({}), far).await;
        });
        // The driver takes the first call off the queue before the last one needs the room.
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

/// The ops written after [`fill_link`]'s probes.
fn after_probes(worker: &Rig) -> Vec<String> {
    worker.worker.ops().into_iter().skip(PROBES).collect()
}

/// The turn lane's call that sends only `op`.
fn send<'a>(
    composer: &'a WorkerTurnComposer<FakeWorker>,
    binding: WakeBinding<'a>,
    op: ComposerOp,
) -> BoxFut<'a, Result<()>> {
    match op {
        ComposerOp::RecordSubmit => composer.submitted(binding, at(5)),
        ComposerOp::RecordQueuedSubmit => composer.queued_submitted(binding, at(5)),
        ComposerOp::OpenWait => composer.open_wait(binding),
        ComposerOp::CloseWait => composer.close_wait(binding, WaitResolution::Resumed),
        ComposerOp::Block => composer.hold(binding, BlockReason::ProviderLimit),
    }
}

/// Once the worker has answered a close, a resume with no open since owes it nothing.
#[test]
fn a_second_resume_sends_no_close() -> Result<()> {
    let hub = Hub::new()?;
    let runtime = runtime()?;
    for reply in [true, false] {
        let worker = worker(&runtime, vec![Answer::Reply(json!(reply)); 2]);
        let composer = composer(&hub, &worker);
        runtime.block_on(async {
            composer.begin(binding()?, evidence("prompt-1", 0)).await?;
            for second in [10, 11] {
                composer
                    .resume(binding()?, evidence("prompt-1", second), None)
                    .await?;
            }
            anyhow::Ok(())
        })?;
        assert_eq!(worker.worker.frames(), [close("resumed")], "reply {reply}");
    }
    Ok(())
}

/// A close that failed closed nothing, so the next tool event sends it again. A person may have
/// typed into the wait it left open, so the retry says "ambiguous" and the ledger keeps that text.
/// Python says "resumed" again and drops it.
#[test]
fn a_failed_close_is_sent_again() -> Result<()> {
    let hub = Hub::new()?;
    let runtime = runtime()?;
    let worker = worker(
        &runtime,
        vec![
            Answer::Error("op_failed", "composer terminal lookup failed"),
            Answer::Reply(json!(true)),
        ],
    );
    let composer = composer(&hub, &worker);
    let (warnings, _guard) = Warnings::capture();
    runtime.block_on(async {
        for second in [10, 11, 12] {
            composer
                .resume(binding()?, evidence("prompt-1", second), None)
                .await?;
        }
        anyhow::Ok(())
    })?;
    assert_eq!(
        worker.worker.frames(),
        [close("resumed"), close("ambiguous")],
        "the failed close, then the one that was answered"
    );
    assert_eq!(
        warnings.taken(),
        [failed(ComposerOp::CloseWait, "op_failed")]
    );
    Ok(())
}

#[test]
fn closes_are_recorded_per_session() -> Result<()> {
    let hub = Hub::new()?;
    let runtime = runtime()?;
    let worker = worker(&runtime, vec![Answer::Reply(json!(true)); 3]);
    let composer = composer(&hub, &worker);
    let other = WakeBinding {
        session: Uuid::parse_str("99999999-2222-4333-8444-555555555555")?,
        ..binding()?
    };
    runtime.block_on(async {
        for (second, seat) in [(10, binding()?), (11, binding()?), (12, other)] {
            composer
                .resume(seat, evidence("prompt-1", second), None)
                .await?;
        }
        anyhow::Ok(())
    })?;
    let seats: Vec<Value> = worker
        .worker
        .frames()
        .into_iter()
        .map(|(_, params)| params["session_id"].clone())
        .collect();
    assert_eq!(seats, [json!(SESSION), json!(other.session.to_string())]);
    Ok(())
}

#[test]
fn an_open_after_a_recorded_close_owes_another() -> Result<()> {
    let hub = Hub::new()?;
    let runtime = runtime()?;
    let worker = worker(&runtime, vec![Answer::Reply(json!(true)); 4]);
    let composer = composer(&hub, &worker);
    runtime.block_on(async {
        composer
            .resume(binding()?, evidence("prompt-1", 10), None)
            .await?;
        composer.open_wait(binding()?).await?;
        for second in [11, 12] {
            composer
                .resume(binding()?, evidence("prompt-1", second), None)
                .await?;
        }
        anyhow::Ok(())
    })?;
    assert_eq!(
        worker.worker.ops(),
        [
            "composer.close_wait",
            "composer.open_wait",
            "composer.close_wait"
        ]
    );
    Ok(())
}

/// Only a resume skips. A turn end, a close and a resolve always send theirs.
#[test]
fn only_a_resume_skips_a_recorded_close() -> Result<()> {
    let hub = Hub::new()?;
    let runtime = runtime()?;
    let worker = worker(&runtime, vec![Answer::Reply(json!(true)); 5]);
    let composer = composer(&hub, &worker);
    runtime.block_on(async {
        for second in [10, 11] {
            composer
                .resume(binding()?, evidence("prompt-1", second), None)
                .await?;
        }
        composer
            .end(
                binding()?,
                TurnDisposition::Completed,
                evidence("prompt-1", 12),
            )
            .await?;
        composer
            .close_wait(binding()?, WaitResolution::Abandoned)
            .await?;
        composer
            .resolve(
                binding()?,
                "wait-1",
                WaitResolution::Ambiguous,
                evidence("prompt-1", 13),
            )
            .await
    })?;
    assert_eq!(
        worker.worker.frames(),
        [
            close("resumed"),
            close("resumed"),
            close("abandoned"),
            close("ambiguous")
        ],
        "one resume, then the end, the close and the resolve"
    );
    Ok(())
}

/// The ledger's open waits outlive its worker, so a new generation is asked once.
#[test]
fn a_new_worker_generation_is_sent_one_close() -> Result<()> {
    let hub = Hub::new()?;
    let runtime = runtime()?;
    let first = worker(&runtime, vec![Answer::Reply(json!(true)); 2]);
    let second = {
        let _entered = runtime.enter();
        rig_at(8, vec![Answer::Reply(json!(true)); 2])
    };
    let (attached, current) = watch::channel(Some(first.ops.clone()));
    let composer = WorkerTurnComposer::new(
        Arc::clone(&hub.pool),
        WorkerOps::new(current),
        Arc::new(|_| {}),
        Arc::new(|| None),
    );
    runtime.block_on(async {
        for second in [10, 11] {
            composer
                .resume(binding()?, evidence("prompt-1", second), None)
                .await?;
        }
        attached.send_replace(Some(second.ops.clone()));
        for second in [12, 13] {
            composer
                .resume(binding()?, evidence("prompt-1", second), None)
                .await?;
        }
        anyhow::Ok(())
    })?;
    assert_eq!(
        (first.worker.frames(), second.worker.frames()),
        (vec![close("resumed")], vec![close("resumed")])
    );
    Ok(())
}

/// A close answered after a newer open says nothing about that open's wait.
#[test]
fn a_late_close_reply_keeps_a_newer_wait() -> Result<()> {
    let hub = Hub::new()?;
    let runtime = runtime()?;
    let mut answers = vec![Answer::Held(json!(true))];
    answers.extend(vec![Answer::Reply(json!(true)); 3]);
    let worker = worker(&runtime, answers);
    let composer = composer(&hub, &worker);
    runtime.block_on(async {
        let closing = composer.resume(binding()?, evidence("prompt-1", 10), None);
        let opening = async {
            while worker.worker.frames().is_empty() {
                tokio::task::yield_now().await;
            }
            let mut open = composer.open_wait(binding()?);
            // One poll starts the open while the close is still unanswered.
            let early = tokio::select! {
                biased;
                done = &mut open => Some(done),
                () = std::future::ready(()) => None,
            };
            worker.worker.release();
            match early {
                Some(done) => done,
                None => open.await,
            }
        };
        let (closed, opened) = tokio::join!(closing, opening);
        closed?;
        opened?;
        for second in [11, 12] {
            composer
                .resume(binding()?, evidence("prompt-1", second), None)
                .await?;
        }
        anyhow::Ok(())
    })?;
    assert_eq!(
        worker.worker.ops(),
        [
            "composer.close_wait",
            "composer.open_wait",
            "composer.close_wait"
        ]
    );
    Ok(())
}

/// Python's in-process call cannot be refused by a busy link, so an op that was never written
/// is tried again.
#[test]
fn an_op_refused_by_a_full_link_is_retried() -> Result<()> {
    let hub = Hub::new()?;
    for op in [
        ComposerOp::RecordSubmit,
        ComposerOp::RecordQueuedSubmit,
        ComposerOp::OpenWait,
        ComposerOp::Block,
    ] {
        let runtime = paused_runtime()?;
        let mut answers = vec![Answer::Held(Value::Null)];
        answers.extend(vec![Answer::Reply(json!(true)); PROBES]);
        let worker = worker(&runtime, answers);
        let composer = composer(&hub, &worker);
        let (warnings, _guard) = Warnings::capture();
        runtime.block_on(async {
            fill_link(&worker).await;
            let freed = async {
                tokio::time::advance(Duration::from_millis(120)).await;
                worker.worker.release();
            };
            tokio::join!(send(&composer, binding()?, op), freed).0
        })?;
        assert_eq!(after_probes(&worker), [op.name()]);
        assert_eq!(warnings.taken(), warned(OP_FAILED, 0), "{op:?}");
    }
    Ok(())
}

/// The one warning for a provider-limit hold that was never written (COORD-26902-N1).
fn hold_dropped() -> Vec<(String, Vec<String>)> {
    vec![(
        "Provider limit hold was never sent".to_owned(),
        vec![
            format!("session={SESSION}"),
            "kind=\"provider_limit\"".to_owned(),
        ],
    )]
}

/// A worker restart is when a provider-limit hold is likeliest to be lost, so the hold waits its
/// 5 s for a worker. A submit waits longer, outside its hook (`worker_gap`). Every other op still
/// gives up at once.
#[test]
fn a_hold_with_no_worker_waits_for_one() -> Result<()> {
    let hub = Hub::new()?;
    for (op, attaches, frames, waits, logged) in [
        (
            ComposerOp::Block,
            true,
            vec!["composer.block"],
            false,
            vec![],
        ),
        (ComposerOp::Block, false, vec![], true, hold_dropped()),
        (
            ComposerOp::OpenWait,
            true,
            vec![],
            false,
            vec![failed(ComposerOp::OpenWait, "no_worker")],
        ),
    ] {
        let runtime = paused_runtime()?;
        let worker = worker(&runtime, vec![Answer::Reply(json!(true))]);
        let (attached, current) = watch::channel(None);
        let composer = WorkerTurnComposer::new(
            Arc::clone(&hub.pool),
            WorkerOps::new(current),
            Arc::new(|_| {}),
            Arc::new(|| None),
        );
        let (warnings, _guard) = Warnings::capture();
        let waited = runtime.block_on(async {
            let started = Instant::now();
            let sending = async {
                send(&composer, binding()?, op).await?;
                anyhow::Ok(started.elapsed())
            };
            let attaching = async {
                tokio::time::advance(Duration::from_millis(120)).await;
                if attaches {
                    attached.send_replace(Some(worker.ops.clone()));
                }
            };
            tokio::join!(sending, attaching).0
        })?;
        let case = format!("{op:?}, a worker attaches: {attaches}, waited {waited:?}");
        assert_eq!(worker.worker.ops(), frames, "{case}");
        assert_eq!(warnings.taken(), logged, "{case}");
        assert_eq!(waited >= Duration::from_millis(4900), waits, "{case}");
        assert!(waited <= Duration::from_millis(5100), "{case}");
    }
    Ok(())
}

/// A never-written op is dropped when its 5 s are used, with one warning. A close is not
/// retried, because the next tool event sends it again. A dropped provider-limit hold names its
/// seat (COORD-26902-N1).
#[test]
fn an_op_never_written_is_dropped_at_the_deadline() -> Result<()> {
    let hub = Hub::new()?;
    for (op, waits, logged) in [
        (
            ComposerOp::RecordSubmit,
            true,
            vec![failed(ComposerOp::RecordSubmit, "queue_full")],
        ),
        (
            ComposerOp::CloseWait,
            false,
            vec![failed(ComposerOp::CloseWait, "queue_full")],
        ),
        (ComposerOp::Block, true, hold_dropped()),
    ] {
        let runtime = paused_runtime()?;
        let worker = worker(&runtime, vec![Answer::Held(Value::Null)]);
        let composer = composer(&hub, &worker);
        let (warnings, _guard) = Warnings::capture();
        let waited = runtime.block_on(async {
            fill_link(&worker).await;
            let started = Instant::now();
            send(&composer, binding()?, op).await?;
            anyhow::Ok(started.elapsed())
        })?;
        assert_eq!(
            waited >= Duration::from_millis(4900),
            waits,
            "{op:?} waited {waited:?}"
        );
        assert!(waited <= Duration::from_millis(5100), "{op:?} {waited:?}");
        assert_eq!(worker.worker.ops(), ["probe.op"], "{op:?} wrote no frame");
        assert_eq!(warnings.taken(), logged, "{op:?}");
    }
    Ok(())
}

/// A written op's outcome is unknown once its deadline passes: it is not sent again, and the
/// worker stays.
#[test]
fn a_slow_op_is_sent_once_and_keeps_the_worker() -> Result<()> {
    let hub = Hub::new()?;
    let runtime = paused_runtime()?;
    let mut worker = worker(&runtime, vec![Answer::Held(json!(true))]);
    let composer = composer(&hub, &worker);
    runtime.block_on(async { composer.submitted(binding()?, at(5)).await })?;
    assert_eq!(worker.worker.ops(), ["composer.record_submit"]);
    assert!(
        worker.retires.try_recv().is_err(),
        "a late composer op asks for no new worker"
    );
    Ok(())
}

#[test]
fn a_dropped_hold_is_set_by_the_next_provider_limit() -> Result<()> {
    let hub = Hub::new()?;
    let runtime = paused_runtime()?;
    let mut answers = vec![Answer::Held(Value::Null)];
    answers.extend(vec![Answer::Reply(json!(true)); PROBES]);
    let worker = worker(&runtime, answers);
    let composer = composer(&hub, &worker);
    let before = runtime.block_on(async {
        fill_link(&worker).await;
        composer
            .hold(binding()?, BlockReason::ProviderLimit)
            .await?;
        let before = worker.worker.ops();
        worker.worker.release();
        while worker.worker.ops().len() < PROBES {
            tokio::task::yield_now().await;
        }
        composer
            .hold(binding()?, BlockReason::ProviderLimit)
            .await?;
        anyhow::Ok(before)
    })?;
    assert_eq!(before, ["probe.op"], "the first hold was dropped");
    assert_eq!(after_probes(&worker), ["composer.block"]);
    Ok(())
}

/// A hold that was written and failed gets the common warning. No warning carries the worker's
/// text.
#[test]
fn a_written_hold_that_fails_keeps_the_common_warning() -> Result<()> {
    let hub = Hub::new()?;
    let runtime = runtime()?;
    let worker = worker(
        &runtime,
        vec![Answer::Error("op_failed", "MARKER-provider-text")],
    );
    let composer = composer(&hub, &worker);
    let (warnings, _guard) = Warnings::capture();
    runtime.block_on(async { composer.hold(binding()?, BlockReason::ProviderLimit).await })?;
    let logged = warnings.taken();
    assert!(!format!("{logged:?}").contains("MARKER"));
    assert_eq!(logged, [failed(ComposerOp::Block, "op_failed")]);
    Ok(())
}

/// Real dialogs open through `enter`, so it owes the next resume a close as `open_wait` does.
#[test]
fn an_entered_wait_owes_another_close() -> Result<()> {
    let hub = Hub::new()?;
    let runtime = runtime()?;
    let worker = worker(&runtime, vec![Answer::Reply(json!(true)); 3]);
    let composer = composer(&hub, &worker);
    runtime.block_on(async {
        composer
            .resume(binding()?, evidence("prompt-1", 10), None)
            .await?;
        composer
            .enter(
                binding()?,
                WaitKind::Approval,
                "wait-1",
                evidence("prompt-1", 11),
            )
            .await?;
        composer
            .resume(binding()?, evidence("prompt-1", 12), None)
            .await
    })?;
    assert_eq!(
        worker.worker.ops(),
        [
            "composer.close_wait",
            "composer.open_wait",
            "composer.close_wait"
        ]
    );
    Ok(())
}

/// A close sent and answered while an open waits for room on the link says nothing about that
/// open's wait.
#[test]
fn an_open_overtaken_by_a_close_owes_another() -> Result<()> {
    let hub = Hub::new()?;
    let runtime = runtime()?;
    let mut answers = vec![Answer::Held(Value::Null)];
    answers.extend(vec![Answer::Reply(json!(true)); PROBES + 2]);
    let worker = worker(&runtime, answers);
    let composer = composer(&hub, &worker);
    runtime.block_on(async {
        fill_link(&worker).await;
        let mut open = composer.open_wait(binding()?);
        // One poll has the full link refuse the open, which is not polled again until the
        // close is answered.
        tokio::select! {
            biased;
            done = &mut open => done?,
            () = std::future::ready(()) => {}
        }
        worker.worker.release();
        while worker.worker.ops().len() < PROBES {
            tokio::task::yield_now().await;
        }
        composer
            .resume(binding()?, evidence("prompt-1", 10), None)
            .await?;
        open.await?;
        composer
            .resume(binding()?, evidence("prompt-1", 11), None)
            .await
    })?;
    assert_eq!(
        after_probes(&worker),
        [
            "composer.close_wait",
            "composer.open_wait",
            "composer.close_wait"
        ]
    );
    Ok(())
}

/// A hold the worker never answers, or refuses as not ready, was written, so it is never sent
/// again and its warning does not call it unsent.
#[test]
fn a_written_hold_is_sent_once() -> Result<()> {
    let hub = Hub::new()?;
    for (case, answer, kind) in [
        ("unanswered", Answer::Wedged, "deadline_after_frame"),
        (
            "refused",
            Answer::Error("not_ready", "worker is not ready"),
            "worker_not_ready",
        ),
    ] {
        let runtime = paused_runtime()?;
        let worker = worker(&runtime, vec![answer, Answer::Reply(json!(true))]);
        let composer = composer(&hub, &worker);
        let (warnings, _guard) = Warnings::capture();
        runtime.block_on(async { composer.hold(binding()?, BlockReason::ProviderLimit).await })?;
        assert_eq!(worker.worker.ops(), ["composer.block"], "{case}");
        assert_eq!(
            warnings.taken(),
            [failed(ComposerOp::Block, kind)],
            "{case}"
        );
    }
    Ok(())
}
