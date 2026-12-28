//! SessionEnd effects through the composed native door.

use super::super::{
    Delivery, EXTERNAL, HUB, Hub, Logs, PROJECT, Parts, Recorder, SESSION, allow, binding,
    binding_with_summary_model, run,
};
use anyhow::{Result, anyhow};
use gobby_core::hook_ledger::{EpochScope, Ledger};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_core::write_fence::WriteFence;
use gobby_daemon::front_door::hook_execution::lanes::{LaneOverrides, Lanes};
use gobby_daemon::hook_handlers::composer::end_ports::{
    EndDecision, EndDecisionError, EndRun, EndServices,
};
use gobby_daemon::hook_handlers::composer::provider_recovery::WakeBinding;
use gobby_daemon::hook_handlers::session_end::{SessionEndStep, SessionEndTerminal};
use gobby_ingress::adapter_execution::{AdapterExecution, AdapterExecutionError};
use gobby_ingress::replay_decision::{ReplayRequest, decide_admitted_replay};
use gobby_ingress::seams::HandlerError;
use gobby_ingress::{Door, Replay, ReplayOutcome};
use gobby_sessions::end_status::{EndDisposition, EndStatusOutcome, end_session_status_in};
use gobby_sessions::hook_rows::HookMutationScope;
use gobby_sessions::ports::{
    SummaryModel, SummaryModelFailure, SummaryModelPort, SummaryModelRequest,
};
use gobby_sessions::processor::Processor;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

mod stop_join;

const DEPLOYMENT: &str = "64a6bd10-7110-4c21-942f-0619bfeaaaf1";
const TERMINAL: &str = "64a6bd10-7110-4c21-942f-0619bfeaaa30";
const TASK: &str = "64a6bd10-7110-4c21-942f-0619bfeaaa31";
const SUCCESSOR: &str = "64a6bd10-7110-4c21-942f-0619bfeaaa32";
const RUN: &str = "64a6bd10-7110-4c21-942f-0619bfeaaa33";
const QUEUED_AT: &str = "2026-12-19T12:00:00Z";
pub(super) const ENVELOPE_ID: &str = "n-1766145600000-session-end-fixture";
const PRIVATE_AUTOLINK_VALUE: &str = "private-auto-link-fixture-value";

#[derive(Default)]
struct FailedSummary(AtomicUsize);

impl SummaryModel for FailedSummary {
    fn generate(&self, _: SummaryModelRequest) -> BoxFut<'_, Result<String, SummaryModelFailure>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Err(SummaryModelFailure::Failed) })
    }
}

/// A hub whose serve pool holds the write fence, as production's does.
pub(super) fn fenced_hub() -> Result<Hub> {
    let mut hub = Hub::new(Some(HUB))?;
    let settings = PoolSettings {
        max_size: 4,
        application_name: "gobby-gdaemon-session-end-test".to_owned(),
        acquire_timeout: Duration::from_secs(5),
    };
    let pool = Pool::build(hub.database.url(), settings)?;
    hub.replace_pool(pool.with_fence(WriteFence::new(DEPLOYMENT, 1)));
    connect_readwrite_without_grant(hub.database.url())?.batch_execute(&format!(
        "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
         VALUES ('{DEPLOYMENT}', 1, 'synthetic')"
    ))?;
    Ok(hub)
}

fn summary_hub() -> Result<Hub> {
    summarized(fenced_hub()?)
}

/// `hub` with the ended session and a transcript to summarize.
fn summarized(mut hub: Hub) -> Result<Hub> {
    hub.transcripts = hub.transcripts.clone().with_user_home(hub.home.clone());
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let directory = hub.home.join(".claude/projects/end-fixture");
    std::fs::create_dir_all(&directory)?;
    let path = directory.join(format!("{EXTERNAL}.jsonl"));
    let user = json!({"type": "user", "uuid": "end-user", "timestamp": QUEUED_AT,
        "message": {"role": "user", "content": "Summarize the test conversation."}});
    let assistant = json!({"type": "assistant", "uuid": "end-assistant", "timestamp": "2026-12-19T12:00:01Z",
        "message": {"role": "assistant", "content": [{"type": "text", "text": "The test conversation ended."}]}});
    std::fs::write(&path, format!("{user}\n{assistant}\n"))?;
    connect_readwrite_without_grant(hub.database.url())?.execute(
        "UPDATE sessions SET transcript_path = $2 WHERE id::text = $1",
        &[
            &SESSION,
            &path
                .to_str()
                .ok_or_else(|| anyhow!("UTF-8 transcript path"))?,
        ],
    )?;
    Ok(hub)
}

async fn expire_from_status_owner(hub: &Hub) -> Result<EndStatusOutcome> {
    let scope = HookMutationScope {
        machine_id: uuid::Uuid::parse_str(HUB)?,
        project_id: uuid::Uuid::parse_str(PROJECT)?,
    };
    let session = uuid::Uuid::parse_str(SESSION)?;
    hub.pool
        .transaction(None, async |transaction| {
            Ok(end_session_status_in(
                transaction,
                session,
                scope,
                EndDisposition::Ordinary,
                Arc::new(|_| {}),
            )
            .await?)
        })
        .await
}

struct FailingAutoLink(Lanes);

impl EndServices for FailingAutoLink {
    fn apply<'a>(
        &'a self,
        owner: WakeBinding<'a>,
        step: SessionEndStep<'a>,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        if matches!(step, SessionEndStep::EnqueueAutoLink { .. }) {
            return Box::pin(async {
                Err(HandlerError::SeamUnavailable {
                    message: PRIVATE_AUTOLINK_VALUE.into(),
                })
            });
        }
        self.0.end_services().apply(owner, step)
    }

    fn attested_turns<'a>(
        &'a self,
        owner: WakeBinding<'a>,
    ) -> BoxFut<'a, Result<u32, HandlerError>> {
        self.0.end_services().attested_turns(owner)
    }

    fn workflow_cleanup_available(&self) -> Result<bool, HandlerError> {
        self.0.end_services().workflow_cleanup_available()
    }

    fn live_terminal<'a>(
        &'a self,
        owner: WakeBinding<'a>,
    ) -> BoxFut<'a, Result<Option<SessionEndTerminal>, HandlerError>> {
        self.0.end_services().live_terminal(owner)
    }

    fn admit_run<'a>(
        &'a self,
        owner: WakeBinding<'a>,
    ) -> BoxFut<'a, Result<Option<EndRun<'a>>, HandlerError>> {
        self.0.end_services().admit_run(owner)
    }

    fn decision<'a>(
        &'a self,
        owner: WakeBinding<'a>,
        run_id: uuid::Uuid,
        attested_turns: Option<u32>,
    ) -> BoxFut<'a, Result<EndDecision, EndDecisionError>> {
        self.0
            .end_services()
            .decision(owner, run_id, attested_turns)
    }
}

/// Moves the bound session to another project at the first step, after the delivery is bound and
/// before the status write, and records every step asked of the services after the move.
struct MovedProject {
    lanes: Lanes,
    pool: Arc<Pool>,
    later: Mutex<Vec<String>>,
}

impl EndServices for MovedProject {
    fn apply<'a>(
        &'a self,
        owner: WakeBinding<'a>,
        step: SessionEndStep<'a>,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        if step != SessionEndStep::MarkRecentlyHandled {
            self.later.lock().unwrap().push(format!("{step:?}"));
        }
        self.lanes.end_services().apply(owner, step)
    }

    fn attested_turns<'a>(
        &'a self,
        owner: WakeBinding<'a>,
    ) -> BoxFut<'a, Result<u32, HandlerError>> {
        self.lanes.end_services().attested_turns(owner)
    }

    fn workflow_cleanup_available(&self) -> Result<bool, HandlerError> {
        self.lanes.end_services().workflow_cleanup_available()
    }

    fn live_terminal<'a>(
        &'a self,
        owner: WakeBinding<'a>,
    ) -> BoxFut<'a, Result<Option<SessionEndTerminal>, HandlerError>> {
        self.lanes.end_services().live_terminal(owner)
    }

    fn admit_run<'a>(
        &'a self,
        owner: WakeBinding<'a>,
    ) -> BoxFut<'a, Result<Option<EndRun<'a>>, HandlerError>> {
        self.lanes.end_services().admit_run(owner)
    }

    fn decision<'a>(
        &'a self,
        owner: WakeBinding<'a>,
        run_id: uuid::Uuid,
        attested_turns: Option<u32>,
    ) -> BoxFut<'a, Result<EndDecision, EndDecisionError>> {
        Box::pin(async move {
            let decision = self
                .lanes
                .end_services()
                .decision(owner, run_id, attested_turns)
                .await?;
            let moved = async {
                let client = self.pool.get().await?;
                let project = uuid::Uuid::parse_str(super::super::NODE_PROJECT)?;
                let update = "UPDATE sessions SET project_id = $2 WHERE id = $1";
                anyhow::Ok(client.execute(update, &[&owner.session, &project]).await?)
            };
            assert_eq!(moved.await.expect("move the session's project"), 1);
            Ok(decision)
        })
    }
}

struct EndServicesOverride(Arc<dyn EndServices + Send + Sync>);

impl LaneOverrides for EndServicesOverride {
    fn end_services(&self) -> Option<Arc<dyn EndServices + Send + Sync>> {
        Some(self.0.clone())
    }
}

struct RegisteredProcessor(Arc<Processor>);

impl LaneOverrides for RegisteredProcessor {
    fn processor(&self) -> Option<Arc<Processor>> {
        Some(Arc::clone(&self.0))
    }
}

fn register_processor(hub: &Hub, session: uuid::Uuid) -> Result<Arc<RegisteredProcessor>> {
    let handles = super::super::seam::handles(hub)?;
    let lanes = Lanes::build(handles, None);
    let processor = lanes
        .processor()
        .ok_or_else(|| anyhow!("missing processor"))?;
    let directory = hub.home.join(".claude/projects/end-fixture");
    std::fs::create_dir_all(&directory)?;
    let transcript = directory.join(format!("{session}.jsonl"));
    std::fs::write(&transcript, "")?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime
        .block_on(processor.register(session, &transcript, "claude"))
        .map_err(|error| anyhow!("processor registration failed: {error:?}"))?;
    assert!(processor.state(session).is_some());
    Ok(Arc::new(RegisteredProcessor(Arc::clone(processor))))
}

pub(super) fn end(hub: &Hub, reason: &str) -> Delivery {
    Delivery::claude(
        "session-end",
        EpochScope::Local,
        json!({
            "session_id": EXTERNAL,
            "cwd": hub.project_dir,
            "machine_id": HUB,
            "hook_event_name": "SessionEnd",
            "reason": reason,
        }),
    )
    .header(SESSION)
}

/// An end the managed run's own CLI sends.
fn managed_end(hub: &Hub) -> Delivery {
    Delivery::claude(
        "session-end",
        EpochScope::Local,
        json!({
            "session_id": EXTERNAL,
            "cwd": hub.project_dir,
            "machine_id": HUB,
            "hook_event_name": "SessionEnd",
            "reason": "exit",
            "terminal_context": {"gobby_agent_run_id": RUN},
        }),
    )
    .header(SESSION)
    .agent_run()
}

pub(super) fn queued_end(hub: &Hub) -> Value {
    json!({
        "schema_version": 1,
        "source": "claude",
        "hook_type": "SessionEnd",
        "response_capability": "hook-response.v1",
        "headers": {"X-Gobby-Session-Id": SESSION},
        "enqueued_at": QUEUED_AT,
        "input_data": {
            "session_id": EXTERNAL,
            "cwd": hub.project_dir,
            "machine_id": HUB,
            "hook_event_name": "SessionEnd",
            "reason": "exit",
        },
    })
}

/// Waits until the work an end left behind has ended: the runtime then holds only the tasks of
/// `pool`'s idle connections.
async fn detached_work_ends(pool: &Pool) -> Result<()> {
    let metrics = tokio::runtime::Handle::current().metrics();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let status = pool.status();
            if status.available == status.size && metrics.num_alive_tasks() <= status.size {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| anyhow!("work the end left behind never ended"))
}

#[test]
fn native_session_end_graceful_operator_exit_releases_the_session() -> Result<()> {
    assert_eq!(graceful_end_status("exit")?, "expired");
    Ok(())
}

#[test]
fn native_session_end_graceful_operator_logout_releases_the_session() -> Result<()> {
    assert_eq!(graceful_end_status("logout")?, "expired");
    Ok(())
}

#[test]
fn native_session_end_graceful_operator_prompt_exit_releases_the_session() -> Result<()> {
    assert_eq!(graceful_end_status("prompt_input_exit")?, "expired");
    Ok(())
}

/// Checks every effect of a graceful end and returns the status it stored.
fn graceful_end_status(reason: &str) -> Result<String> {
    let hub = fenced_hub()?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let mut db = connect_readwrite_without_grant(hub.database.url())?;
    db.batch_execute(&format!(
        "INSERT INTO terminals
                 (id, backend, ownership, state, spawn_key, machine_id, project_id, session_id,
                  locator, locator_key, host_epoch)
             VALUES ('{TERMINAL}', 'native', 'gobby', 'live', 'session-end-seat',
                     '{HUB}', '{PROJECT}', '{SESSION}', '{{\"host_terminal_id\":\"end-seat\"}}',
                     'end-seat', 'end-epoch');
             INSERT INTO agent_step_instances (id, session_id, agent_name, snapshot_json)
             VALUES (gen_random_uuid(), '{SESSION}', 'end-fixture', '{{}}');
             INSERT INTO tasks (id, project_id, title, seq_num, labels, validation_criteria)
             VALUES ('{TASK}', '{PROJECT}', 'Synthetic planning', 7,
                     '[\"interactive:planning-in-progress:{SESSION}\",\"retained\"]', 'fixture');"
    ))?;

    let pass = Recorder::new(allow);
    let session = uuid::Uuid::parse_str(SESSION)?;
    let registration = register_processor(&hub, session)?;
    let mut parts = Parts::with(&pass);
    parts.lanes = Some(registration.clone());
    let door = binding(&hub, parts);
    run(&door, &end(&hub, reason))?.map_err(|error| anyhow!("door refused: {error:?}"))?;
    assert!(pass.seen().is_some(), "the {reason} end was admitted");

    let status: String = db
        .query_one(
            &format!("SELECT status FROM sessions WHERE id = '{SESSION}'"),
            &[],
        )?
        .get(0);
    let pane = db.query_one(
        &format!("SELECT state, session_id IS NULL FROM terminals WHERE id = '{TERMINAL}'"),
        &[],
    )?;
    assert_eq!(
        (
            status.as_str(),
            pane.get::<_, String>(0).as_str(),
            pane.get::<_, bool>(1),
        ),
        ("expired", "live", true),
        "an admitted {reason} ends the session and releases its still-running pane"
    );
    let steps: i64 = db
        .query_one(
            &format!("SELECT count(*) FROM agent_step_instances WHERE session_id = '{SESSION}'"),
            &[],
        )?
        .get(0);
    let labels: String = db
        .query_one(
            &format!("SELECT labels::text FROM tasks WHERE id = '{TASK}'"),
            &[],
        )?
        .get(0);
    assert_eq!(steps, 0);
    assert_eq!(labels, "[\"retained\"]");
    assert!(registration.0.state(session).is_none());
    Ok(status)
}

#[test]
fn native_session_end_compact_holds_the_predecessor() -> Result<()> {
    let hub = fenced_hub()?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let pass = Recorder::new(allow);
    let door = binding(&hub, Parts::with(&pass));
    run(&door, &end(&hub, "compact"))?.map_err(|error| anyhow!("door refused: {error:?}"))?;
    assert!(pass.seen().is_some(), "the compact end was admitted");

    let status: String = connect_readwrite_without_grant(hub.database.url())?
        .query_one(
            &format!("SELECT status FROM sessions WHERE id = '{SESSION}'"),
            &[],
        )?
        .get(0);
    assert_eq!(status, "awaiting_handoff");
    Ok(())
}

#[test]
fn native_session_end_first_queued_delivery_expires_once() -> Result<()> {
    let hub = fenced_hub()?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let mut db = connect_readwrite_without_grant(hub.database.url())?;
    let pass = Recorder::new(allow);
    let execution = Arc::new(binding(&hub, Parts::with(&pass)));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let envelope = queued_end(&hub);
    let inbox = hub.home.join("hook-inbox");
    std::fs::create_dir_all(&inbox)?;
    let ledger = Ledger::new(inbox);
    let door = Door::default();
    let machine = uuid::Uuid::parse_str(HUB)?;
    let session = uuid::Uuid::parse_str(SESSION)?;
    let replay = || Replay {
        ledger: &ledger,
        envelope_id: ENVELOPE_ID,
        envelope: &envelope,
        hub: machine,
        session: Some(session),
        timeout: Duration::from_secs(5),
    };
    let mut snapshot = || -> Result<(String, String)> {
        let row = db.query_one(
            "SELECT status, updated_at::text FROM sessions WHERE id::text = $1",
            &[&SESSION],
        )?;
        Ok((row.get(0), row.get(1)))
    };
    let result = runtime.block_on(door.replay(replay(), |delivery| {
        Box::pin(async move { execution.replay(delivery).await })
    }));
    assert_eq!(result, ReplayOutcome::Settled);
    let first = snapshot()?;
    let repeated = runtime.block_on(door.replay(replay(), |_| {
        panic!("the replay ledger dispatched an already-settled end")
    }));
    assert_eq!(repeated, ReplayOutcome::Settled);
    assert_eq!(snapshot()?, first);
    assert_eq!(first.0, "expired");
    Ok(())
}

#[test]
fn native_session_end_queued_before_a_new_turn_is_archived() -> Result<()> {
    let hub = fenced_hub()?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let mut db = connect_readwrite_without_grant(hub.database.url())?;
    let envelope = queued_end(&hub);
    let machine = uuid::Uuid::parse_str(HUB)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let decide = || {
        runtime.block_on(decide_admitted_replay(
            &hub.pool,
            machine,
            ReplayRequest {
                envelope_id: ENVELOPE_ID,
                envelope: envelope.as_object().expect("queued envelope object"),
                age_seconds: 1.0,
                processed: false,
                live: false,
            },
            None,
        ))
    };
    assert_eq!(decide().disposition, "execute");
    let lifecycle = json!({"turn_lifecycle": {
        "generation": 2, "turn_state": "running", "provider_turn_key": null,
        "started_at": "2026-12-19T12:00:01Z", "outstanding_wait_tokens": [], "open_tools": [],
    }})
    .to_string();
    db.execute(
        "INSERT INTO attention_states (entry_id, session_id, attention_id, payload, since)
         VALUES ($1, $2, $1, $3::text::jsonb, now())",
        &[&format!("session:{SESSION}"), &SESSION, &lifecycle],
    )?;
    assert_eq!(decide().disposition, "archived");
    let row = db.query_one(
        "SELECT status FROM sessions WHERE id::text = $1",
        &[&SESSION],
    )?;
    assert_eq!(row.get::<_, String>(0), "active");
    Ok(())
}

#[test]
fn native_session_end_does_not_mutate_a_foreign_session() -> Result<()> {
    let hub = fenced_hub()?;
    hub.session(SESSION, EXTERNAL, super::super::NODE, "claude", PROJECT)?;
    let mut db = connect_readwrite_without_grant(hub.database.url())?;
    let mut snapshot = || -> Result<String> {
        Ok(db
            .query_one(
                "SELECT to_jsonb(s)::text FROM sessions s WHERE id::text = $1",
                &[&SESSION],
            )?
            .get(0))
    };
    let before = snapshot()?;
    let pass = Recorder::new(allow);
    let outcome = run(&binding(&hub, Parts::with(&pass)), &end(&hub, "exit"))?
        .map_err(|error| anyhow!("foreign end was not acknowledged: {error:?}"))?;
    assert_eq!(
        outcome.response,
        super::super::claude_render_for("session-end", Default::default())
    );
    assert_eq!(snapshot()?, before);
    Ok(())
}

#[test]
fn native_session_end_from_hub_preserves_node_session_effects() -> Result<()> {
    let (before, after) = foreign_end(EpochScope::Local, HUB, super::super::NODE, true)?;
    assert_eq!(after, before);
    Ok(())
}

#[test]
fn native_session_end_from_node_preserves_hub_session_effects() -> Result<()> {
    let (before, after) = foreign_end(super::super::node()?, super::super::NODE, HUB, true)?;
    assert_eq!(after, before);
    Ok(())
}

#[test]
fn native_session_end_from_node_preserves_hub_session_by_external_id() -> Result<()> {
    let (before, after) = foreign_end(super::super::node()?, super::super::NODE, HUB, false)?;
    assert_eq!(after, before);
    Ok(())
}

/// Ends `owner`'s session from `origin`, checks the answer and that no summary ran, and
/// returns every row an end writes, as stored before and after it.
fn foreign_end(
    scope: EpochScope,
    origin: &str,
    owner: &str,
    with_header: bool,
) -> Result<(Vec<String>, Vec<String>)> {
    let hub = summary_hub()?;
    hub.session(
        SUCCESSOR,
        "foreign-end-run-parent",
        owner,
        "claude",
        PROJECT,
    )?;
    let mut db = connect_readwrite_without_grant(hub.database.url())?;
    db.batch_execute(&format!(
        "UPDATE sessions SET machine_id = '{owner}' WHERE id = '{SESSION}';
         INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id, provider,
                                 prompt, status)
         VALUES ('{RUN}', '{owner}', '{SUCCESSOR}', '{SESSION}', 'claude', 'Synthetic run', 'running');
         UPDATE sessions SET agent_run_id = '{RUN}' WHERE id = '{SESSION}';
         INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id,
                                project_id, session_id, locator, locator_key, host_epoch)
         VALUES ('{TERMINAL}', 'native', 'gobby', 'live', 'session-end-seat', '{owner}',
                 '{PROJECT}', '{SESSION}', '{{\"host_terminal_id\":\"end-seat\"}}',
                 'end-seat', 'end-epoch');
         INSERT INTO agent_step_instances (id, session_id, agent_name, snapshot_json)
         VALUES (gen_random_uuid(), '{SESSION}', 'end-fixture', '{{}}');
         INSERT INTO tasks (id, project_id, title, seq_num, labels, validation_criteria)
         VALUES ('{TASK}', '{PROJECT}', 'Synthetic planning', 7,
                 '[\"interactive:planning-in-progress:{SESSION}\",\"retained\"]', 'fixture');"
    ))?;
    let mut snapshot = || -> Result<Vec<String>> {
        let row = db.query_one(
            "SELECT to_jsonb(s)::text, to_jsonb(t)::text, to_jsonb(r)::text,
                    to_jsonb(i)::text, a.labels::text
             FROM sessions s, terminals t, agent_runs r, agent_step_instances i, tasks a
             WHERE s.id::text = $1 AND t.id::text = $2 AND r.id::text = $3
               AND i.session_id = s.id AND a.id::text = $4",
            &[&SESSION, &TERMINAL, &RUN, &TASK],
        )?;
        Ok((0..5).map(|index| row.get(index)).collect())
    };
    let before = snapshot()?;
    let pass = Recorder::new(allow);
    let model = Arc::new(FailedSummary::default());
    let door = binding_with_summary_model(
        &hub,
        Parts::with(&pass),
        Some(SummaryModelPort(model.clone())),
    );
    let delivery = Delivery::claude(
        "session-end",
        scope,
        json!({
            "session_id": EXTERNAL,
            "cwd": hub.project_dir,
            "machine_id": origin,
            "hook_event_name": "SessionEnd",
            "reason": "exit",
        }),
    );
    let delivery = if with_header {
        delivery.header(SESSION)
    } else {
        delivery
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let outcome = runtime.block_on(door.execute(delivery.admitted()));
    match (scope, with_header) {
        (EpochScope::Local, _) => assert_eq!(
            outcome
                .map_err(|error| anyhow!("foreign end was not acknowledged: {error:?}"))?
                .response,
            super::super::claude_render_for("session-end", Default::default())
        ),
        (EpochScope::Remote(_), _) => {
            assert_eq!(outcome.err(), super::super::unverified::<()>().err());
        }
    }
    runtime.block_on(detached_work_ends(&hub.pool))?;
    assert_eq!(model.0.load(Ordering::SeqCst), 0);
    Ok((before, snapshot()?))
}

#[test]
fn native_session_end_preserves_an_awaiting_handoff_predecessor() -> Result<()> {
    let hub = fenced_hub()?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let mut db = connect_readwrite_without_grant(hub.database.url())?;
    db.execute(
        "UPDATE sessions SET status = 'awaiting_handoff' WHERE id::text = $1",
        &[&SESSION],
    )?;
    let pass = Recorder::new(allow);
    run(&binding(&hub, Parts::with(&pass)), &end(&hub, "exit"))?
        .map_err(|error| anyhow!("predecessor end refused: {error:?}"))?;
    let row = db.query_one(
        "SELECT status FROM sessions WHERE id::text = $1",
        &[&SESSION],
    )?;
    assert_eq!(row.get::<_, String>(0), "awaiting_handoff");
    Ok(())
}

#[test]
fn native_session_end_leaves_the_successors_terminal_and_run_alone() -> Result<()> {
    let hub = fenced_hub()?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    hub.session(SUCCESSOR, "end-seat-successor", HUB, "claude", PROJECT)?;
    let mut db = connect_readwrite_without_grant(hub.database.url())?;
    db.batch_execute(&format!(
        "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id, provider,
                                 prompt, status)
         VALUES ('{RUN}', '{HUB}', '{SESSION}', '{SUCCESSOR}', 'claude', 'Synthetic run', 'running');
         UPDATE sessions SET agent_run_id = '{RUN}' WHERE id = '{SUCCESSOR}';
         INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id,
                                project_id, session_id, locator, locator_key, host_epoch)
         VALUES ('{TERMINAL}', 'native', 'gobby', 'live', 'session-end-seat', '{HUB}',
                 '{PROJECT}', '{SUCCESSOR}', '{{\"host_terminal_id\":\"end-seat\"}}',
                 'end-seat', 'end-epoch');"
    ))?;
    let query = "SELECT to_jsonb(t)::text, to_jsonb(r)::text FROM terminals t, agent_runs r
                 WHERE t.id::text = $1 AND r.id::text = $2";
    let mut snapshot = || -> Result<(String, String)> {
        let row = db.query_one(query, &[&TERMINAL, &RUN])?;
        Ok((row.get(0), row.get(1)))
    };
    let before = snapshot()?;
    let pass = Recorder::new(allow);
    let successor = uuid::Uuid::parse_str(SUCCESSOR)?;
    let registration = register_processor(&hub, successor)?;
    let mut parts = Parts::with(&pass);
    parts.lanes = Some(registration.clone());
    run(&binding(&hub, parts), &end(&hub, "exit"))?
        .map_err(|error| anyhow!("old end refused: {error:?}"))?;
    assert!(pass.seen().is_some());
    assert_eq!(snapshot()?, before);
    assert!(registration.0.state(successor).is_some());
    Ok(())
}

#[test]
fn native_session_end_leaves_the_successors_session_alone() -> Result<()> {
    let hub = fenced_hub()?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    hub.session(SUCCESSOR, "end-seat-successor", HUB, "claude", PROJECT)?;
    let mut db = connect_readwrite_without_grant(hub.database.url())?;
    db.batch_execute(&format!(
        "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id, provider,
                                 prompt, status)
         VALUES ('{RUN}', '{HUB}', '{SESSION}', '{SUCCESSOR}', 'claude', 'Synthetic run', 'running');
         UPDATE sessions SET agent_run_id = '{RUN}' WHERE id = '{SUCCESSOR}';
         INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id,
                                project_id, session_id, locator, locator_key, host_epoch)
         VALUES ('{TERMINAL}', 'native', 'gobby', 'live', 'session-end-seat', '{HUB}',
                 '{PROJECT}', '{SUCCESSOR}', '{{\"host_terminal_id\":\"end-seat\"}}',
                 'end-seat', 'end-epoch');"
    ))?;
    let mut snapshot = || -> Result<String> {
        Ok(db
            .query_one(
                "SELECT to_jsonb(s)::text FROM sessions s WHERE id::text = $1",
                &[&SUCCESSOR],
            )?
            .get(0))
    };
    let before = snapshot()?;
    let pass = Recorder::new(allow);
    run(&binding(&hub, Parts::with(&pass)), &end(&hub, "exit"))?
        .map_err(|error| anyhow!("old end refused: {error:?}"))?;
    assert!(pass.seen().is_some());
    assert_eq!(snapshot()?, before);
    Ok(())
}

#[test]
fn native_session_end_operator_clear_resets_owned_identity() -> Result<()> {
    let hub = fenced_hub()?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let mut db = connect_readwrite_without_grant(hub.database.url())?;
    db.batch_execute(&format!(
        "INSERT INTO session_variables (session_id, variables)
         VALUES ('{SESSION}', '{{\"_agent_type\":\"end-fixture\",\"_agent_definition_keys\":[\"owned\"],
                              \"owned\":1,\"retained\":2}}');
         INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id,
                                project_id, session_id, locator, locator_key, host_epoch)
         VALUES ('{TERMINAL}', 'native', 'gobby', 'live', 'session-end-seat',
                 '{HUB}', '{PROJECT}', '{SESSION}', '{{\"host_terminal_id\":\"end-seat\"}}',
                 'end-seat', 'end-epoch');"
    ))?;
    let pass = Recorder::new(allow);
    let execution = binding(&hub, Parts::with(&pass));
    run(&execution, &end(&hub, "clear"))?.map_err(|error| anyhow!("clear refused: {error:?}"))?;
    let row = db.query_one(
        "SELECT s.status, v.variables->>'_agent_type', v.variables->'owned' = 'null'::jsonb,
                v.variables->>'retained', t.state
         FROM sessions s JOIN session_variables v ON v.session_id = s.id
         JOIN terminals t ON t.id::text = $2 WHERE s.id::text = $1",
        &[&SESSION, &TERMINAL],
    )?;
    assert_eq!(row.get::<_, String>(0), "expired");
    assert_eq!(row.get::<_, String>(1), "default");
    // A removed key reads as SQL NULL, which is not a stored null.
    assert_eq!(row.get::<_, Option<bool>>(2), Some(true));
    assert_eq!(row.get::<_, String>(3), "2");
    assert_eq!(row.get::<_, String>(4), "live");
    Ok(())
}

#[test]
fn native_session_end_spawned_clear_requests_cancellation() -> Result<()> {
    let hub = fenced_hub()?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    hub.session(SUCCESSOR, "end-run-parent", HUB, "claude", PROJECT)?;
    let mut db = connect_readwrite_without_grant(hub.database.url())?;
    db.batch_execute(&format!(
        "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id, provider,
                                 prompt, status)
         VALUES ('{RUN}', '{HUB}', '{SUCCESSOR}', '{SESSION}', 'claude', 'Synthetic run', 'running');
         UPDATE sessions SET agent_run_id = '{RUN}', status = 'awaiting_handoff' WHERE id = '{SESSION}';
         INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id,
                                project_id, session_id, locator, locator_key, host_epoch)
         VALUES ('{TERMINAL}', 'native', 'gobby', 'live', 'session-end-seat', '{HUB}',
                 '{PROJECT}', '{SESSION}', '{{\"host_terminal_id\":\"end-seat\"}}',
                 'end-seat', 'end-epoch');"
    ))?;
    let input = json!({
        "session_id": EXTERNAL,
        "cwd": hub.project_dir,
        "machine_id": HUB,
        "hook_event_name": "SessionEnd",
        "reason": "clear",
        "terminal_context": {"gobby_agent_run_id": RUN},
    });
    let clear = Delivery::claude("session-end", EpochScope::Local, input)
        .header(SESSION)
        .agent_run();
    let pass = Recorder::new(allow);
    run(&binding(&hub, Parts::with(&pass)), &clear)?
        .map_err(|error| anyhow!("spawned clear refused: {error:?}"))?;
    assert!(pass.seen().is_some());
    let row = db.query_one(
        "SELECT s.status, t.state, t.session_id::text,
                r.pending_terminal_action, r.pending_terminal_reason
         FROM sessions s, terminals t, agent_runs r
         WHERE s.id::text = $1 AND t.id::text = $2 AND r.id::text = $3",
        &[&SESSION, &TERMINAL, &RUN],
    )?;
    assert_eq!(row.get::<_, Option<String>>(3).as_deref(), Some("cancel"));
    assert_eq!(
        row.get::<_, Option<String>>(4).as_deref(),
        Some("user_cancelled")
    );
    assert_eq!(row.get::<_, String>(0), "expired");
    assert_eq!(row.get::<_, String>(1), "live");
    assert_eq!(row.get::<_, Option<String>>(2).as_deref(), Some(SESSION));
    Ok(())
}

#[test]
fn native_session_end_completes_and_releases_its_managed_run_once() -> Result<()> {
    let hub = fenced_hub()?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    hub.session(SUCCESSOR, "end-run-parent", HUB, "claude", PROJECT)?;
    let mut db = connect_readwrite_without_grant(hub.database.url())?;
    db.batch_execute(&format!(
        "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id, provider,
                                 prompt, status)
         VALUES ('{RUN}', '{HUB}', '{SUCCESSOR}', '{SESSION}', 'claude', 'Synthetic run', 'running');
         UPDATE sessions SET agent_run_id = '{RUN}' WHERE id = '{SESSION}';
         INSERT INTO worktrees (id, project_id, machine_id, worktree_path, agent_session_id)
         VALUES (gen_random_uuid(), '{PROJECT}', '{HUB}', 'fixture-worktree', '{SESSION}');
         INSERT INTO tasks (id, project_id, title, seq_num)
         VALUES ('{TASK}', '{PROJECT}', 'Synthetic leased task', 7);
         INSERT INTO task_dispatch_mutex (task_id, lease_until, lease_holder, run_id, action_kind)
         VALUES ('{TASK}', now() + interval '1 hour', 'fixture-holder', '{RUN}', 'spawn');"
    ))?;
    let delivery = || {
        Delivery::claude(
            "session-end",
            EpochScope::Local,
            json!({
                "session_id": EXTERNAL,
                "cwd": hub.project_dir,
                "machine_id": HUB,
                "hook_event_name": "SessionEnd",
                "reason": "exit",
                "terminal_context": {"gobby_agent_run_id": RUN},
            }),
        )
        .header(SESSION)
        .agent_run()
    };
    let pass = Recorder::new(allow);
    let door = binding(&hub, Parts::with(&pass));
    let first = delivery();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime
        .block_on(door.execute(first.admitted()))
        .map_err(|error| anyhow!("managed end refused: {error:?}"))?;
    assert!(pass.seen().is_some());
    let mut snapshot = || -> Result<(Option<String>, i64, i64)> {
        let row = db.query_one(
            "SELECT r.completed_at::text,
                    (SELECT count(*) FROM worktrees WHERE agent_session_id::text = $2),
                    (SELECT count(*) FROM task_dispatch_mutex WHERE run_id::text = $1)
             FROM agent_runs r WHERE r.id::text = $1",
            &[&RUN, &SESSION],
        )?;
        Ok((row.get(0), row.get(1), row.get(2)))
    };
    let completed = snapshot()?;
    assert!(completed.0.is_some());
    assert_eq!((completed.1, completed.2), (0, 0));
    runtime
        .block_on(door.execute(delivery().admitted()))
        .map_err(|error| anyhow!("repeat managed end was not acknowledged: {error:?}"))?;
    assert_eq!(snapshot()?, completed);
    Ok(())
}

/// The liveness expiry can end the row first and leave the run open.
#[test]
fn native_session_end_completes_the_run_of_an_already_expired_session() -> Result<()> {
    let hub = fenced_hub()?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    hub.session(SUCCESSOR, "end-run-parent", HUB, "claude", PROJECT)?;
    let mut db = connect_readwrite_without_grant(hub.database.url())?;
    db.batch_execute(&format!(
        "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id, provider,
                                 prompt, status)
         VALUES ('{RUN}', '{HUB}', '{SUCCESSOR}', '{SESSION}', 'claude', 'Synthetic run', 'running');
         UPDATE sessions SET agent_run_id = '{RUN}' WHERE id = '{SESSION}';
         INSERT INTO worktrees (id, project_id, machine_id, worktree_path, agent_session_id)
         VALUES (gen_random_uuid(), '{PROJECT}', '{HUB}', 'fixture-worktree', '{SESSION}');
         INSERT INTO tasks (id, project_id, title, seq_num)
         VALUES ('{TASK}', '{PROJECT}', 'Synthetic leased task', 7);
         INSERT INTO task_dispatch_mutex (task_id, lease_until, lease_holder, run_id, action_kind)
         VALUES ('{TASK}', now() + interval '1 hour', 'fixture-holder', '{RUN}', 'spawn');"
    ))?;
    let pass = Recorder::new(allow);
    let door = binding(&hub, Parts::with(&pass));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    assert!(matches!(
        runtime.block_on(expire_from_status_owner(&hub))?,
        EndStatusOutcome::Applied(_)
    ));
    runtime
        .block_on(door.execute(managed_end(&hub).admitted()))
        .map_err(|error| anyhow!("late managed end refused: {error:?}"))?;
    let row = db.query_one(
        "SELECT s.status, r.status <> 'running', r.completed_at IS NOT NULL,
                (SELECT count(*) FROM worktrees WHERE agent_session_id = s.id),
                (SELECT count(*) FROM task_dispatch_mutex WHERE run_id::text = $2)
         FROM sessions s, agent_runs r WHERE s.id::text = $1 AND r.id::text = $2",
        &[&SESSION, &RUN],
    )?;
    assert_eq!(row.get::<_, String>(0), "expired");
    assert_eq!(
        (row.get::<_, bool>(1), row.get::<_, bool>(2)),
        (true, true),
        "the late end settles the run"
    );
    assert_eq!((row.get::<_, i64>(3), row.get::<_, i64>(4)), (0, 0));
    Ok(())
}

/// The session moves after the run decision. The commit refuses before writes or follow-up effects.
#[test]
fn native_session_end_stops_when_the_session_leaves_the_admitted_project() -> Result<()> {
    let hub = summary_hub()?;
    hub.session(SUCCESSOR, "end-run-parent", HUB, "claude", PROJECT)?;
    let mut db = connect_readwrite_without_grant(hub.database.url())?;
    db.batch_execute(&format!(
        "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id, provider,
                                 prompt, status)
         VALUES ('{RUN}', '{HUB}', '{SUCCESSOR}', '{SESSION}', 'claude', 'Synthetic run', 'running');
         UPDATE sessions SET agent_run_id = '{RUN}' WHERE id = '{SESSION}';
         INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id,
                                project_id, session_id, locator, locator_key, host_epoch)
         VALUES ('{TERMINAL}', 'native', 'gobby', 'live', 'session-end-seat', '{HUB}',
                 '{PROJECT}', '{SESSION}', '{{\"host_terminal_id\":\"end-seat\"}}',
                 'end-seat', 'end-epoch');
         INSERT INTO agent_step_instances (id, session_id, agent_name, snapshot_json)
         VALUES (gen_random_uuid(), '{SESSION}', 'end-fixture',
                 '{{\"steps\":[{{\"name\":\"finish\"}}],\"exit_condition\":\"true\"}}');
         INSERT INTO tasks (id, project_id, title, seq_num, labels, validation_criteria)
         VALUES ('{TASK}', '{PROJECT}', 'Synthetic planning', 7,
                 '[\"interactive:planning-in-progress:{SESSION}\",\"retained\"]', 'fixture');"
    ))?;
    let mut snapshot = || -> Result<(String, Vec<String>)> {
        let row = db.query_one(
            "SELECT s.project_id::text, s.status, to_jsonb(t)::text, to_jsonb(r)::text,
                    to_jsonb(i)::text, a.labels::text
             FROM sessions s, terminals t, agent_runs r, agent_step_instances i, tasks a
             WHERE s.id::text = $1 AND t.id::text = $2 AND r.id::text = $3
               AND i.session_id = s.id AND a.id::text = $4",
            &[&SESSION, &TERMINAL, &RUN, &TASK],
        )?;
        Ok((row.get(0), (1..6).map(|index| row.get(index)).collect()))
    };
    let (_, before) = snapshot()?;
    let services = Arc::new(MovedProject {
        lanes: Lanes::build(super::super::seam::handles(&hub)?, None),
        pool: Arc::clone(&hub.pool),
        later: Mutex::default(),
    });
    let pass = Recorder::new(allow);
    let model = Arc::new(FailedSummary::default());
    let mut parts = Parts::with(&pass);
    parts.lanes = Some(Arc::new(EndServicesOverride(services.clone())));
    let door = binding_with_summary_model(&hub, parts, Some(SummaryModelPort(model.clone())));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    match runtime.block_on(door.execute(managed_end(&hub).admitted())) {
        Err(AdapterExecutionError::Unavailable { message }) => {
            assert_eq!(
                message,
                "seam unavailable: the SessionEnd commit is unbound"
            );
        }
        other => anyhow::bail!("expected the moved end to be refused at commit: {other:?}"),
    }
    runtime.block_on(detached_work_ends(&hub.pool))?;
    let (project, after) = snapshot()?;
    assert_eq!(
        project,
        super::super::NODE_PROJECT,
        "the project moved during the end"
    );
    assert_eq!(after, before);
    assert_eq!(*services.later.lock().unwrap(), Vec::<String>::new());
    assert_eq!(model.0.load(Ordering::SeqCst), 0);
    Ok(())
}

#[test]
fn native_session_end_auto_link_failure_preserves_the_response() -> Result<()> {
    let hub = fenced_hub()?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let pass = Recorder::new(allow);
    let mut parts = Parts::with(&pass);
    let lanes = Lanes::build(super::super::seam::handles(&hub)?, None);
    parts.lanes = Some(Arc::new(EndServicesOverride(Arc::new(FailingAutoLink(
        lanes,
    )))));
    let door = binding(&hub, parts);
    let logs = Logs::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let outcome = tracing::subscriber::with_default(subscriber, || run(&door, &end(&hub, "exit")))?
        .map_err(|error| anyhow!("end with failed auto-link refused: {error:?}"))?;
    assert_eq!(
        outcome.response,
        super::super::claude_render_for("session-end", Default::default())
    );
    let lines = logs.lines();
    assert!(
        lines
            .iter()
            .all(|line| !line.contains(PRIVATE_AUTOLINK_VALUE))
    );
    assert_eq!(
        lines
            .iter()
            .filter(|line| line.contains("enqueue auto-link"))
            .count(),
        1
    );
    Ok(())
}

#[test]
fn native_session_end_dispatches_one_summary_when_it_wins_expiry() -> Result<()> {
    let hub = summary_hub()?;
    let pass = Recorder::new(allow);
    let model = Arc::new(FailedSummary::default());
    let door = binding_with_summary_model(
        &hub,
        Parts::with(&pass),
        Some(SummaryModelPort(model.clone())),
    );
    let logs = Logs::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    tracing::subscriber::with_default(subscriber, || {
        runtime.block_on(async {
            let delivery = end(&hub, "exit");
            let outcome = door
                .execute(delivery.admitted())
                .await
                .map_err(|error| anyhow!("end with failed summary refused: {error:?}"))?;
            assert_eq!(
                outcome.response,
                super::super::claude_render_for("session-end", Default::default())
            );
            let summary_warnings = || {
                logs.lines()
                    .iter()
                    .filter(|line| line.contains("WARN") && line.contains("summary"))
                    .count()
            };
            detached_work_ends(&hub.pool).await?;
            assert_eq!(
                (model.0.load(Ordering::SeqCst), summary_warnings()),
                (1, 1),
                "the winning end dispatches and reports one failed summary"
            );
            assert!(matches!(
                expire_from_status_owner(&hub).await?,
                EndStatusOutcome::AlreadyTerminal
            ));
            assert_eq!(model.0.load(Ordering::SeqCst), 1);
            assert_eq!(summary_warnings(), 1);
            Ok(())
        })
    })
}

#[test]
fn native_session_end_dispatches_no_summary_after_expiry() -> Result<()> {
    let hub = summary_hub()?;
    let pass = Recorder::new(allow);
    let model = Arc::new(FailedSummary::default());
    let door = binding_with_summary_model(
        &hub,
        Parts::with(&pass),
        Some(SummaryModelPort(model.clone())),
    );
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        assert!(matches!(
            expire_from_status_owner(&hub).await?,
            EndStatusOutcome::Applied(_)
        ));
        door.execute(end(&hub, "exit").admitted())
            .await
            .map_err(|error| anyhow!("late end refused: {error:?}"))?;
        detached_work_ends(&hub.pool).await?;
        assert_eq!(
            model.0.load(Ordering::SeqCst),
            0,
            "an already-expired session dispatched another summary"
        );
        Ok(())
    })
}
