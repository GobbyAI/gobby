//! Rows for the prompt lane through the production lanes context (RED-A): the help-prompt rule
//! bypass body (H24) and the exported agent instructions (A15-A17). RED-B adds the door rows:
//! each delivery runs through the production hook door with the production lanes. GREEN-B adds
//! the lane's installed catalog read and its agent prompt and skill hint accessors; its hint row
//! stores a synthetic template under the hint prompt's name, `agent/skill-hint`.
//!
//! Rule-16 exemption (operator, scope named): the literals `/gobby` and `$gobby` in the
//! help-prompt check, and the router skill's name with its relative path `catalog.json`, the
//! help catalog the prompt lane reads from the installed skills registry. Every other name here
//! is synthetic.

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
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::hook_execution::lanes::{LaneHandles, Lanes, installed_catalog};
use gobby_daemon::hook_handlers::composer::provider_recovery::RecoveryJobs;
use gobby_daemon::lifecycle::stop::control::StopControl;
use gobby_daemon::lifecycle::worker_ops::WorkerOps;
use gobby_daemon::mcp::registry_hook::NativeToolsSlot;
use gobby_daemon::websocket::broker::{BroadcastBroker, BroadcastBrokerPublisher};
use gobby_ingress::handlers::skill_interceptor::prompt::help_unavailable;
use gobby_ingress::seams::HandlerError;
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

use crate::hook_execution::{
    Built, DENY_REASON, Delivery, EXTERNAL, HUB, Hub, PROJECT, Parts, Recorder, Released, Reply,
    SESSION, allow, binding, codex_port, deny, run, uuid,
};

const EFFECTS: &str = "_gobby_staged_effects";

fn handles(hub: &Hub) -> Result<LaneHandles> {
    let (_publisher, config) = config_channel(ConfigEpoch::unpublished());
    Ok(LaneHandles {
        comms_mirror_read: None,
        attached_speech: None,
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
    seeded("claude", variables, turns)
}

/// A hub with one `source` session holding `variables`, after `turns` prior turns, and the
/// synthetic agent definition.
fn seeded(source: &str, variables: Value, turns: i32) -> Result<Hub> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, source, PROJECT)?;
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
            task_queries: None,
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

// RED-B: door rows. Each delivery runs through the production hook door with the production
// lanes; a recording rule pass stands in for a synthetic session rule.

/// The router skill's name (rule-16 exemption).
const ROUTER: &str = "gobby";
const TASK: &str = "4a5f0000-0000-4000-8000-000000000006";
const CATALOG: &str = r#"{"version": 1, "capabilities": [{"name": "fixture-index", "description": "Index rows. Second sentence.", "when": "When indexing", "overview": "references/fixture/overview.md", "topics": []}]}"#;
const HELP_HEAD: &str = "Display this help immediately and finish. Make zero tool calls.\n\n";
const CAPABILITIES_SLASH: &str =
    "# Gobby\n\nCapabilities:\n\n- `/gobby fixture-index` — Index rows.\n\n";
const CAPABILITIES_DOLLAR: &str =
    "# Gobby\n\nCapabilities:\n\n- `$gobby fixture-index` — Index rows.\n\n";

/// Installs a global skill and answers its id.
fn skill(hub: &Hub, name: &str, description: &str, metadata: &Value) -> Result<Uuid> {
    let id = Uuid::new_v4();
    connect_readwrite_without_grant(hub.database.url())?.execute(
        "INSERT INTO skills (id, name, description, content, source_type, enabled, metadata)
         VALUES ($1, $2, $3, 'fixture body', 'local', TRUE, $4::text::jsonb)",
        &[&id, &name, &description, &metadata.to_string()],
    )?;
    Ok(id)
}

/// Installs the router skill as bundled sync records it, with the synthetic help catalog, and
/// one listed skill.
fn help_skills(hub: &Hub) -> Result<()> {
    let router = skill(hub, ROUTER, "Router fixture.", &json!({}))?;
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    admin.execute(
        "UPDATE skills SET source_type = 'filesystem', source_path = $2 WHERE id = $1",
        &[&router, &router_path()],
    )?;
    admin.execute(
        "INSERT INTO skill_files (id, skill_id, path, file_type, content, content_hash, size_bytes)
         VALUES (gen_random_uuid(), $1, 'catalog.json', 'resource', $2,
                 encode(sha256(convert_to($2, 'UTF8')), 'hex'), octet_length($2))",
        &[&router, &CATALOG],
    )?;
    skill(hub, "fixture-alpha", "Alpha skill.", &json!({}))?;
    Ok(())
}

/// One door answer, and whether the recording rule pass saw the delivery.
struct Answer {
    response: Map<String, Value>,
    seen: bool,
}

impl Answer {
    fn context(&self) -> &str {
        self.response
            .get("hookSpecificOutput")
            .and_then(|output| output.get("additionalContext"))
            .and_then(Value::as_str)
            .unwrap_or_default()
    }

    fn denied(&self) -> bool {
        Value::Object(self.response.clone())
            .to_string()
            .contains(DENY_REASON)
    }
}

/// Delivers one bound `source` hook to the production door, its rule pass answering `reply`.
fn deliver(
    hub: &Hub,
    reply: Reply,
    source: &'static str,
    hook_type: &'static str,
    event_name: &str,
    fields: Value,
) -> Result<Answer> {
    let pass = Recorder::new(reply);
    let mut input = json!({
        "session_id": EXTERNAL,
        "cwd": hub.project_dir,
        "machine_id": HUB,
        "hook_event_name": event_name,
    });
    if let (Some(input), Value::Object(fields)) = (input.as_object_mut(), fields) {
        input.extend(fields);
    }
    let delivery = Delivery::claude(hook_type, EpochScope::Local, input)
        .source(source)
        .header(SESSION);
    let parts = Parts {
        codex: Some(codex_port(&Built::default())),
        ..Parts::with(&pass)
    };
    let outcome = run(&binding(hub, parts), &delivery)?
        .map_err(|error| anyhow::anyhow!("door refused: {error:?}"))?;
    Ok(Answer {
        response: outcome.response,
        seen: pass.seen().is_some(),
    })
}

fn claude_prompt(hub: &Hub, reply: Reply, text: &str) -> Result<Answer> {
    deliver(
        hub,
        reply,
        "claude",
        "user-prompt-submit",
        "UserPromptSubmit",
        json!({"prompt": text}),
    )
}

// H24 pin 1 and A11 at the door: a help prompt skips a blocking session rule, answers the help
// as Claude context with the `/gobby` prefix, and records the prompt.
#[test]
fn a_help_prompt_at_the_door_skips_the_rule_pass_and_answers_help() -> Result<()> {
    let hub = seeded("claude", json!({"_agent_context_injected": true}), 2)?;
    help_skills(&hub)?;
    let answer = claude_prompt(&hub, deny, "/gobby help")?;
    assert!(!answer.seen, "the rule pass ran on a help prompt");
    assert!(!answer.denied(), "{:?}", answer.response);
    assert!(
        answer
            .context()
            .contains(&format!("{HELP_HEAD}{CAPABILITIES_SLASH}")),
        "{:?}",
        answer.response
    );
    assert!(
        answer
            .context()
            .contains("- `/gobby fixture-alpha` — Alpha skill."),
        "{:?}",
        answer.response
    );
    assert_eq!(
        variables(&hub)?.get("_current_user_prompt"),
        Some(&json!("/gobby help"))
    );
    Ok(())
}

// H24 pin 1 control at the door: a work prompt runs the same blocking rule.
#[test]
fn a_work_prompt_at_the_door_runs_the_rule_pass() -> Result<()> {
    let hub = seeded("claude", json!({"_agent_context_injected": true}), 2)?;
    let answer = claude_prompt(&hub, deny, "fix the synthetic bug")?;
    assert!(answer.seen);
    assert!(answer.denied(), "{:?}", answer.response);
    Ok(())
}

// H24 pin 1 at the door: the Stop ending a help turn skips a blocking rule; a work turn's Stop
// runs it.
#[test]
fn the_stop_ending_a_help_turn_skips_the_rule_pass_at_the_door() -> Result<()> {
    let stop = |hub: &Hub| deliver(hub, deny, "claude", "stop", "Stop", json!({}));
    let hub = seeded(
        "claude",
        json!({"_agent_context_injected": true, "_current_user_prompt": "/gobby help"}),
        2,
    )?;
    let answer = stop(&hub)?;
    assert!(!answer.seen, "the rule pass ran on a help turn's Stop");
    assert!(!answer.denied(), "{:?}", answer.response);

    let hub = seeded(
        "claude",
        json!({"_agent_context_injected": true, "_current_user_prompt": "fix the synthetic bug"}),
        2,
    )?;
    let answer = stop(&hub)?;
    assert!(answer.seen);
    assert!(answer.denied(), "{:?}", answer.response);
    Ok(())
}

// A12 at the door: Codex help carries the `$gobby` prefix.
#[test]
fn codex_help_at_the_door_uses_the_dollar_prefix() -> Result<()> {
    let hub = seeded("codex", json!({"_agent_context_injected": true}), 2)?;
    help_skills(&hub)?;
    let answer = deliver(
        &hub,
        allow,
        "codex",
        "UserPromptSubmit",
        "UserPromptSubmit",
        json!({"prompt": "$gobby"}),
    )?;
    assert!(
        answer
            .context()
            .contains(&format!("{HELP_HEAD}{CAPABILITIES_DOLLAR}")),
        "{:?}",
        answer.response
    );
    assert!(
        answer
            .context()
            .contains("- `$gobby fixture-alpha` — Alpha skill."),
        "{:?}",
        answer.response
    );
    Ok(())
}

// A12 at the door: Grok help blocks the prompt with the help body, without its instruction line,
// as the reason.
#[test]
fn grok_help_at_the_door_blocks_with_the_help_body() -> Result<()> {
    let hub = seeded("grok", json!({"_agent_context_injected": true}), 2)?;
    help_skills(&hub)?;
    let answer = deliver(
        &hub,
        allow,
        "grok",
        "user_prompt_submit",
        "user_prompt_submit",
        json!({"prompt": "/gobby help"}),
    )?;
    assert_eq!(
        answer.response.get("decision"),
        Some(&json!("block")),
        "{:?}",
        answer.response
    );
    let reason = answer
        .response
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or_default();
    assert!(reason.starts_with(CAPABILITIES_SLASH), "{reason:?}");
    assert!(
        reason.contains("- `/gobby fixture-alpha` — Alpha skill."),
        "{reason:?}"
    );
    Ok(())
}

// A13 at the door: a skill command for an installed skill loads it; an unknown one answers the
// not-found text with its close matches.
#[test]
fn a_skill_command_at_the_door_loads_or_suggests_the_skill() -> Result<()> {
    let hub = seeded("claude", json!({"_agent_context_injected": true}), 2)?;
    help_skills(&hub)?;
    let answer = claude_prompt(&hub, allow, "/gobby fixture-alpha")?;
    assert!(
        answer.context().contains(
            "Load and fully read the skill in its own outer tool result: \
             call_tool(\"gobby-skills\", \"get_skill\", {\"name\":\"fixture-alpha\"}). \
             Then continue."
        ),
        "{:?}",
        answer.response
    );

    // Part of an installed name that no exact, `gobby-` or unique-prefix lookup resolves.
    let answer = claude_prompt(&hub, allow, "/gobby alpha")?;
    assert!(
        answer.context().contains("Skill 'alpha' not found."),
        "{:?}",
        answer.response
    );
    assert!(
        answer.context().contains("  - `/gobby fixture-alpha`\n"),
        "{:?}",
        answer.response
    );
    Ok(())
}

// A14 at the door: a plain prompt that matches an installed skill's triggers gets the hint.
#[test]
fn a_plain_prompt_at_the_door_gets_the_matching_skill_hint() -> Result<()> {
    let hub = seeded("claude", json!({"_agent_context_injected": true}), 2)?;
    skill(
        &hub,
        "fixture-quarantine",
        "Quarantine skill.",
        &json!({"gobby": {"triggers": "quarantine synthetic widgets"}}),
    )?;
    let answer = claude_prompt(&hub, allow, "quarantine synthetic widgets today")?;
    assert!(
        answer.context().contains("fixture-quarantine"),
        "{:?}",
        answer.response
    );
    Ok(())
}

// A15 at the door: a spawned session's first prompt carries its role preamble and writes nothing
// immediately. Given the flags a committed receipt leaves (seeded here; the lane row
// `the_exported_instructions_give_a_spawned_session_its_preamble` checks the staged receipt),
// the next prompt carries none.
#[test]
fn a_spawned_session_gets_its_role_preamble_once_at_the_door() -> Result<()> {
    let initial = json!({"is_spawned_agent": true, "_agent_type": "fixture-agent"});
    let hub = seeded("claude", initial, 0)?;
    let first = claude_prompt(&hub, allow, "work")?;
    assert!(
        first.context().contains("Synthetic role preamble"),
        "{:?}",
        first.response
    );
    assert_eq!(variables(&hub)?.get("_agent_context_injected"), None);

    hub.variables(
        SESSION,
        &json!({
            "is_spawned_agent": true,
            "_agent_type": "fixture-agent",
            "_agent_context_injected": true,
            "_agent_identity_reinject": false,
            "_agent_context_rehydrate_pending": false
        }),
    )?;
    let second = claude_prompt(&hub, allow, "more work")?;
    assert!(
        !second.context().contains("Synthetic role preamble"),
        "{:?}",
        second.response
    );
    Ok(())
}

fn codex_turn(hub: &Hub, reply: Reply) -> Result<Answer> {
    deliver(
        hub,
        reply,
        "codex",
        "UserPromptSubmit",
        "UserPromptSubmit",
        json!({"prompt": "work", "turn_id": "turn-1"}),
    )
}

fn codex_selected() -> Value {
    json!({
        "_agent_context_injected": true,
        "task_selection_history": [{"epoch": "2025-12-30T00:00:00+00:00", "task_id": TASK}]
    })
}

// A5 call site at the door: an admitted Codex prompt with a turn id opens the session's task
// tool turn.
#[test]
fn an_admitted_codex_prompt_at_the_door_opens_the_task_tool_turn() -> Result<()> {
    let hub = seeded("codex", codex_selected(), 2)?;
    let answer = codex_turn(&hub, allow)?;
    assert!(!answer.denied(), "{:?}", answer.response);
    let variables = variables(&hub)?;
    let turn = variables.get("task_tool_turn").and_then(Value::as_object);
    assert!(turn.is_some(), "no task_tool_turn object in {variables:?}");
    assert_eq!(
        turn.and_then(|turn| turn.get("turn_id")),
        Some(&json!("turn-1"))
    );
    assert_eq!(
        turn.and_then(|turn| turn.get("selection_count")),
        Some(&json!(1))
    );
    Ok(())
}

// A5 call site at the door: a prompt the rule pass blocks opens no task tool turn.
#[test]
fn a_blocked_codex_prompt_at_the_door_opens_no_task_tool_turn() -> Result<()> {
    let hub = seeded("codex", codex_selected(), 2)?;
    let answer = codex_turn(&hub, deny)?;
    assert!(answer.seen);
    assert!(answer.denied(), "{:?}", answer.response);
    assert_eq!(variables(&hub)?.get("task_tool_turn"), None);
    Ok(())
}

// GREEN-B: the lane's installed catalog read and its agent prompt and skill hint accessors.

/// The router skill's installed source path, as bundled sync records it.
fn router_path() -> String {
    format!("gobby/install/shared/skills/{ROUTER}/SKILL.md")
}

/// Installs global skill `name` as bundled sync records it at the router's source path.
fn router_row(hub: &Hub, name: &str) -> Result<Uuid> {
    let id = skill(hub, name, "Router fixture.", &json!({}))?;
    connect_readwrite_without_grant(hub.database.url())?.execute(
        "UPDATE skills SET source_type = 'filesystem', source_path = $2 WHERE id = $1",
        &[&id, &router_path()],
    )?;
    Ok(id)
}

/// Adds the synthetic help catalog to skill `skill`.
fn catalog_file(hub: &Hub, skill: Uuid) -> Result<()> {
    connect_readwrite_without_grant(hub.database.url())?.execute(
        "INSERT INTO skill_files (id, skill_id, path, file_type, content, content_hash, size_bytes)
         VALUES (gen_random_uuid(), $1, 'catalog.json', 'resource', $2,
                 encode(sha256(convert_to($2, 'UTF8')), 'hex'), octet_length($2))",
        &[&skill, &CATALOG],
    )?;
    Ok(())
}

fn catalog(pool: &Pool) -> Result<Option<String>> {
    Ok(runtime()?.block_on(installed_catalog(pool)))
}

// G3: the installed router's catalog file.
#[test]
fn the_installed_catalog_is_the_routers_catalog_file() -> Result<()> {
    let hub = fixture(json!({}), 0)?;
    help_skills(&hub)?;
    assert_eq!(catalog(&hub.pool)?.as_deref(), Some(CATALOG));
    Ok(())
}

// G4: no catalog without the router row, or without its catalog file.
#[test]
fn there_is_no_installed_catalog_without_the_router_or_its_file() -> Result<()> {
    let hub = fixture(json!({}), 0)?;
    assert_eq!(catalog(&hub.pool)?, None);
    router_row(&hub, ROUTER)?;
    assert_eq!(catalog(&hub.pool)?, None);
    Ok(())
}

// G5: no catalog when the registry cannot be read. The warning it logs is checked by reading
// the source only: this suite has no tracing capture.
#[test]
fn there_is_no_installed_catalog_when_the_registry_is_unreadable() -> Result<()> {
    let pool = Pool::build(
        "postgresql://gobby_test:gobby_test@127.0.0.1:1/gobby_test",
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-prompt-lane-tests".to_owned(),
            acquire_timeout: Duration::from_secs(1),
        },
    )?;
    assert_eq!(catalog(&pool)?, None);
    Ok(())
}

// G8c: two live router rows at the router's source path are ambiguous, so there is no catalog,
// whether both or only one of them has the file.
#[test]
fn there_is_no_installed_catalog_when_two_rows_hold_the_router_path() -> Result<()> {
    let mut catalogs = Vec::new();
    for both in [true, false] {
        let hub = fixture(json!({}), 0)?;
        let first = router_row(&hub, ROUTER)?;
        let second = router_row(&hub, "fixture-router-copy")?;
        catalog_file(&hub, first)?;
        if both {
            catalog_file(&hub, second)?;
        }
        catalogs.push((both, catalog(&hub.pool)?));
    }
    assert_eq!(catalogs, [(true, None), (false, None)]);
    Ok(())
}

// G6: one lanes context reads the catalog again on every agent_prompts call. Without one, help
// is the typed unavailable error and a help prompt gets the unavailable text; once it is
// installed, help renders from it.
#[test]
fn agent_prompts_read_the_installed_catalog_on_every_call() -> Result<()> {
    let hub = fixture(json!({"_agent_context_injected": true}), 2)?;
    let lanes = Lanes::build(handles(&hub)?, None);
    let (project, session) = (Some(uuid(PROJECT)?), Some(uuid(SESSION)?));
    let runtime = runtime()?;
    runtime.block_on(async {
        let prompts = lanes.agent_prompts().await;
        let help = prompts.help_text(project, session, "/gobby").await;
        assert!(
            matches!(
                &help,
                Err(HandlerError::Handler { message })
                    if message == "Gobby skill metadata is unavailable"
            ),
            "{help:?}"
        );
        let intercepted = prompts.intercept(project, session, "/gobby help").await;
        assert!(
            matches!(&intercepted, Ok(Some(text)) if *text == help_unavailable()),
            "{intercepted:?}"
        );
    });
    help_skills(&hub)?;
    runtime.block_on(async {
        let help = lanes
            .agent_prompts()
            .await
            .help_text(project, session, "/gobby")
            .await;
        assert!(
            matches!(&help, Ok(text) if text.contains(CAPABILITIES_SLASH)),
            "{help:?}"
        );
    });
    Ok(())
}

// G7: the lane's skill hints list an installed trigger skill and render its hint.
#[test]
fn skill_hints_list_an_installed_trigger_skill_and_render_its_hint() -> Result<()> {
    let hub = fixture(json!({}), 0)?;
    skill(
        &hub,
        "fixture-quarantine",
        "Quarantine skill.",
        &json!({"gobby": {"triggers": "quarantine synthetic widgets"}}),
    )?;
    connect_readwrite_without_grant(hub.database.url())?.execute(
        "INSERT INTO prompts (id, name, content, scope, enabled)
         VALUES (gen_random_uuid(), 'agent/skill-hint', 'Synthetic hint: {{ skill_name }}',
                 'global', TRUE)",
        &[],
    )?;
    let lanes = Lanes::build(handles(&hub)?, None);
    let hints = lanes.skill_hints();
    let project = Some(uuid(PROJECT)?);
    runtime()?.block_on(async {
        let installed = hints
            .installed_skills(project)
            .await
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        assert!(
            installed
                .iter()
                .any(|skill| skill.name == "fixture-quarantine"),
            "{:?}",
            installed
                .iter()
                .map(|skill| &skill.name)
                .collect::<Vec<_>>()
        );
        let hint = hints
            .render_hint(project, "fixture-quarantine")
            .await
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        assert_eq!(hint, "Synthetic hint: fixture-quarantine");
        anyhow::Ok(())
    })
}
