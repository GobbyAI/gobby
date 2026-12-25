//! The door's rule driver: when it runs the bound rule pass, and how a failed pass answers.

use std::collections::HashSet;
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::hook_execution::lanes::{
    LaneOverrides, Lanes, PromptPorts, RuleBypass, ServerNameSuggestions,
};
use gobby_ingress::pipeline::DispatchError;
use gobby_sessions::hook_rows::HookRows;
use gobby_sessions::model::SessionRow;
use gobby_sessions::mutate::StatusSink;
use gobby_workflows::engine::driver::{
    DriverError, DriverInput, DriverOutcome, PassProject, RuleDriver,
};
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::event::{HookDecision, HookEvent, HookEventType};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::super::{
    DENY_REASON, EXTERNAL, HUB, Hub, PROJECT, Recorder, Released, Reply, SESSION, deny,
    taken_audit_rows, uuid,
};
use super::{event, handles};

/// A bypass that skips every pass and records the session row it was given.
#[derive(Default)]
struct Bypassed(Mutex<Vec<Option<Uuid>>>);

impl RuleBypass for Bypassed {
    fn bypass<'a>(
        &'a self,
        _event: &'a HookEvent,
        session: Option<&'a SessionRow>,
    ) -> BoxFut<'a, bool> {
        if let Ok(mut seen) = self.0.lock() {
            seen.push(session.map(|row| row.id));
        }
        Box::pin(async { true })
    }
}

/// The prompt lane's own ports with the bypass replaced.
struct WithBypass {
    bypass: Arc<Bypassed>,
    own: Lanes,
}

impl LaneOverrides for WithBypass {
    fn prompt(&self) -> Option<PromptPorts> {
        Some(PromptPorts {
            rule_bypass: self.bypass.clone(),
            server_names: Arc::new(OwnNames),
            agent_instructions: self.own.agent_instructions(),
            skill_hints: self.own.skill_hints(),
        })
    }
}

/// Server names play no part in a rule pass.
struct OwnNames;

impl ServerNameSuggestions for OwnNames {
    fn suggested_names(&self, _session: &str) -> Result<HashSet<String>, DispatchError> {
        Err(DispatchError::SeamUnavailable)
    }

    fn stage_suggested_names(
        &self,
        _session: &str,
        _names: &[String],
    ) -> Result<(), DispatchError> {
        Err(DispatchError::SeamUnavailable)
    }
}

fn tool(name: &str, input: Value) -> HookEvent {
    let mut event = event();
    event.event_type = HookEventType::BeforeTool;
    event.data = Map::from_iter([
        ("tool_name".to_owned(), json!(name)),
        ("tool_input".to_owned(), input),
    ]);
    event
}

struct Door {
    hub: Hub,
    lanes: Lanes,
    runtime: tokio::runtime::Runtime,
}

impl Door {
    fn new() -> Result<Self> {
        Self::with(None)
    }

    fn with(bypass: Option<Arc<Bypassed>>) -> Result<Self> {
        let hub = Hub::new(Some(HUB))?;
        let overrides = match bypass {
            None => None,
            Some(bypass) => Some(Arc::new(WithBypass {
                bypass,
                own: Lanes::build(handles(&hub)?, None),
            }) as Arc<dyn LaneOverrides>),
        };
        let lanes = Lanes::build(handles(&hub)?, overrides);
        Ok(Self {
            hub,
            lanes,
            runtime: tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()?,
        })
    }

    fn evaluate(
        &self,
        inner: &Recorder,
        mut event: HookEvent,
        origin: EpochScope,
        session_id: Option<Uuid>,
    ) -> Result<Result<DriverOutcome, DriverError>> {
        let status: StatusSink = Arc::new(|_| {});
        let rows = HookRows::new(&self.hub.pool, &status, None, uuid(HUB)?);
        let driver = self.lanes.rule_driver(inner, &rows, None);
        let mut admission = Released(Arc::new(AtomicUsize::new(0)));
        Ok(self.runtime.block_on(driver.evaluate(DriverInput {
            event: &mut event,
            supports_model_context: false,
            session_id,
            session_binding: None,
            project: PassProject::Project(uuid(PROJECT)?),
            checkout_origin: origin,
            tool_classes: &ToolClassPolicy::default(),
            deadline: Instant::now() + Duration::from_secs(30),
            admission: &mut admission,
            ownership: None,
            session_queries: None,
            task_queries: None,
        })))
    }

    /// The decision and reason of one local evaluation over `reply`.
    fn decision(&self, reply: Reply, event: HookEvent) -> Result<(HookDecision, Option<String>)> {
        let outcome = self
            .evaluate(&Recorder::new(reply), event, EpochScope::Local, None)?
            .map_err(|error| anyhow::anyhow!("the driver failed: {error:?}"))?;
        Ok((outcome.response.decision, outcome.response.reason))
    }
}

fn blocked(reason: &str) -> (HookDecision, Option<String>) {
    (HookDecision::Block, Some(reason.to_owned()))
}

fn allowed() -> (HookDecision, Option<String>) {
    (HookDecision::Allow, None)
}

#[test]
fn a_bypass_skips_the_rule_pass_and_never_a_tool_calls_rules() -> Result<()> {
    let bypass = Arc::new(Bypassed::default());
    let door = Door::with(Some(Arc::clone(&bypass)))?;
    door.hub
        .session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let inner = Recorder::new(deny);
    let outcome = door
        .evaluate(&inner, event(), EpochScope::Local, Some(uuid(SESSION)?))?
        .map_err(|error| anyhow::anyhow!("the driver failed: {error:?}"))?;
    assert_eq!(
        (outcome.response.decision, outcome.response.reason),
        allowed()
    );
    assert!(inner.seen().is_none(), "a bypassed hook runs no rule pass");
    assert_eq!(
        *bypass.0.lock().ok().context("the bypass reads")?,
        [Some(uuid(SESSION)?)],
        "the bypass reads the delivery's own session row"
    );

    for kind in [HookEventType::BeforeTool, HookEventType::PermissionRequest] {
        let mut call = tool("Bash", json!({"command": "ls"}));
        call.event_type = kind;
        assert_eq!(
            door.decision(deny, call)?,
            (HookDecision::Deny, Some(DENY_REASON.to_owned())),
            "a bypass never skips the rules of a {kind:?}"
        );
    }
    Ok(())
}

#[test]
fn a_failed_rule_pass_is_never_an_allow_for_a_tool_call() -> Result<()> {
    let door = Door::new()?;
    let shell = || tool("Bash", json!({"command": "ls"}));
    assert_eq!(
        door.decision(|| Err(DriverError::DefinitionsUnavailable), shell())?,
        blocked(
            "Workflow evaluation failed; blocking tool call for safety: DefinitionsUnavailable"
        )
    );
    let mut stop = event();
    stop.event_type = HookEventType::Stop;
    assert_eq!(
        door.decision(|| Err(DriverError::StopLoadFailure), stop)?,
        blocked("Could not load session state. Try again.")
    );
    assert_eq!(
        door.decision(|| Err(DriverError::DefinitionsUnavailable), event())?,
        allowed(),
        "a prompt is not held for a failed pass"
    );
    Ok(())
}

#[test]
fn a_failed_rule_pass_blocks_a_permission_request_with_one_audit_row() -> Result<()> {
    let door = Door::new()?;
    door.hub
        .session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let mut permission = tool("Bash", json!({"command": "ls"}));
    permission.event_type = HookEventType::PermissionRequest;
    let inner = Recorder::new(|| Err(DriverError::DefinitionsUnavailable));
    let outcome = door
        .evaluate(&inner, permission, EpochScope::Local, Some(uuid(SESSION)?))?
        .map_err(|error| anyhow::anyhow!("the driver failed: {error:?}"))?;
    let reason =
        "Workflow evaluation failed; blocking tool call for safety: DefinitionsUnavailable";
    assert_eq!(
        (outcome.response.decision, outcome.response.reason),
        blocked(reason)
    );
    let audited: Vec<_> = taken_audit_rows(&door.hub)?
        .into_iter()
        .map(|[session, _, _, rule, _, tool, _, reason]| (session, rule, tool, reason))
        .collect();
    let text = |value: &str| Some(value.to_owned());
    assert_eq!(
        audited,
        [(
            text(SESSION),
            text("hook-before-tool-safety"),
            text("Bash"),
            text(reason)
        )]
    );
    Ok(())
}

/// Guard: the caller answers a timeout with a retry, so the driver decides nothing.
#[test]
fn a_rule_pass_past_its_deadline_stays_a_timeout() -> Result<()> {
    let door = Door::new()?;
    let inner = Recorder::new(|| Err(DriverError::DeadlineExceeded));
    let error = door
        .evaluate(
            &inner,
            tool("Bash", json!({"command": "ls"})),
            EpochScope::Local,
            None,
        )?
        .err();
    assert_eq!(error, Some(DriverError::DeadlineExceeded));
    Ok(())
}
