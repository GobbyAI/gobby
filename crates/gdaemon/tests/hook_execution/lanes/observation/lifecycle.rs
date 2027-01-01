//! A4: the door's web-chat lifecycle port (`DoorLifecycle`). Each lifecycle moment that web chat
//! owns runs as one hook through the door's bound pass, under the chat runtime's trusted session
//! identity (py servers/websocket/chat/_lifecycle.py `_fire_lifecycle`). A BeforeAgent prompt
//! delivery is settled once its payload ships (`acknowledge_prompt`, _lifecycle.py:440-476).
//!
//! Decision rows drive a recording `AdapterExecution` that stands for the bound door, or the real
//! door where the row is about the pass's own answer. Acknowledgement rows seed the hub's
//! `session_variables` and `inter_session_messages` rows and read them back.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use gobby_chat::lifecycle::{
    LifecycleDecision, LifecycleError, LifecycleEvent, LifecyclePass, LifecyclePort,
    LifecycleSession, PromptAcknowledgement, PromptDelivery,
};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::TransactionError;
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::hook_execution::lanes::DoorLifecycle;
use gobby_ingress::adapter_execution::{
    AdapterExecution, AdapterExecutionError, AdapterOutcome, AdmittedDelivery,
    UnboundAdapterExecution,
};
use gobby_sessions::approval_policy::AdmittedWrite;
use gobby_workflows::engine::driver::{DriverError, DriverOutcome, PassProject};
use gobby_workflows::engine::receipt_effects::StagedEffects;
use gobby_workflows::event::{
    HookDecision, HookLifecycle, HookResponse, TurnDisposition, WaitKind, WaitResolution,
};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::hook_execution::turn_begin_replay::{seed_live_effects, snapshot};
use crate::hook_execution::{
    EXTERNAL, HUB, Hub, NODE, PROJECT, Parts, Recorder, SESSION, allow, binding, decided, deny,
    hub_tool_call, uuid,
};
use crate::hooks_ingress::{Home, PEER, delivery, observe, scripted_door, session_post};

/// A second session on the hub, the sender of the seeded messages.
const OTHER: &str = "a1a1a1a1-b2b2-4c3c-8d4d-e5e5e5e5e5e5";
/// A session another machine owns.
const FOREIGN: &str = "f0f0f0f0-e1e1-4d2d-8c3c-b4b4b4b4b4b4";
/// A pending message to `SESSION`.
const OWN_MESSAGE: &str = "0c0c0c0c-1d1d-4e2e-8f3f-404040404040";
/// A pending message to `OTHER`.
const OTHER_MESSAGE: &str = "0d0d0d0d-1e1e-4f2f-8a3a-505050505050";
/// A pending message to `FOREIGN`, on its own machine.
const NODE_MESSAGE: &str = "0e0e0e0e-1f1f-4a3a-8b4b-606060606060";
/// A project and session id the payload names, which admission must not take.
const PAYLOAD_SESSION: &str = "99999999-8888-4777-8666-555555555555";
const PAYLOAD_PROJECT: &str = "98989898-8787-4676-8565-545454545454";

fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?)
}

/// The chat runtime's trusted identity for `SESSION`, served by `provider`.
fn chat_session(provider: &str) -> Result<LifecycleSession> {
    Ok(LifecycleSession {
        session_id: uuid(SESSION)?,
        project_id: Some(uuid(PROJECT)?),
        project_path: None,
        provider: provider.to_owned(),
        chat_mode: None,
    })
}

/// What admission was handed for one delivery.
#[derive(Clone, Debug)]
struct Admitted {
    platform_session: Option<String>,
    source: String,
    scope: EpochScope,
    hub: Option<Uuid>,
    input: Value,
}

type Answer = fn() -> Result<AdapterOutcome, AdapterExecutionError>;

/// Stands for the door's bound execution: records each delivery, optionally waits `hold`, then
/// sets `marker` and answers `answer`.
struct Executions {
    seen: Mutex<Vec<Admitted>>,
    answer: Answer,
    hold: Option<Duration>,
    marker: Arc<tokio::sync::Notify>,
}

impl Executions {
    fn answering(answer: Answer) -> Arc<Self> {
        Arc::new(Self {
            seen: Mutex::new(Vec::new()),
            answer,
            hold: None,
            marker: Arc::new(tokio::sync::Notify::new()),
        })
    }

    fn holding(hold: Duration) -> Arc<Self> {
        Arc::new(Self {
            seen: Mutex::new(Vec::new()),
            answer: empty,
            hold: Some(hold),
            marker: Arc::new(tokio::sync::Notify::new()),
        })
    }

    fn seen(&self) -> Vec<Admitted> {
        self.seen
            .lock()
            .map(|seen| seen.clone())
            .unwrap_or_default()
    }
}

impl AdapterExecution for Executions {
    fn execute(
        &self,
        delivery: AdmittedDelivery,
    ) -> BoxFut<'_, Result<AdapterOutcome, AdapterExecutionError>> {
        if let Ok(mut seen) = self.seen.lock() {
            seen.push(Admitted {
                platform_session: delivery.platform_session_id.clone(),
                source: delivery.envelope.source.clone(),
                scope: delivery.scope,
                hub: delivery.hub,
                input: delivery.envelope.input_data.clone(),
            });
        }
        let hold = self.hold;
        let marker = Arc::clone(&self.marker);
        let answer = self.answer;
        Box::pin(async move {
            if let Some(hold) = hold {
                tokio::time::sleep(hold).await;
                marker.notify_one();
            }
            answer()
        })
    }
}

fn outcome(response: Map<String, Value>) -> AdapterOutcome {
    AdapterOutcome {
        response,
        evaluated: true,
        credential: None,
        hold: None,
        notice: None,
    }
}

fn empty() -> Result<AdapterOutcome, AdapterExecutionError> {
    Ok(outcome(Map::new()))
}

/// A port over `execution` on the hub's pool.
fn port(hub: &Hub, execution: Arc<dyn AdapterExecution>) -> Result<DoorLifecycle> {
    Ok(DoorLifecycle::new(
        execution,
        Arc::clone(&hub.pool),
        uuid(HUB)?,
    ))
}

fn evaluate(
    port: &DoorLifecycle,
    session: &LifecycleSession,
    event: LifecycleEvent,
    data: Map<String, Value>,
    deadline: Instant,
) -> Result<LifecyclePass> {
    Ok(runtime()?.block_on(port.evaluate(session, event, data, deadline)))
}

fn soon() -> Instant {
    Instant::now() + Duration::from_secs(30)
}

/// A deadline that has already passed when the event is entered.
fn past() -> Instant {
    Instant::now()
        .checked_sub(Duration::from_secs(1))
        .unwrap_or_else(Instant::now)
}

fn tool_data() -> Map<String, Value> {
    Map::from_iter([
        ("tool_name".to_owned(), json!("Read")),
        ("tool_input".to_owned(), json!({"file_path": "README.md"})),
    ])
}

/// Whether `decision` stops the turn: a typed block, or the pass's own deny or block.
fn blocks(decision: &LifecycleDecision) -> bool {
    match decision {
        LifecycleDecision::Blocked { .. } => true,
        LifecycleDecision::Response(response) => matches!(
            response.get("decision").and_then(Value::as_str),
            Some("deny" | "block")
        ),
        LifecycleDecision::NoDecision => false,
    }
}

/// A4a: an owned web-chat event runs the door's own pass and returns its decision
/// (py _lifecycle.py:119-214 builds the event, then mirrors HookManager.handle; the result dict
/// carries the pass's decision, :386-391). Cases: the pass blocks a tool, the pass answers, and a
/// pass with no answer is no decision.
#[test]
fn an_owned_web_chat_event_returns_the_door_pass_decision() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let session = chat_session("claude")?;

    // Blocked: the door's rule pass denies the tool.
    let pass = Recorder::new(deny);
    let door: Arc<dyn AdapterExecution> = Arc::new(binding(&hub, Parts::with(&pass)));
    let blocked = evaluate(
        &port(&hub, door)?,
        &session,
        LifecycleEvent::BeforeTool,
        tool_data(),
        soon(),
    )?;
    assert_eq!(
        pass.seen().and_then(|seen| seen.session_id),
        Some(uuid(SESSION)?),
        "the door's pass ran for the runtime's session"
    );
    assert!(blocks(&blocked.decision), "{:?}", blocked.decision);

    // Response: the door's rule pass allows; its answer comes back as the decision.
    let pass = Recorder::new(allow);
    let door: Arc<dyn AdapterExecution> = Arc::new(binding(&hub, Parts::with(&pass)));
    let answered = evaluate(
        &port(&hub, door)?,
        &session,
        LifecycleEvent::BeforeAgent,
        Map::from_iter([("prompt".to_owned(), json!("hello"))]),
        soon(),
    )?;
    assert!(pass.seen().is_some(), "the door's pass ran");
    match &answered.decision {
        LifecycleDecision::Response(response) => assert_eq!(
            response.get("decision").and_then(Value::as_str),
            Some("allow"),
            "{response:?}"
        ),
        other => return Err(anyhow!("an allowing pass answers a response: {other:?}")),
    }

    // NoDecision: the bound execution answers nothing.
    let executions = Executions::answering(empty);
    let quiet = evaluate(
        &port(&hub, executions.clone())?,
        &session,
        LifecycleEvent::Stop,
        Map::new(),
        soon(),
    )?;
    assert_eq!(
        executions.seen().len(),
        1,
        "the owned Stop is dispatched once"
    );
    assert_eq!(quiet.decision, LifecycleDecision::NoDecision);
    Ok(())
}

/// L-5256c: an owned BeforeAgent through the real door runs the live (non-replay) agent turn. A
/// lifecycle call is in process: it carries no spool key and is never a detached replay, so the
/// native BeforeAgent injects a spawned session's first-turn preamble (A15) and its staged
/// effects come back as the prompt delivery. The replay branch would answer an empty response
/// and stage nothing.
#[test]
fn an_owned_before_agent_through_the_real_door_runs_the_live_agent_turn() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    admin.execute(
        "UPDATE sessions SET turn_count = 0 WHERE id = $1::text::uuid",
        &[&SESSION],
    )?;
    admin.execute(
        "INSERT INTO session_variables (session_id, variables)
         VALUES ($1::text::uuid, $2::text::jsonb)",
        &[
            &SESSION,
            &json!({"is_spawned_agent": true, "_agent_type": "fixture-agent"}).to_string(),
        ],
    )?;
    let body = json!({
        "name": "fixture-agent",
        "prompts": {"agent": "Synthetic role preamble"},
        "workflows": {"rule_selectors": {}}
    });
    admin.execute(
        "INSERT INTO agent_definitions (id, project_id, name, definition_json, enabled)
         VALUES (gen_random_uuid(), $1::text::uuid, 'fixture-agent', $2::text::jsonb, true)",
        &[&PROJECT, &body.to_string()],
    )?;
    let session = chat_session("claude")?;

    let pass = Recorder::new(allow);
    let door: Arc<dyn AdapterExecution> = Arc::new(binding(&hub, Parts::with(&pass)));
    let answered = evaluate(
        &port(&hub, door)?,
        &session,
        LifecycleEvent::BeforeAgent,
        Map::from_iter([("prompt".to_owned(), json!("hello"))]),
        soon(),
    )?;
    assert!(pass.seen().is_some(), "the door's pass ran");
    let LifecycleDecision::Response(response) = &answered.decision else {
        return Err(anyhow!(
            "an allowed BeforeAgent answers a response: {:?}",
            answered.decision
        ));
    };
    assert_eq!(
        response.get("decision").and_then(Value::as_str),
        Some("allow"),
        "{response:?}"
    );
    assert_eq!(
        response.get("context").and_then(Value::as_str),
        Some("Synthetic role preamble"),
        "the live BeforeAgent injected the first-turn preamble: {response:?}"
    );
    let staged = answered
        .prompt_delivery
        .as_ref()
        .and_then(PromptDelivery::pending)
        .map(|pending| pending.staged.clone())
        .ok_or_else(|| anyhow!("the live BeforeAgent's staged effects come back as a delivery"))?;
    assert_eq!(
        staged
            .get("session_variables")
            .and_then(|variables| variables.get("_agent_context_injected")),
        Some(&json!(true)),
        "{staged:?}"
    );
    Ok(())
}

/// A spawned session on its first turn, whose installed agent definition carries a preamble.
fn spawned_first_turn(hub: &Hub) -> Result<()> {
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    admin.execute(
        "UPDATE sessions SET turn_count = 0 WHERE id = $1::text::uuid",
        &[&SESSION],
    )?;
    admin.execute(
        "INSERT INTO session_variables (session_id, variables)
         VALUES ($1::text::uuid, $2::text::jsonb)",
        &[
            &SESSION,
            &json!({"is_spawned_agent": true, "_agent_type": "fixture-agent"}).to_string(),
        ],
    )?;
    let body = json!({
        "name": "fixture-agent",
        "prompts": {"agent": "Synthetic role preamble"},
        "workflows": {"rule_selectors": {}}
    });
    admin.execute(
        "INSERT INTO agent_definitions (id, project_id, name, definition_json, enabled)
         VALUES (gen_random_uuid(), $1::text::uuid, 'fixture-agent', $2::text::jsonb, true)",
        &[&PROJECT, &body.to_string()],
    )?;
    Ok(())
}

/// A BeforeAgent pass that stages the first-turn marker the native handler also stages, beside
/// a key only it stages.
fn staging_not_injected() -> Result<DriverOutcome, DriverError> {
    Ok(DriverOutcome {
        staged_effects: StagedEffects {
            session_variables: Some(json!({"_agent_context_injected": false, "rule_only": 1})),
            ..StagedEffects::default()
        },
        ..decided(HookResponse::default())
    })
}

/// The door's rule pass and the native BeforeAgent stage the same key. The dispatcher merges the
/// rule pass's effects first and the handler's last (_agent.py:373-377), so the handler's value
/// wins and the rule pass's other key stays in the handback.
#[test]
fn a_door_handlers_staged_effects_win_over_the_rule_pass() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    spawned_first_turn(&hub)?;
    let session = chat_session("claude")?;
    let answered = evaluate(
        &door_port(&hub, staging_not_injected)?,
        &session,
        LifecycleEvent::BeforeAgent,
        Map::from_iter([("prompt".to_owned(), json!("hello"))]),
        soon(),
    )?;
    let staged = answered
        .prompt_delivery
        .as_ref()
        .and_then(PromptDelivery::pending)
        .map(|pending| pending.staged.clone())
        .ok_or_else(|| {
            anyhow!("the allowed BeforeAgent's staged effects come back as a delivery")
        })?;
    let variables = staged.get("session_variables");
    assert_eq!(
        variables.and_then(|variables| variables.get("_agent_context_injected")),
        Some(&json!(true)),
        "the handler's value wins: {staged:?}"
    );
    assert_eq!(
        variables.and_then(|variables| variables.get("rule_only")),
        Some(&json!(1)),
        "the rule pass's own key stays: {staged:?}"
    );
    Ok(())
}

/// Native AGY chat passes each lifecycle request through the rule door once.
#[test]
fn agy_web_chat_dispatches_lifecycle_policy() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let session = chat_session("agy")?;
    for event in [LifecycleEvent::SessionStart, LifecycleEvent::BeforeTool] {
        let executions = Executions::answering(empty);
        let pass = evaluate(
            &port(&hub, executions.clone())?,
            &session,
            event,
            tool_data(),
            soon(),
        )?;
        assert_eq!(executions.seen().len(), 1, "{event:?} dispatches once");
        assert_eq!(pass.decision, LifecycleDecision::NoDecision, "{event:?}");
        assert!(pass.prompt_delivery.is_none(), "{event:?}");
    }
    Ok(())
}

/// A4c: a BeforeTool while the door is unbound is blocked, so the tool never runs (fail closed:
/// py _lifecycle.py:483-490 blocks a failed tool lifecycle; gchat WorkerLifecycle blocks a
/// failed BeforeTool evaluation).
#[test]
fn before_tool_while_the_door_is_unbound_is_blocked_and_runs_no_tool() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let pass = evaluate(
        &port(&hub, Arc::new(UnboundAdapterExecution))?,
        &chat_session("claude")?,
        LifecycleEvent::BeforeTool,
        tool_data(),
        soon(),
    )?;
    assert!(
        matches!(pass.decision, LifecycleDecision::Blocked { .. }),
        "{:?}",
        pass.decision
    );
    assert!(pass.prompt_delivery.is_none());
    Ok(())
}

/// A4d: a BeforeTool entered past its deadline is blocked without dispatching, so the tool never
/// runs (the caller's absolute deadline bounds the pass; WorkerLifecycle blocks a failed
/// BeforeTool).
#[test]
fn before_tool_entered_past_its_deadline_is_blocked_and_runs_no_tool() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let executions = Executions::answering(empty);
    let pass = evaluate(
        &port(&hub, executions.clone())?,
        &chat_session("claude")?,
        LifecycleEvent::BeforeTool,
        tool_data(),
        past(),
    )?;
    assert!(
        matches!(pass.decision, LifecycleDecision::Blocked { .. }),
        "{:?}",
        pass.decision
    );
    assert!(
        executions.seen().is_empty(),
        "no pass starts past the deadline"
    );
    Ok(())
}

/// A4d2: a BeforeTool whose deadline expires while the pass runs is blocked at the deadline, and
/// the pass stops: a marker the pass would set after the deadline never runs (v5 amendment).
#[test]
fn before_tool_whose_deadline_expires_in_flight_is_blocked_and_the_pass_stops() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let hold = Duration::from_millis(600);
    let executions = Executions::holding(hold);
    let runtime = runtime()?;
    let port = port(&hub, executions.clone())?;
    let session = chat_session("claude")?;
    let started = Instant::now();
    let pass = runtime.block_on(port.evaluate(
        &session,
        LifecycleEvent::BeforeTool,
        tool_data(),
        started + Duration::from_millis(150),
    ));
    let answered = started.elapsed();
    // A pass that survived the deadline would signal this marker.
    let marker = runtime.block_on(async {
        tokio::time::timeout(
            hold + Duration::from_millis(300),
            executions.marker.notified(),
        )
        .await
    });

    assert_eq!(executions.seen().len(), 1, "the pass started in time");
    assert!(
        matches!(pass.decision, LifecycleDecision::Blocked { .. }),
        "{:?}",
        pass.decision
    );
    assert!(
        answered < hold,
        "answered at the deadline, not after the pass: {answered:?}"
    );
    assert!(
        marker.is_err(),
        "the cancelled pass scheduled nothing after the deadline"
    );
    Ok(())
}

/// A4e: every other owned event answers no decision when the door is unbound or the deadline
/// has passed (py _lifecycle.py:491-494 returns None outside the tool block).
#[test]
fn other_events_unbound_or_expired_answer_no_decision() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let session = chat_session("claude")?;
    for event in [
        LifecycleEvent::SessionStart,
        LifecycleEvent::BeforeAgent,
        LifecycleEvent::AfterTool,
        LifecycleEvent::Stop,
        LifecycleEvent::SessionEnd,
    ] {
        let unbound = evaluate(
            &port(&hub, Arc::new(UnboundAdapterExecution))?,
            &session,
            event,
            Map::new(),
            soon(),
        )?;
        assert_eq!(
            unbound.decision,
            LifecycleDecision::NoDecision,
            "unbound {event:?}"
        );
        assert!(unbound.prompt_delivery.is_none(), "unbound {event:?}");

        let executions = Executions::answering(empty);
        let expired = evaluate(
            &port(&hub, executions.clone())?,
            &session,
            event,
            Map::new(),
            past(),
        )?;
        assert_eq!(
            expired.decision,
            LifecycleDecision::NoDecision,
            "expired {event:?}"
        );
        assert!(
            executions.seen().is_empty(),
            "expired {event:?} dispatches nothing"
        );
    }
    Ok(())
}

/// A4f: the door admits the runtime's trusted identity, never what the payload names. The data
/// names another session, project and provider; admission still carries the runtime session as
/// the platform session, its provider as the source, and the hub's local scope (py
/// _lifecycle.py:166-200: session, source and project come from the chat session, `data` only
/// rides along).
#[test]
fn the_door_admits_the_trusted_lifecycle_identity_over_payload_fields() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let executions = Executions::answering(empty);
    let mut data = tool_data();
    data.insert("session_id".to_owned(), json!(PAYLOAD_SESSION));
    data.insert("project_id".to_owned(), json!(PAYLOAD_PROJECT));
    data.insert("source".to_owned(), json!("codex"));
    data.insert("provider".to_owned(), json!("codex"));
    evaluate(
        &port(&hub, executions.clone())?,
        &chat_session("claude")?,
        LifecycleEvent::BeforeTool,
        data,
        soon(),
    )?;

    let seen = executions.seen();
    let [admitted] = seen.as_slice() else {
        return Err(anyhow!("one delivery is admitted, got {seen:?}"));
    };
    assert_eq!(admitted.platform_session.as_deref(), Some(SESSION));
    assert_eq!(admitted.source, "claude");
    assert_eq!(admitted.scope, EpochScope::Local);
    assert_eq!(admitted.hub, Some(uuid(HUB)?));
    for (key, trusted) in [("session_id", SESSION), ("project_id", PROJECT)] {
        if let Some(named) = admitted.input.get(key) {
            assert_eq!(
                named,
                &json!(trusted),
                "the envelope's {key} is the trusted one"
            );
        }
    }

    // The consumed boundary: the door's own rule pass runs for the trusted session and project,
    // whatever the payload names (security 23417, lead 897d7899 (c)).
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let pass = Recorder::new(allow);
    let door: Arc<dyn AdapterExecution> = Arc::new(binding(&hub, Parts::with(&pass)));
    let mut trusted = chat_session("claude")?;
    trusted.project_path = Some(hub.project_dir.clone());
    let mut data = tool_data();
    data.insert("session_id".to_owned(), json!(PAYLOAD_SESSION));
    data.insert("project_id".to_owned(), json!(PAYLOAD_PROJECT));
    evaluate(
        &port(&hub, door)?,
        &trusted,
        LifecycleEvent::BeforeTool,
        data,
        soon(),
    )?;
    let seen = pass
        .seen()
        .ok_or_else(|| anyhow!("the door's rule pass ran"))?;
    assert_eq!(seen.session_id, Some(uuid(SESSION)?), "the trusted session");
    assert_eq!(
        seen.project,
        PassProject::Project(uuid(PROJECT)?),
        "the pass is scoped to the trusted project"
    );
    assert_eq!(
        seen.event_project.as_deref(),
        Some(PROJECT),
        "the rules read the trusted project"
    );
    Ok(())
}

const PLAN_FILE: &str = "/fixture/project/.gobby/plans/a.md";

fn plan_write() -> AdmittedWrite {
    AdmittedWrite {
        targets: vec![PLAN_FILE.into()],
        is_plan: true,
    }
}

fn admitting() -> Result<DriverOutcome, DriverError> {
    Ok(decided(HookResponse {
        plan_write: Some(plan_write()),
        ..HookResponse::default()
    }))
}

/// The rules judge a tool call in the chat's own mode, and what the rule pass noted about a
/// plan write reaches the chat beside the answer. The payload names neither.
#[test]
fn a_tool_call_carries_the_chats_mode_in_and_the_plan_write_note_out() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    for (reply, noted) in [(admitting as fn() -> _, Some(plan_write())), (allow, None)] {
        let pass = Recorder::new(reply);
        let door: Arc<dyn AdapterExecution> = Arc::new(binding(&hub, Parts::with(&pass)));
        let port = port(&hub, door)?;
        let mut session = chat_session("claude")?;
        session.chat_mode = Some("bypass".to_owned());
        evaluate(
            &port,
            &session,
            LifecycleEvent::BeforeTool,
            tool_data(),
            soon(),
        )?;
        let before = pass
            .seen()
            .ok_or_else(|| anyhow!("the door's rule pass saw the initial mode"))?;
        assert_eq!(
            before.chat,
            [Some(json!("web_chat")), Some(json!("bypass"))]
        );
        // Keep the stored row untouched. The next rule pass must use the live mode.
        session.chat_mode = Some("plan".to_owned());
        let mut data = tool_data();
        data.insert("chat_mode".to_owned(), json!("bypass"));
        data.insert("plan_write".to_owned(), json!(["/fixture/forged.md"]));
        let answered = evaluate(&port, &session, LifecycleEvent::BeforeTool, data, soon())?;
        let seen = pass
            .seen()
            .ok_or_else(|| anyhow!("the door's rule pass ran"))?;
        assert_eq!(seen.chat, [Some(json!("web_chat")), Some(json!("plan"))]);
        assert_eq!(answered.plan_write, noted);
        let LifecycleDecision::Response(response) = &answered.decision else {
            return Err(anyhow!("the pass answers: {:?}", answered.decision));
        };
        assert!(!response.contains_key("plan_write"), "{response:?}");
    }
    Ok(())
}

/// The marks the rule pass sees on one chat event.
fn marks(hub: &Hub, event: LifecycleEvent, data: Value) -> Result<HookLifecycle> {
    let Value::Object(data) = data else {
        return Err(anyhow!("event data is an object"));
    };
    let pass = Recorder::new(allow);
    let door: Arc<dyn AdapterExecution> = Arc::new(binding(hub, Parts::with(&pass)));
    evaluate(
        &port(hub, door)?,
        &chat_session("claude")?,
        event,
        data,
        soon(),
    )?;
    pass.marks()
        .ok_or_else(|| anyhow!("the door's rule pass ran"))
}

/// py _lifecycle.py:216-221: the reason of a Stop says how the turn ended. A Stop without one is
/// Claude's question whether it may stop, which ends nothing.
#[test]
fn a_stop_reason_becomes_the_outcome_of_the_turn() -> Result<()> {
    use TurnDisposition::{Completed, EndedNonUser, Unknown};
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    for (data, outcome) in [
        (json!({"reason": "completed"}), Completed),
        (json!({"reason": "error"}), EndedNonUser),
        (json!({"reason": "failed"}), EndedNonUser),
        (json!({"reason": "cancelled"}), EndedNonUser),
        (json!({"reason": "canceled"}), EndedNonUser),
        (json!({"reason": "shutdown"}), EndedNonUser),
        (json!({"reason": "Completed"}), Unknown),
        (json!({"reason": ["completed"]}), Unknown),
        (json!({"stop_hook_active": true}), Unknown),
    ] {
        let seen = marks(&hub, LifecycleEvent::Stop, data.clone())?;
        assert_eq!(seen.turn_disposition, outcome, "{data}");
    }
    // The door holds a compaction that names no manual trigger.
    let other = json!({"reason": "completed", "trigger": "manual"});
    let seen = marks(&hub, LifecycleEvent::PreCompact, other)?;
    assert_eq!(seen.turn_disposition, Unknown);
    Ok(())
}

/// py _lifecycle.py:222-230: what the chat runtime says about a wait reaches the event, and an
/// unusable value changes nothing.
#[test]
fn a_chats_wait_marks_reach_the_event() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    for (value, kind) in [
        (json!("input"), Some(WaitKind::Input)),
        (json!("approval"), Some(WaitKind::Approval)),
        (json!("handoff"), Some(WaitKind::Handoff)),
        (json!("other"), None),
        (json!(1), None),
    ] {
        let data = json!({"_gobby_wait_kind": value});
        let seen = marks(&hub, LifecycleEvent::ToolPermissionRequest, data)?;
        assert_eq!(seen.wait_kind, kind, "{value}");
    }
    for (value, resolution) in [
        (json!("resumed"), Some(WaitResolution::Resumed)),
        (json!("abandoned"), Some(WaitResolution::Abandoned)),
        (json!("ambiguous"), Some(WaitResolution::Ambiguous)),
        (json!("other"), None),
        (json!({"resumed": true}), None),
    ] {
        let data = json!({"_gobby_wait_resolution": value});
        let seen = marks(&hub, LifecycleEvent::ToolApprovalNotification, data)?;
        assert_eq!(seen.wait_resolution, resolution, "{value}");
    }
    Ok(())
}

/// py _lifecycle.py:205-214 and events.py:199-234: a resolution names the wait it ends.
#[test]
fn a_chat_event_names_the_request_it_waits_for() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    for (data, request) in [
        (json!({"interaction_id": "plan-1"}), "plan-1"),
        (json!({"tool_use_id": "tool-1"}), "tool-1"),
        // The chat's own order comes before the shared one.
        (
            json!({"request_id": "request-1", "tool_call_id": "call-1", "tool_use_id": "tool-1"}),
            "tool-1",
        ),
        (
            json!({"request_id": "request-1", "tool_call_id": "call-1", "tool_use_id": ""}),
            "call-1",
        ),
    ] {
        let seen = marks(&hub, LifecycleEvent::ToolApprovalNotification, data.clone())?;
        assert_eq!(seen.request_id.as_deref(), Some(request), "{data}");
        assert_eq!(seen.wait_token.as_deref(), Some(request), "{data}");
    }
    Ok(())
}

/// A question waits for input. The model writes the input of a tool call, so names in it mark
/// nothing.
#[test]
fn a_tool_calls_input_marks_nothing() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let input = json!({
        "reason": "completed", "_gobby_wait_kind": "handoff",
        "_gobby_wait_resolution": "resumed", "request_id": "forged",
    });
    for (tool, kind) in [("Read", None), ("AskUserQuestion", Some(WaitKind::Input))] {
        let data = json!({"tool_name": tool, "tool_input": input, "tool_use_id": "tool-1"});
        let seen = marks(&hub, LifecycleEvent::BeforeTool, data)?;
        assert_eq!(seen.turn_disposition, TurnDisposition::Unknown, "{tool}");
        assert_eq!(seen.wait_kind, kind, "{tool}");
        assert_eq!(seen.wait_resolution, None, "{tool}");
        assert_eq!(seen.request_id.as_deref(), Some("tool-1"), "{tool}");
    }
    Ok(())
}

/// The wait marks are the chat runtime's alone: a CLI's hook that names them marks nothing.
#[test]
fn a_hook_through_the_http_door_cannot_mark_a_wait() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let pass = Recorder::new(allow);
    let home = Home::new(Some(HUB));
    let execution = Arc::new(binding(&hub, Parts::with(&pass)));
    let door = scripted_door(&home.path, execution, json!({}));
    let mut input = hub_tool_call(&hub.project_dir);
    input["hook_event_name"] = json!("PreToolUse");
    input["_gobby_wait_kind"] = json!("approval");
    input["_gobby_wait_resolution"] = json!("resumed");
    let body = delivery("claude", "pre-tool-use", input);
    let request = session_post("n-1767225600000-wait-marks", &body, SESSION);
    let peer = PEER.parse()?;
    runtime()?.block_on(async { observe(door.handle(request, peer, false).await).await });
    let seen = pass
        .marks()
        .ok_or_else(|| anyhow!("the door's rule pass ran"))?;
    assert_eq!(seen.wait_kind, None);
    assert_eq!(seen.wait_resolution, None);
    Ok(())
}

fn hold_stop() -> Result<DriverOutcome, DriverError> {
    Ok(decided(HookResponse {
        decision: HookDecision::Block,
        reason: Some("one task is open".to_owned()),
        ..HookResponse::default()
    }))
}

/// Through the real dispatch: only a Stop with a reason ends the turn, only "completed" completes
/// it, and a Stop the rules hold changes neither the turn nor the hook effects.
#[test]
fn a_chat_stop_ends_the_turn_only_with_a_reason() -> Result<()> {
    for (rules, data, outcome) in [
        (
            allow as fn() -> _,
            json!({"reason": "completed"}),
            Some("completed"),
        ),
        (
            allow,
            json!({"reason": "cancelled"}),
            Some("ended_non_user"),
        ),
        (allow, json!({"stop_hook_active": false}), None),
        (hold_stop, json!({"stop_hook_active": false}), None),
    ] {
        let hub = Hub::new(Some(HUB))?;
        hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
        seed_live_effects(&hub, "active", "active")?;
        let before = snapshot(&hub)?;
        let pass = Recorder::new(rules);
        let door: Arc<dyn AdapterExecution> = Arc::new(binding(&hub, Parts::with(&pass)));
        let answered = evaluate(
            &port(&hub, door)?,
            &chat_session("claude")?,
            LifecycleEvent::Stop,
            data.as_object().cloned().unwrap_or_default(),
            soon(),
        )?;
        let after = snapshot(&hub)?;
        if let Some(outcome) = outcome {
            assert_eq!(after.lifecycle["turn_state"], "terminal", "{data}");
            assert_eq!(after.lifecycle["disposition"], outcome, "{data}");
        } else {
            assert_eq!(after.lifecycle, before.lifecycle, "{data}");
        }
        if rules().is_ok_and(|held| held.response.decision == HookDecision::Block) {
            assert_eq!(after, before);
            let LifecycleDecision::Response(response) = &answered.decision else {
                return Err(anyhow!("the rules answer: {:?}", answered.decision));
            };
            assert_eq!(response["decision"], "block");
            assert_eq!(response["reason"], "one task is open");
        }
    }
    Ok(())
}

/// The hub rows the acknowledgement rows read: `SESSION` and `OTHER` on the hub, `FOREIGN` on
/// another machine, and one undelivered message to each of them.
fn acknowledgement_hub() -> Result<Hub> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    hub.session(OTHER, "claude-external-other", HUB, "claude", PROJECT)?;
    hub.session(FOREIGN, "claude-external-foreign", NODE, "claude", PROJECT)?;
    connect_readwrite_without_grant(hub.database.url())?.batch_execute(&format!(
        "INSERT INTO session_variables (session_id, variables) VALUES
             ('{SESSION}', '{{}}'::jsonb), ('{OTHER}', '{{}}'::jsonb),
             ('{FOREIGN}', '{{}}'::jsonb);
         INSERT INTO inter_session_messages (id, from_session, to_session, content, priority,
             sent_at, message_type, delivered_at) VALUES
             ('{OWN_MESSAGE}', '{OTHER}', '{SESSION}', 'synthetic own', 'normal', now(),
              'message', NULL),
             ('{OTHER_MESSAGE}', '{SESSION}', '{OTHER}', 'synthetic other', 'normal', now(),
              'message', NULL),
             ('{NODE_MESSAGE}', '{OTHER}', '{FOREIGN}', 'synthetic node', 'normal', now(),
              'message', NULL);"
    ))?;
    Ok(hub)
}

/// A BeforeAgent pass that stages `flag` as a session variable and owes `messages` to `session`.
fn staging_for(session: &str, flag: &str, messages: &[&str]) -> Result<DriverOutcome, DriverError> {
    Ok(DriverOutcome {
        staged_effects: StagedEffects {
            session_variables: Some(json!({"synthetic_flag": flag})),
            pending_message_ids: Some(json!(messages)),
            pending_message_session_id: Some(json!(session)),
            ..StagedEffects::default()
        },
        ..decided(HookResponse::default())
    })
}

fn staging_own() -> Result<DriverOutcome, DriverError> {
    staging_for(SESSION, "own", &[OWN_MESSAGE])
}

/// `OTHER`'s staging owes no message, so a refusal of its receipt under another session can
/// only come from the receipt's owner.
fn staging_other_variables_only() -> Result<DriverOutcome, DriverError> {
    staging_for(OTHER, "other", &[])
}

/// A port over the real door, whose rule pass answers `reply`.
fn door_port(
    hub: &Hub,
    reply: fn() -> Result<DriverOutcome, DriverError>,
) -> Result<DoorLifecycle> {
    let door: Arc<dyn AdapterExecution> =
        Arc::new(binding(hub, Parts::with(&Recorder::new(reply))));
    port(hub, door)
}

/// The prompt delivery `port` issues on `session`'s BeforeAgent, if it issues one.
fn issued(port: &DoorLifecycle, session: &str) -> Result<Option<PromptDelivery>> {
    let mut identity = chat_session("claude")?;
    identity.session_id = uuid(session)?;
    let pass = evaluate(
        port,
        &identity,
        LifecycleEvent::BeforeAgent,
        Map::new(),
        soon(),
    )?;
    Ok(pass.prompt_delivery)
}

/// Settles `acknowledgement` at the port's settlement boundary.
fn settle(
    port: &DoorLifecycle,
    acknowledgement: &PromptAcknowledgement,
) -> Result<Result<(), LifecycleError>> {
    Ok(runtime()?.block_on(port.settle(acknowledgement, soon())))
}

/// Every row an acknowledgement could change: the three sessions' variables and the three
/// messages' delivery times.
fn settlement_rows(hub: &Hub) -> Result<(Vec<Value>, Vec<Option<String>>)> {
    Ok((
        vec![
            variables(hub, SESSION)?,
            variables(hub, OTHER)?,
            variables(hub, FOREIGN)?,
        ],
        vec![
            delivered_at(hub, OWN_MESSAGE)?,
            delivered_at(hub, OTHER_MESSAGE)?,
            delivered_at(hub, NODE_MESSAGE)?,
        ],
    ))
}

/// The staged one-shot payload: one session variable.
fn staged(flag: &str) -> Map<String, Value> {
    Map::from_iter([(
        "session_variables".to_owned(),
        json!({"synthetic_flag": flag}),
    )])
}

/// `session`'s stored variables.
fn variables(hub: &Hub, session: &str) -> Result<Value> {
    let row = connect_readwrite_without_grant(hub.database.url())?.query_one(
        "SELECT variables FROM session_variables WHERE session_id = $1::text::uuid",
        &[&session],
    )?;
    Ok(row.get(0))
}

/// When `message` was delivered, as text; `None` while it is pending.
fn delivered_at(hub: &Hub, message: &str) -> Result<Option<String>> {
    let row = connect_readwrite_without_grant(hub.database.url())?.query_one(
        "SELECT delivered_at::text FROM inter_session_messages WHERE id = $1::text::uuid",
        &[&message],
    )?;
    Ok(row.get(0))
}

fn acknowledge(
    port: &DoorLifecycle,
    delivery: &mut PromptDelivery,
) -> Result<Result<(), LifecycleError>> {
    Ok(runtime()?.block_on(port.acknowledge_prompt(delivery, soon())))
}

/// A4g: acknowledging an owned prompt delivery commits its staged payload and then marks its
/// pending messages delivered, and the delivery is no longer pending (py _lifecycle.py:440-476,
/// commit_staged_effects then _mark_pending_messages_delivered, inter_session_messages.py:436).
#[test]
fn acknowledge_prompt_settles_the_owned_delivery_and_its_messages() -> Result<()> {
    let hub = acknowledgement_hub()?;
    let port = door_port(&hub, staging_own)?;
    let mut delivery = issued(&port, SESSION)?
        .ok_or_else(|| anyhow!("the door issues the BeforeAgent prompt delivery"))?;

    assert_eq!(acknowledge(&port, &mut delivery)?, Ok(()));
    assert!(delivery.pending().is_none(), "the delivery is settled");
    assert_eq!(
        variables(&hub, SESSION)?.get("synthetic_flag"),
        Some(&json!("own"))
    );
    assert!(
        delivered_at(&hub, OWN_MESSAGE)?.is_some(),
        "the message is delivered"
    );
    assert!(
        delivered_at(&hub, OTHER_MESSAGE)?.is_none(),
        "no other message moves"
    );
    Ok(())
}

/// A4h, duplicate-message idempotence: once an issued delivery has settled, a fresh delivery the
/// door never issued, carrying the same payload and messages, is refused and has no effect,
/// because settlement is bound to issued delivery identity (lead 58e678ed (5); py
/// mark_delivered_batch only moves undelivered rows, inter_session_messages.py:343-364).
#[test]
fn a_fresh_delivery_of_an_already_settled_payload_changes_nothing() -> Result<()> {
    let hub = acknowledgement_hub()?;
    let port = door_port(&hub, staging_own)?;
    let mut first = issued(&port, SESSION)?
        .ok_or_else(|| anyhow!("the door issues the BeforeAgent prompt delivery"))?;
    assert_eq!(acknowledge(&port, &mut first)?, Ok(()));
    // A changed-state sentinel: a second commit of the payload would show here.
    reset_settlement(&hub)?;
    let before = settlement_rows(&hub)?;

    let mut fresh =
        PromptDelivery::new(uuid(SESSION)?, staged("own"), vec![OWN_MESSAGE.to_owned()]);
    assert!(
        acknowledge(&port, &mut fresh)?.is_err(),
        "an unissued id is refused"
    );
    assert_eq!(
        settlement_rows(&hub)?,
        before,
        "an unissued id settles nothing"
    );
    Ok(())
}

/// A4h2, a lost reply on one receipt identity: the first settle of the issued receipt commits,
/// its reply is lost so the caller still owes the delivery, and the same (session, delivery)
/// receipt is presented again at the settlement boundary and through `acknowledge_prompt`. It
/// settles once: both answer Ok and a changed-state sentinel shows no second commit (gchat
/// lifecycle.rs:100-108; lead 897d7899 (a), 8cfbbc2e (f)).
#[test]
fn a_receipt_re_presented_after_a_lost_reply_settles_once() -> Result<()> {
    let hub = acknowledgement_hub()?;
    let port = door_port(&hub, staging_own)?;
    let mut delivery = issued(&port, SESSION)?
        .ok_or_else(|| anyhow!("the door issues the BeforeAgent prompt delivery"))?;
    let receipt = delivery
        .pending()
        .ok_or_else(|| anyhow!("an issued delivery is pending"))?;

    assert_eq!(settle(&port, receipt)?, Ok(()), "the first settle commits");
    assert!(delivered_at(&hub, OWN_MESSAGE)?.is_some());
    // The reply is lost after the commit: the delivery is never marked, and the sentinel rows
    // are put back so that a second commit would show.
    reset_settlement(&hub)?;
    let before = settlement_rows(&hub)?;

    let receipt = delivery
        .pending()
        .ok_or_else(|| anyhow!("the unanswered delivery is still owed"))?;
    assert_eq!(settle(&port, receipt)?, Ok(()), "the re-presented receipt");
    assert_eq!(settlement_rows(&hub)?, before, "no second commit");
    assert_eq!(acknowledge(&port, &mut delivery)?, Ok(()), "the retry");
    assert!(
        delivery.pending().is_none(),
        "the retry clears the delivery"
    );
    assert_eq!(settlement_rows(&hub)?, before, "still no second commit");
    Ok(())
}

/// L-5256b, an unknown COMMIT outcome: the settling connection is ended while it commits, so
/// the outcome is never observed. The receipt is refused from then on, through `settle` and
/// `acknowledge_prompt`, stays owed to its caller, and its payload is never applied again, even
/// once a commit would succeed (lead a49f789b; the fault is the one in gruntime config_write's
/// indeterminate_commit_is_reported). The row witnesses the boundary: the fault fires at the
/// settlement's COMMIT, the server keeps nothing, and the pool reports the same fault as
/// `IndeterminateCommit`, so the refusal follows from that outcome and no known rollback
/// (lead d898d3f6; R23417-5256-R3-RUN-HOLD).
#[test]
fn a_settlement_whose_commit_outcome_is_unknown_is_never_applied_again() -> Result<()> {
    let hub = acknowledgement_hub()?;
    let port = door_port(&hub, staging_own)?;
    let mut delivery = issued(&port, SESSION)?
        .ok_or_else(|| anyhow!("the door issues the BeforeAgent prompt delivery"))?;
    connect_readwrite_without_grant(hub.database.url())?.batch_execute(
        "CREATE SEQUENCE synthetic_lose_connection_fired;
         CREATE FUNCTION synthetic_lose_connection() RETURNS trigger LANGUAGE plpgsql
         SECURITY DEFINER AS $$ BEGIN
             PERFORM nextval('synthetic_lose_connection_fired');
             PERFORM pg_terminate_backend(pg_backend_pid()); RETURN NULL;
         END $$;
         CREATE CONSTRAINT TRIGGER synthetic_lose_connection AFTER UPDATE ON inter_session_messages
         DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
         EXECUTE FUNCTION synthetic_lose_connection();",
    )?;
    let untouched = settlement_rows(&hub)?;
    let receipt = delivery
        .pending()
        .ok_or_else(|| anyhow!("an issued delivery is pending"))?;
    assert_eq!(
        settle(&port, receipt)?,
        Err(LifecycleError::Unavailable),
        "the commit outcome is unknown"
    );
    // The boundary: the settlement reached COMMIT, where the deferred trigger fired and ended
    // its connection, and the server kept none of it.
    assert_eq!(
        fault_fired(&hub)?,
        1,
        "the settlement's COMMIT fired the fault"
    );
    assert_eq!(
        settlement_rows(&hub)?,
        untouched,
        "the server rolled it back"
    );
    // The pool reports this fault as an unknown COMMIT outcome, never a known rejection.
    let other = OTHER_MESSAGE;
    let probe = runtime()?.block_on(hub.pool.transaction(
        None,
        async |tx| -> Result<u64, TransactionError> {
            tx.execute(
                "UPDATE inter_session_messages SET delivered_at = now() WHERE id::text = $1",
                &[&other],
            )
            .await
        },
    ));
    assert!(
        matches!(probe, Err(TransactionError::IndeterminateCommit(_))),
        "the fault is an IndeterminateCommit: {probe:?}"
    );
    assert_eq!(fault_fired(&hub)?, 2, "the probe's COMMIT fired the fault");

    // From here a commit would succeed, so a second settlement would show in the rows.
    connect_readwrite_without_grant(hub.database.url())?.batch_execute(
        "DROP TRIGGER synthetic_lose_connection ON inter_session_messages;
         DROP FUNCTION synthetic_lose_connection();
         DROP SEQUENCE synthetic_lose_connection_fired;",
    )?;
    let before = settlement_rows(&hub)?;
    let receipt = delivery
        .pending()
        .ok_or_else(|| anyhow!("the unsettled delivery is still owed"))?;
    assert_eq!(
        settle(&port, receipt)?,
        Err(LifecycleError::Unavailable),
        "the re-presented receipt is refused"
    );
    assert!(acknowledge(&port, &mut delivery)?.is_err(), "the retry");
    assert!(delivery.pending().is_some(), "the delivery stays owed");
    assert_eq!(settlement_rows(&hub)?, before, "nothing is applied again");
    Ok(())
}

/// How many times the synthetic COMMIT fault has fired; its sequence outlives each rollback.
fn fault_fired(hub: &Hub) -> Result<i64> {
    Ok(connect_readwrite_without_grant(hub.database.url())?
        .query_one(
            "SELECT CASE WHEN is_called THEN last_value ELSE 0 END
             FROM synthetic_lose_connection_fired",
            &[],
        )?
        .get(0))
}

/// Puts the settlement sentinels back: every message undelivered and every variable empty.
fn reset_settlement(hub: &Hub) -> Result<()> {
    connect_readwrite_without_grant(hub.database.url())?.batch_execute(
        "UPDATE inter_session_messages SET delivered_at = NULL;
         UPDATE session_variables SET variables = '{}'::jsonb;",
    )?;
    Ok(())
}

/// A4i: a refused acknowledgement keeps the delivery pending, so the payload stays owed to the
/// retry (py base.py:349-361: a raising callback stays owed). The delivery names a session the
/// hub does not hold.
#[test]
fn a_refused_acknowledgement_keeps_the_delivery_pending() -> Result<()> {
    let hub = acknowledgement_hub()?;
    let port = port(&hub, Arc::new(UnboundAdapterExecution))?;
    let mut delivery = PromptDelivery::new(
        uuid(PAYLOAD_SESSION)?,
        staged("set"),
        vec![OWN_MESSAGE.to_owned()],
    );

    assert!(acknowledge(&port, &mut delivery)?.is_err());
    assert!(delivery.pending().is_some(), "the delivery stays owed");
    assert!(delivered_at(&hub, OWN_MESSAGE)?.is_none());
    Ok(())
}

/// A4j: an acknowledgement that names another session's delivery or messages is refused and no
/// row changes; settlement is scoped to the server-owned session, its delivery and its pending
/// messages (py mark_delivered filters `to_session`, inter_session_messages.py:356-360). Cases,
/// each presented at the settlement boundary:
/// - receipt ownership: a delivery the door genuinely issued for `OTHER`, staging variables and
///   owing no message, presented unchanged except that its session is `SESSION`. The same
///   receipt then settles under `OTHER`, so only the owner explains the refusal;
/// - an unissued receipt for the node's `FOREIGN` session with `FOREIGN`'s own message. This
///   proves refusal of an unissued remote receipt only, not the machine predicate on its own;
/// - `SESSION`'s own issued delivery carrying `OTHER`'s message.
///
/// Every session's variables and every message are checked unchanged after each refusal.
#[test]
fn an_acknowledgement_naming_another_sessions_delivery_or_messages_is_refused_and_rows_are_unchanged()
-> Result<()> {
    let hub = acknowledgement_hub()?;
    let other_port = door_port(&hub, staging_other_variables_only)?;
    let other = issued(&other_port, OTHER)?
        .ok_or_else(|| anyhow!("the door issues OTHER's BeforeAgent prompt delivery"))?;
    let own_port = door_port(&hub, staging_own)?;
    let own = issued(&own_port, SESSION)?
        .ok_or_else(|| anyhow!("the door issues SESSION's BeforeAgent prompt delivery"))?;
    let other_receipt = other
        .pending()
        .ok_or_else(|| anyhow!("OTHER's delivery is pending"))?;
    let own_receipt = own
        .pending()
        .ok_or_else(|| anyhow!("SESSION's delivery is pending"))?;

    let cases = [
        (
            "OTHER's issued delivery presented under SESSION",
            &other_port,
            PromptAcknowledgement {
                session_id: uuid(SESSION)?,
                delivery_id: other_receipt.delivery_id,
                staged: other_receipt.staged.clone(),
                pending_message_ids: other_receipt.pending_message_ids.clone(),
            },
        ),
        (
            "an unissued node-session receipt with its own message",
            &own_port,
            PromptAcknowledgement {
                session_id: uuid(FOREIGN)?,
                delivery_id: Uuid::new_v4(),
                staged: staged("node"),
                pending_message_ids: vec![NODE_MESSAGE.to_owned()],
            },
        ),
        (
            "SESSION's issued delivery with OTHER's message",
            &own_port,
            PromptAcknowledgement {
                session_id: uuid(SESSION)?,
                delivery_id: own_receipt.delivery_id,
                staged: own_receipt.staged.clone(),
                pending_message_ids: vec![OTHER_MESSAGE.to_owned()],
            },
        ),
    ];
    for (case, port, receipt) in cases {
        let before = settlement_rows(&hub)?;
        assert!(settle(port, &receipt)?.is_err(), "{case}: refused");
        assert_eq!(settlement_rows(&hub)?, before, "{case}: no row changes");
    }

    // The control: OTHER's receipt, refused under SESSION above, settles under its owner.
    assert_eq!(
        settle(&other_port, other_receipt)?,
        Ok(()),
        "OTHER's receipt settles under OTHER"
    );
    assert_eq!(
        variables(&hub, OTHER)?.get("synthetic_flag"),
        Some(&json!("other"))
    );
    assert!(
        delivered_at(&hub, OWN_MESSAGE)?.is_none(),
        "SESSION's message stays pending"
    );
    Ok(())
}

/// 5255a(1), the issuing-node witness (security 23417 28adbc44; lead 3cd450aa): a receipt the
/// door genuinely issued for `SESSION`, presented by `SESSION` itself, is refused once the
/// session's machine binding no longer names the issuing hub, and no row changes. Only the
/// node predicate can explain the refusal: the receipt, its session and its messages are all
/// its own.
#[test]
fn an_issued_receipt_whose_session_left_the_issuing_node_is_refused() -> Result<()> {
    let hub = acknowledgement_hub()?;
    let port = door_port(&hub, staging_own)?;
    let delivery = issued(&port, SESSION)?
        .ok_or_else(|| anyhow!("the door issues the BeforeAgent prompt delivery"))?;
    connect_readwrite_without_grant(hub.database.url())?.batch_execute(&format!(
        "UPDATE sessions SET machine_id = '{NODE}' WHERE id = '{SESSION}';"
    ))?;
    let before = settlement_rows(&hub)?;

    let receipt = delivery
        .pending()
        .ok_or_else(|| anyhow!("an issued delivery is pending"))?;
    assert!(
        settle(&port, receipt)?.is_err(),
        "a receipt for a session off the issuing node is refused"
    );
    assert_eq!(settlement_rows(&hub)?, before, "no row changes");
    Ok(())
}

/// 5255a(2), a caller that stops waiting mid-commit (static 23418 036bd244; lead d06087d7): the
/// acknowledgement's commit is held behind `SESSION`'s variable row while the caller's deadline
/// passes, so the caller sees an error and the delivery stays owed. The commit it started still
/// completes once the row is free. A retry of the same issued receipt then answers Ok, clears the
/// delivery, and a changed-state sentinel shows no reapplication.
#[test]
fn an_acknowledgement_whose_caller_times_out_mid_commit_settles_once() -> Result<()> {
    let hub = acknowledgement_hub()?;
    let port = door_port(&hub, staging_own)?;
    let mut delivery = issued(&port, SESSION)?
        .ok_or_else(|| anyhow!("the door issues the BeforeAgent prompt delivery"))?;
    // One runtime outlives the expired wait, so work the port started can still finish.
    let shared = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;

    let mut holder = connect_readwrite_without_grant(hub.database.url())?;
    let mut hold = holder.transaction()?;
    hold.execute(
        "SELECT 1 FROM session_variables WHERE session_id = $1::text::uuid FOR UPDATE",
        &[&SESSION],
    )?;
    let waited = shared.block_on(
        port.acknowledge_prompt(&mut delivery, Instant::now() + Duration::from_millis(300)),
    );
    assert!(waited.is_err(), "the caller's wait expires mid-commit");
    assert!(delivery.pending().is_some(), "the delivery stays owed");
    hold.rollback()?;

    // Join the row-lock queue behind the acknowledgement transaction.
    let mut settled = holder.transaction()?;
    settled.batch_execute("SET LOCAL lock_timeout = '10s'")?;
    settled.execute(
        "SELECT 1 FROM session_variables WHERE session_id = $1::text::uuid FOR UPDATE",
        &[&SESSION],
    )?;
    settled.rollback()?;
    assert_eq!(
        variables(&hub, SESSION)?.get("synthetic_flag"),
        Some(&json!("own")),
        "the commit the caller stopped waiting for completes"
    );
    reset_settlement(&hub)?;
    let before = settlement_rows(&hub)?;

    assert_eq!(
        shared.block_on(port.acknowledge_prompt(&mut delivery, soon())),
        Ok(()),
        "the retry of the same receipt"
    );
    assert!(
        delivery.pending().is_none(),
        "the retry clears the delivery"
    );
    assert_eq!(settlement_rows(&hub)?, before, "no reapplication");
    Ok(())
}
