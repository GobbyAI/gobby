//! Rows for the prompt lane through the production lanes context (RED-A): the help-prompt rule
//! bypass body (H24) and the exported agent instructions (A15-A17). Door rows join in RED-B.
//!
//! Rule-16 exemption (operator, scope named): the literals `/gobby` and `$gobby` in the
//! help-prompt check. Every other name here is synthetic.

use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use gobby_agents::attention::AttentionStore;
use gobby_agents::messaging::wake::LiveWakeDispatcher;
use gobby_core::domain_error::DomainError;
use gobby_core::family::{ConfigEpoch, config_channel};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::hook_execution::lanes::{LaneHandles, Lanes};
use gobby_daemon::hook_handlers::composer::provider_recovery::RecoveryJobs;
use gobby_daemon::lifecycle::stop::control::StopControl;
use gobby_daemon::lifecycle::worker_ops::WorkerOps;
use gobby_daemon::mcp::registry_hook::NativeToolsSlot;
use gobby_daemon::websocket::broker::{BroadcastBroker, BroadcastBrokerPublisher};
use gobby_ingress::sessions::coordinator::SessionCoordinator;
use gobby_sessions::StatusWorker;
use gobby_sessions::activity_pulse::ActivityPulse;
use gobby_sessions::hook_rows::HookRows;
use gobby_sessions::model::SessionRow;
use gobby_sessions::mutate::StatusSink;
use gobby_sessions::ports::DefinitionCapabilities;
use gobby_sessions::variables::{VariableScope, VariableWrite, set_variable};
use gobby_workflows::engine::driver::{DriverInput, PassProject, RuleDriver};
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::event::{HookDecision, HookEvent, HookEventType, HookResponse, SessionSource};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::hook_execution::{EXTERNAL, HUB, Hub, PROJECT, Recorder, Released, SESSION, deny, uuid};

const EFFECTS: &str = "_gobby_staged_effects";

fn handles(hub: &Hub) -> Result<LaneHandles> {
    let (_publisher, config) = config_channel(ConfigEpoch::unpublished());
    Ok(LaneHandles {
        pool: Arc::clone(&hub.pool),
        home: hub.home.clone(),
        user_home: hub.home.clone(),
        hub: uuid(HUB)?,
        config,
        publisher: Arc::new(BroadcastBrokerPublisher::new(BroadcastBroker::default())),
        worker_ops: Arc::new(WorkerOps::new(tokio::sync::watch::channel(None).1)),
        activity: Arc::new(ActivityPulse::default()),
        transcripts: Arc::new(hub.transcripts.clone()),
        tools: Arc::new(NativeToolsSlot::default()),
        status: Arc::new(StatusWorker(Arc::new(|_, _| {}))),
        wake: Arc::new(LiveWakeDispatcher::default()),
        recovery: Arc::new(RecoveryJobs::new()),
        stop: StopControl::new().0,
        drain: None,
        coordinator: Arc::new(SessionCoordinator::default()),
        hold_open_interactions: None,
        broker: BroadcastBroker::default(),
        attention: Arc::new(AttentionStore::new(
            Arc::clone(&hub.pool),
            || (chrono::Utc::now(), Instant::now()),
            |_frame| Box::pin(async {}),
        )),
    })
}

/// A hub with one Claude session holding `variables`, after `turns` prior turns.
fn fixture(variables: Value, turns: i32) -> Result<Hub> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    admin.execute(
        "UPDATE sessions SET turn_count = $1 WHERE id = $2::text::uuid",
        &[&turns, &SESSION],
    )?;
    admin.execute(
        "INSERT INTO session_variables (session_id, variables)
         VALUES ($1::text::uuid, $2::text::jsonb)",
        &[&SESSION, &variables.to_string()],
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
    Ok(hub)
}

fn variables(hub: &Hub) -> Result<Map<String, Value>> {
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    let row = admin.query_one(
        "SELECT variables::text FROM session_variables WHERE session_id = $1::text::uuid",
        &[&SESSION],
    )?;
    Ok(serde_json::from_str(&row.get::<_, String>(0))?)
}

async fn session(hub: &Hub) -> Result<SessionRow> {
    let status: StatusSink = Arc::new(|_| {});
    HookRows::new(&hub.pool, &status, None, uuid(HUB)?)
        .get(uuid(SESSION)?)
        .await
        .map_err(|err| anyhow::anyhow!("{err:?}"))?
        .context("fixture session unavailable")
}

fn event(kind: HookEventType, source: SessionSource, data: Value) -> HookEvent {
    HookEvent {
        event_type: kind,
        session_id: EXTERNAL.to_owned(),
        source,
        timestamp: time::OffsetDateTime::UNIX_EPOCH,
        data: match data {
            Value::Object(data) => data,
            _ => Map::new(),
        },
        machine_id: Some(HUB.to_owned()),
        cwd: None,
        user_id: None,
        project_id: Some(PROJECT.to_owned()),
        task_id: None,
        workflow_id: None,
        metadata: Map::new(),
        lifecycle: Default::default(),
    }
}

fn prompt(source: SessionSource, text: &str) -> HookEvent {
    event(HookEventType::BeforeAgent, source, json!({"prompt": text}))
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?)
}

/// Asks the production prompt lane whether `event` skips the rule pass for the fixture session.
fn bypass(hub: &Hub, event: &HookEvent, bound: bool) -> Result<bool> {
    let lanes = Lanes::build(handles(hub)?, None);
    runtime()?.block_on(async {
        let session = if bound {
            Some(session(hub).await?)
        } else {
            None
        };
        Ok(lanes.rule_bypass().bypass(event, session.as_ref()).await)
    })
}

// H24, Python RuleEvaluator._defer_help_housekeeping (rule_evaluator.py:205-232): a bare or
// explicit help prompt skips the rule pass. Before the first work turn's injection it records
// the prompt and keeps that injection pending.
#[test]
fn a_help_prompt_skips_the_rule_pass_and_keeps_first_turn_injection_pending() -> Result<()> {
    let hub = fixture(json!({"fixture": "kept"}), 0)?;
    assert!(bypass(
        &hub,
        &prompt(SessionSource::Claude, "/gobby help"),
        true
    )?);
    assert_eq!(
        Value::Object(variables(&hub)?),
        json!({
            "fixture": "kept",
            "_current_user_prompt": "/gobby help",
            "_agent_context_rehydrate_pending": true,
            "_help_deferred_activation": true
        })
    );
    Ok(())
}

// H24: after injection only the prompt is recorded.
#[test]
fn a_help_prompt_after_injection_records_only_the_prompt() -> Result<()> {
    let hub = fixture(json!({"_agent_context_injected": true}), 2)?;
    assert!(bypass(
        &hub,
        &prompt(SessionSource::Claude, "  $GOBBY  "),
        true
    )?);
    assert_eq!(
        Value::Object(variables(&hub)?),
        json!({"_agent_context_injected": true, "_current_user_prompt": "  $GOBBY  "})
    );
    Ok(())
}

// H24 prefix parity with gobby_help_prefix (capability_routing.py:36-41): `[/$]gobby`, an
// optional `help`, any case and surrounding whitespace. A work request or a non-string prompt
// runs the rule pass and writes nothing.
#[test]
fn only_bare_and_explicit_help_prompts_skip_the_rule_pass() -> Result<()> {
    let hub = fixture(json!({"_agent_context_injected": true}), 2)?;
    for text in ["/gobby", "/GOBBY Help", "$gobby\thelp\n", " /gobby   help "] {
        assert!(
            bypass(&hub, &prompt(SessionSource::Claude, text), true)?,
            "{text:?}"
        );
    }
    let hub = fixture(json!({"_agent_context_injected": true}), 2)?;
    for text in [
        "/gobby deploy",
        "/gobby help me",
        "gobby help",
        "/gobbyhelp",
        "please /gobby",
    ] {
        assert!(
            !bypass(&hub, &prompt(SessionSource::Claude, text), true)?,
            "{text:?}"
        );
    }
    let numeric = event(
        HookEventType::BeforeAgent,
        SessionSource::Claude,
        json!({"prompt": 7}),
    );
    assert!(!bypass(&hub, &numeric, true)?);
    assert_eq!(
        Value::Object(variables(&hub)?),
        json!({"_agent_context_injected": true})
    );
    Ok(())
}

// H24: with no bound session the help prompt still skips the pass and writes nothing.
#[test]
fn an_unbound_help_prompt_skips_the_rule_pass_without_writes() -> Result<()> {
    let hub = fixture(json!({}), 0)?;
    assert!(bypass(
        &hub,
        &prompt(SessionSource::Claude, "/gobby"),
        false
    )?);
    assert_eq!(Value::Object(variables(&hub)?), json!({}));
    Ok(())
}

// H24: the Stop and AfterAgent that end a help turn skip the rule pass, read from the stored
// prompt. A work turn's Stop, an unbound Stop and other hooks run it.
#[test]
fn the_end_of_a_help_turn_skips_the_rule_pass() -> Result<()> {
    let hub = fixture(json!({"_current_user_prompt": "/gobby help"}), 1)?;
    for kind in [HookEventType::Stop, HookEventType::AfterAgent] {
        let end = event(kind, SessionSource::Claude, json!({}));
        assert!(bypass(&hub, &end, true)?, "{kind:?}");
        assert!(!bypass(&hub, &end, false)?, "unbound {kind:?}");
    }
    let tool = event(
        HookEventType::BeforeTool,
        SessionSource::Claude,
        json!({"prompt": "/gobby help"}),
    );
    assert!(!bypass(&hub, &tool, true)?);

    let hub = fixture(json!({"_current_user_prompt": "fix the synthetic bug"}), 1)?;
    let stop = event(HookEventType::Stop, SessionSource::Claude, json!({}));
    assert!(!bypass(&hub, &stop, true)?);
    Ok(())
}

// H24: the prompt the bypass itself records is the one that ends the help turn.
#[test]
fn a_recorded_help_prompt_skips_the_end_of_its_turn() -> Result<()> {
    let hub = fixture(json!({"_agent_context_injected": true}), 2)?;
    let stop = event(HookEventType::Stop, SessionSource::Claude, json!({}));
    assert!(!bypass(&hub, &stop, true)?);
    assert!(bypass(
        &hub,
        &prompt(SessionSource::Claude, "/gobby help"),
        true
    )?);
    assert!(bypass(&hub, &stop, true)?);
    Ok(())
}

struct NoCapabilities;

impl DefinitionCapabilities for NoCapabilities {
    fn holds<'a>(&'a self, _: Uuid, _: &'a str) -> BoxFut<'a, Result<bool, DomainError>> {
        Box::pin(async { Ok(false) })
    }
}

// A session may not replace its own work prompt, so the end of that turn runs the rule pass.
#[test]
fn a_refused_prompt_write_leaves_the_turn_end_to_the_rules() -> Result<()> {
    let stored = json!({"_current_user_prompt": "fix the synthetic bug"});
    let hub = fixture(stored.clone(), 2)?;
    let write = |name: &'static str| -> Result<Value> {
        let session = uuid(SESSION)?;
        runtime()?
            .block_on(set_variable(
                &hub.pool,
                &NoCapabilities,
                Some(session),
                VariableWrite {
                    name,
                    value: json!("/gobby help"),
                    target: session,
                    scope: VariableScope::Session,
                },
            ))
            .map_err(|error| anyhow::anyhow!("{error:?}"))
    };
    let answer = write("_current_user_prompt")?;
    let stop = event(HookEventType::Stop, SessionSource::Claude, json!({}));
    assert_eq!(
        (
            &answer["success"],
            bypass(&hub, &stop, true)?,
            Value::Object(variables(&hub)?)
        ),
        (&json!(false), false, stored)
    );
    // The caller may write other variables, so the refusal came from the name.
    assert_eq!(write("synthetic_flag")?["success"], true);
    Ok(())
}

// H24 fails closed: when the bound session's variables cannot be read, the end of a help turn
// runs the rule pass and nothing is written.
#[test]
fn an_unreadable_help_turn_runs_the_rule_pass_without_writes() -> Result<()> {
    let hub = fixture(json!({"_current_user_prompt": "/gobby help"}), 1)?;
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    admin.batch_execute("ALTER TABLE session_variables RENAME TO session_variables_hidden")?;
    for kind in [HookEventType::Stop, HookEventType::AfterAgent] {
        let end = event(kind, SessionSource::Claude, json!({}));
        assert!(!bypass(&hub, &end, true)?, "{kind:?}");
    }
    admin.batch_execute("ALTER TABLE session_variables_hidden RENAME TO session_variables")?;
    assert_eq!(
        Value::Object(variables(&hub)?),
        json!({"_current_user_prompt": "/gobby help"})
    );
    Ok(())
}

/// The decision of a help prompt through the door's rule driver over a pass that denies, and
/// whether that pass ran.
fn help_decision(hub: &Hub, session_id: Option<Uuid>) -> Result<(HookDecision, bool)> {
    let lanes = Lanes::build(handles(hub)?, None);
    let status: StatusSink = Arc::new(|_| {});
    let rows = HookRows::new(&hub.pool, &status, None, uuid(HUB)?);
    let inner = Recorder::new(deny);
    let driver = lanes.rule_driver(&*inner, &rows, None);
    let mut event = prompt(SessionSource::Claude, "/gobby help");
    let mut admission = Released(Arc::new(AtomicUsize::new(0)));
    let outcome = runtime()?
        .block_on(driver.evaluate(DriverInput {
            event: &mut event,
            supports_model_context: false,
            session_id,
            session_binding: None,
            project: PassProject::Project(uuid(PROJECT)?),
            checkout_origin: EpochScope::Local,
            tool_classes: &ToolClassPolicy::default(),
            deadline: Instant::now() + Duration::from_secs(30),
            admission: &mut admission,
            ownership: None,
            session_queries: None,
        }))
        .map_err(|error| anyhow::anyhow!("the driver failed: {error:?}"))?;
    Ok((outcome.response.decision, inner.seen().is_some()))
}

// H24 at the door: a help prompt without a session skips the rule pass.
#[test]
fn a_sessionless_help_prompt_skips_the_rule_pass_at_the_door() -> Result<()> {
    let hub = fixture(json!({}), 0)?;
    assert_eq!(help_decision(&hub, None)?, (HookDecision::Allow, false));
    Ok(())
}

// H24 fails closed at the door: a bound session whose row is gone is no sessionless hook.
#[test]
fn a_help_prompt_whose_bound_session_is_gone_runs_the_rule_pass() -> Result<()> {
    let hub = fixture(json!({}), 0)?;
    let gone = uuid("4a5f0000-0000-4000-8000-0000000000ff")?;
    assert_eq!(help_decision(&hub, Some(gone))?, (HookDecision::Deny, true));
    Ok(())
}

// H24 fails closed at the door: neither is a bound session whose row cannot be read.
#[test]
fn a_help_prompt_whose_bound_session_is_unreadable_runs_the_rule_pass() -> Result<()> {
    let hub = fixture(json!({}), 0)?;
    connect_readwrite_without_grant(hub.database.url())?
        .batch_execute("ALTER TABLE sessions RENAME TO sessions_hidden")?;
    assert_eq!(
        help_decision(&hub, Some(uuid(SESSION)?))?,
        (HookDecision::Deny, true)
    );
    Ok(())
}

/// Injects the production lanes' exported agent instructions into a fresh response.
fn inject(hub: &Hub) -> Result<HookResponse> {
    let lanes = Lanes::build(handles(hub)?, None);
    let instructions = lanes.agent_instructions();
    runtime()?.block_on(async {
        let session = session(hub).await?;
        let event = prompt(SessionSource::Claude, "work");
        let mut response = HookResponse::default();
        instructions
            .inject(&event, &session, &mut response)
            .await
            .map_err(|err| anyhow::anyhow!("{err:?}"))?;
        Ok(response)
    })
}

// A15/A16 at the port: the lanes export the production agent instructions. A spawned session's
// first delivery gets its role preamble and stages the injection receipt.
#[test]
fn the_exported_instructions_give_a_spawned_session_its_preamble() -> Result<()> {
    let initial = json!({"is_spawned_agent": true, "_agent_type": "fixture-agent"});
    let hub = fixture(initial.clone(), 0)?;
    let response = inject(&hub)?;
    assert_eq!(response.context.as_deref(), Some("Synthetic role preamble"));
    assert_eq!(response.context_contributors()[0].0, "agent_prompt");
    assert_eq!(
        response.metadata.get(EFFECTS),
        Some(&json!({
            "session_id": SESSION,
            "session_variables": {
                "_agent_context_injected": true,
                "_agent_identity_reinject": false,
                "_agent_context_rehydrate_pending": false
            }
        }))
    );
    assert_eq!(Value::Object(variables(&hub)?), initial);
    Ok(())
}

// A17 at the port: a session with prior activity gets no preamble and is marked injected.
#[test]
fn the_exported_instructions_mark_a_resumed_session_injected() -> Result<()> {
    let hub = fixture(
        json!({"is_spawned_agent": true, "_agent_type": "fixture-agent"}),
        3,
    )?;
    let response = inject(&hub)?;
    assert!(response.context.is_none());
    assert!(!response.metadata.contains_key(EFFECTS));
    assert_eq!(
        variables(&hub)?.get("_agent_context_injected"),
        Some(&json!(true))
    );
    Ok(())
}
