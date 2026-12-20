//! The door's rule driver: what it refuses around the bound rule pass, and what it leaves alone.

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
use gobby_workflows::event::{HookDecision, HookEvent, HookEventType, HookResponse, SessionSource};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::super::{
    DENY_REASON, EXTERNAL, HUB, Hub, NODE, PROJECT, Recorder, Released, Reply, SESSION, allow,
    decided, deny, staged, taken_audit_rows, uuid,
};
use super::{event, handles};

const HUB_CWD: &str = "Shell command blocked before execution: Gobby cannot prove its working directory and the command is not proven read-only. synthetic detail. Retry with one exec_command per functions.exec cell: a single call whose cmd and absolute workdir are literal strings in that cell's source; do not use load() or a variable for workdir.";
const NODE_CWD: &str = "Shell command blocked before execution: Gobby cannot prove its working directory and the command is not proven read-only. synthetic detail. On this node, retry with a command beginning cd '/absolute/task/worktree' && followed by one command, with no additional directory changes or subshells.";
const WRAPPER: &str = "functions.exec shell wrapper command must be one statically attributable literal exec_command call";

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

/// One tool call whose shell the adapter could not place, with `read_only` as it proved it.
fn unproven(read_only: bool) -> HookEvent {
    let mut event = tool("Bash", json!({"command": "synthetic command"}));
    event
        .metadata
        .insert("_native_shell_cwd_unproven".into(), json!(true));
    event
        .metadata
        .insert("_native_shell_read_only".into(), json!(read_only));
    event.metadata.insert(
        "_native_shell_cwd_refusal".into(),
        json!("synthetic detail"),
    );
    event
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

/// A Codex wrapper whose command is no literal, from the hook type `native`.
fn wrapper(native: &str) -> HookEvent {
    let mut event = tool(
        "functions.exec",
        json!("await tools.exec_command({cmd: input})"),
    );
    event.source = SessionSource::Codex;
    event
        .metadata
        .insert("_native_hook_type".into(), json!(native));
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
        let driver = self.lanes.rule_driver(inner, &rows);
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

/// A pass that allows, and leaves context, a rewrite and staged effects behind.
fn enriched() -> Result<DriverOutcome, DriverError> {
    Ok(DriverOutcome {
        staged_effects: staged(),
        ..decided(HookResponse {
            context: Some("synthetic context".to_owned()),
            modified_input: Some(Map::from_iter([("command".to_owned(), json!("rewritten"))])),
            ..HookResponse::default()
        })
    })
}

#[test]
fn a_tool_call_with_an_unproven_working_directory_is_refused_for_its_origin() -> Result<()> {
    let door = Door::new()?;
    for (origin, reason) in [
        (EpochScope::Local, HUB_CWD),
        (EpochScope::Remote(uuid(NODE)?), NODE_CWD),
    ] {
        let inner = Recorder::new(allow);
        let outcome = door
            .evaluate(&inner, unproven(false), origin, None)?
            .map_err(|error| anyhow::anyhow!("the driver failed: {error:?}"))?;
        assert_eq!(
            (outcome.response.decision, outcome.response.reason),
            blocked(reason)
        );
        assert!(inner.seen().is_some(), "the rule pass runs first");
    }
    Ok(())
}

#[test]
fn a_codex_wrapper_with_no_literal_command_is_refused() -> Result<()> {
    let door = Door::new()?;
    assert_eq!(
        door.decision(allow, wrapper("pre_tool_use"))?,
        blocked(WRAPPER)
    );
    let mut arguments = wrapper("pre_tool_use");
    arguments.data.insert(
        "arguments".into(),
        json!("await tools.exec_command({cmd: input})"),
    );
    arguments.data.insert("tool_input".into(), json!({}));
    assert_eq!(
        door.decision(allow, arguments)?,
        blocked(WRAPPER),
        "the arguments are read before the tool input"
    );
    Ok(())
}

/// Guard: each of these already passes with no refusal in place.
#[test]
fn the_door_refuses_no_other_call() -> Result<()> {
    let door = Door::new()?;
    let mut other_event = unproven(false);
    other_event.event_type = HookEventType::AfterTool;
    let mut other_cli = wrapper("pre_tool_use");
    other_cli.source = SessionSource::Claude;
    for (case, event) in [
        ("a read-only shell", unproven(true)),
        ("a placed shell", tool("Bash", json!({"command": "ls"}))),
        ("an event that runs no tool", other_event),
        ("a native PreToolUse", wrapper("PreToolUse")),
        ("another CLI's exec tool", other_cli),
    ] {
        assert_eq!(door.decision(allow, event)?, allowed(), "{case}");
    }
    Ok(())
}

/// Guard: a rule's refusal reaches the caller with its own reason.
#[test]
fn a_rule_refusal_outranks_the_doors_own() -> Result<()> {
    let door = Door::new()?;
    for event in [unproven(false), wrapper("pre_tool_use")] {
        assert_eq!(
            door.decision(deny, event)?,
            (HookDecision::Deny, Some(DENY_REASON.to_owned()))
        );
    }
    Ok(())
}

#[test]
fn a_bypass_skips_the_rule_pass_and_never_the_doors_refusals() -> Result<()> {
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
    assert_eq!(door.decision(allow, unproven(false))?, blocked(HUB_CWD));
    assert_eq!(
        door.decision(allow, wrapper("pre_tool_use"))?,
        blocked(WRAPPER)
    );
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
        .evaluate(&inner, unproven(false), EpochScope::Local, None)?
        .err();
    assert_eq!(error, Some(DriverError::DeadlineExceeded));
    Ok(())
}

#[test]
fn a_refusal_keeps_what_the_rule_pass_left_behind() -> Result<()> {
    let door = Door::new()?;
    for (event, reason) in [
        (unproven(false), HUB_CWD),
        (wrapper("pre_tool_use"), WRAPPER),
    ] {
        let outcome = door
            .evaluate(&Recorder::new(enriched), event, EpochScope::Local, None)?
            .map_err(|error| anyhow::anyhow!("the driver failed: {error:?}"))?;
        let before = enriched().map_err(|error| anyhow::anyhow!("{error:?}"))?;
        let refused = HookResponse {
            decision: HookDecision::Block,
            reason: Some(reason.to_owned()),
            ..before.response
        };
        assert_eq!(format!("{:?}", outcome.response), format!("{refused:?}"));
        assert!(
            outcome.staged_effects == staged(),
            "the staged effects stay"
        );
    }
    Ok(())
}
