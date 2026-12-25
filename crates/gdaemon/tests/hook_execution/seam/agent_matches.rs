//! Whether a delivery's verified agent is the bound row's own, as the rule pass is told. A rule's
//! inline tool call runs as the row only when it is.

use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use gobby_core::admission::AgentClaims;
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::hook_execution::lanes::Lanes;
use gobby_sessions::hook_rows::HookRows;
use gobby_sessions::mutate::StatusSink;
use gobby_workflows::engine::driver::{
    DriverError, DriverInput, DriverOutcome, OutcomeSnapshot, PassProject, RuleDriver,
    SessionBinding,
};
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::event::{HookEvent, HookEventType};

use super::super::{
    EXTERNAL, HUB, Hub, NODE, NODE_PROJECT, PROJECT, Released, SESSION, allow, uuid,
};
use super::{event, handles};

const RUN: &str = "66666666-7777-4888-8999-aaaaaaaaaaaa";
const OTHER_RUN: &str = "88888888-9999-4aaa-8bbb-cccccccccccc";
const OTHER_SESSION: &str = "77777777-8888-4999-8aaa-bbbbbbbbbbbb";

/// A rule pass that records what it is told about the delivery's agent.
#[derive(Default)]
struct Told(Mutex<Option<bool>>);

impl RuleDriver for Told {
    fn evaluate<'a>(
        &'a self,
        input: DriverInput<'a>,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        if let Ok(mut told) = self.0.lock() {
            *told = input.session_binding.map(|bound| bound.agent_matches);
        }
        Box::pin(async { allow() })
    }

    fn outcome_snapshot(&self) -> OutcomeSnapshot {
        OutcomeSnapshot::new()
    }
}

/// A hub that holds `SESSION`, owned by the run `RUN` when `owned`.
fn hub(owned: bool) -> Result<Hub> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    hub.session(OTHER_SESSION, "claude-external-2", HUB, "claude", PROJECT)?;
    if owned {
        connect_readwrite_without_grant(hub.database.url())?.batch_execute(&format!(
            "INSERT INTO agent_runs
                 (id, machine_id, parent_session_id, child_session_id, provider, prompt, status)
             VALUES ('{RUN}', '{HUB}', '{OTHER_SESSION}', '{SESSION}', 'claude', 'Fixture run',
                     'running');
             UPDATE sessions SET agent_run_id = '{RUN}' WHERE id = '{SESSION}';"
        ))?;
    }
    Ok(hub)
}

/// The claims of `SESSION`'s own agent, acting for `run`.
fn claims(run: Option<&str>) -> AgentClaims {
    AgentClaims {
        kind: if run.is_some() {
            "agent_run"
        } else {
            "session"
        }
        .to_owned(),
        session_id: SESSION.to_owned(),
        project_id: PROJECT.to_owned(),
        machine_id: HUB.to_owned(),
        agent_run_id: run.map(str::to_owned),
        managed_execution_id: None,
        iat: 0,
        exp: 0,
    }
}

/// What the rule pass of a delivery bound to `SESSION` is told, reading rows through `pool`. The
/// dispatcher's own answer is the opposite of the expected one, so only the door's counts.
fn told(
    hub: &Hub,
    pool: &Pool,
    agent: Option<&AgentClaims>,
    matches_no_row: bool,
    expected: bool,
) -> Result<Option<bool>> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()?;
    let lanes = Lanes::build(handles(hub)?, None);
    let status: StatusSink = Arc::new(|_| {});
    let rows = HookRows::new(pool, &status, None, uuid(HUB)?);
    let inner = Told::default();
    let driver = lanes
        .rule_driver(&inner, &rows, agent)
        .matching_no_row(matches_no_row);
    let mut event = HookEvent {
        event_type: HookEventType::AfterTool,
        ..event()
    };
    let mut admission = Released(Arc::new(AtomicUsize::new(0)));
    let outcome = runtime.block_on(driver.evaluate(DriverInput {
        event: &mut event,
        supports_model_context: false,
        session_id: Some(uuid(SESSION)?),
        session_binding: Some(SessionBinding {
            session_id: uuid(SESSION)?,
            machine_id: uuid(HUB)?,
            project_id: uuid(PROJECT)?,
            source: "claude".to_owned(),
            external_id: EXTERNAL.to_owned(),
            agent_matches: !expected,
        }),
        project: PassProject::Project(uuid(PROJECT)?),
        checkout_origin: EpochScope::Local,
        tool_classes: &ToolClassPolicy::default(),
        deadline: Instant::now() + Duration::from_secs(30),
        admission: &mut admission,
        ownership: None,
        session_queries: None,
        task_queries: None,
    }));
    outcome.map_err(|error| anyhow::anyhow!("the driver failed: {error:?}"))?;
    let told = inner.0.lock().ok().context("the recorder is poisoned")?;
    Ok(*told)
}

#[test]
fn an_agent_matches_only_its_own_session_project_machine_and_run() -> Result<()> {
    let hub = hub(true)?;
    let own = || claims(Some(RUN));
    let cases = [
        ("no agent", None, true),
        ("the row's own agent run", Some(own()), true),
        ("the session's own token", Some(claims(None)), true),
        (
            "another session's agent",
            Some(AgentClaims {
                session_id: OTHER_SESSION.to_owned(),
                ..own()
            }),
            false,
        ),
        (
            "an agent of another project",
            Some(AgentClaims {
                project_id: NODE_PROJECT.to_owned(),
                ..own()
            }),
            false,
        ),
        (
            "an agent of another machine",
            Some(AgentClaims {
                machine_id: NODE.to_owned(),
                ..own()
            }),
            false,
        ),
        ("another run", Some(claims(Some(OTHER_RUN))), false),
        (
            "a run that is no id",
            Some(claims(Some("not-a-run"))),
            false,
        ),
    ];
    for (case, agent, expected) in cases {
        assert_eq!(
            told(&hub, &hub.pool, agent.as_ref(), false, expected)?,
            Some(expected),
            "{case}"
        );
    }
    Ok(())
}

#[test]
fn a_run_matches_no_row_that_names_none() -> Result<()> {
    let hub = hub(false)?;
    let run = claims(Some(RUN));
    assert_eq!(
        told(&hub, &hub.pool, Some(&run), false, false)?,
        Some(false)
    );
    Ok(())
}

#[test]
fn a_run_whose_row_cannot_be_read_does_not_match() -> Result<()> {
    let hub = hub(true)?;
    // Nothing listens on port 9, so every read fails.
    let unreachable = Pool::build(
        "postgresql://fixture@127.0.0.1:9/fixture",
        PoolSettings {
            // The lanes refuse a native pool share below two connections.
            max_size: 2,
            application_name: "gobby-gdaemon-agent-matches-test".into(),
            acquire_timeout: Duration::from_secs(1),
        },
    )?;
    let run = claims(Some(RUN));
    assert_eq!(told(&hub, &hub.pool, Some(&run), false, true)?, Some(true));
    assert_eq!(
        told(&hub, &unreachable, Some(&run), false, false)?,
        Some(false)
    );
    Ok(())
}

#[test]
fn a_run_header_nobody_verified_matches_no_row() -> Result<()> {
    let hub = hub(true)?;
    assert_eq!(told(&hub, &hub.pool, None, true, false)?, Some(false));
    let session = claims(None);
    assert_eq!(
        told(&hub, &hub.pool, Some(&session), true, false)?,
        Some(false),
        "a session's own token does not vouch for the run"
    );
    Ok(())
}
