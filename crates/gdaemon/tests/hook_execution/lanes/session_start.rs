//! Rows for the session-start lane: a start a help prompt deferred runs on the delivery's own
//! door (#26898). Python runs it from the prompt's own hook (hook_manager.py:490-497,
//! session_materialize.py:131-185): its rules and blocking webhooks spend the prompt's one
//! blocking budget, and what its pass stages rides the prompt's one receipt. Every row runs a
//! Claude prompt for a stored session whose start is deferred, on the isolated test hub.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use gobby_core::admission::{PeerClaimant, ProcessStart, VerifiedSocketPeer};
use gobby_core::capability_signing_key::ensure_capability_signing_key;
use gobby_core::family::ConfigEpoch;
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::process_identity::table::process_facts;
use gobby_core::route_family::BoxFut;
use gobby_core::write_fence::WriteFence;
use gobby_daemon::front_door::hook_execution::HookExecution;
use gobby_daemon::front_door::hook_execution::lanes::{HookBroadcast, LaneOverrides, WebhookPorts};
use gobby_ingress::adapter_execution::{
    AdapterExecution, AdapterExecutionError, AdapterOutcome, AdmittedDelivery,
};
use gobby_ingress::encodes_denial;
use gobby_ingress::pipeline::DispatchError;
use gobby_ingress::pipeline::ordering::Webhooks;
use gobby_ingress::receipt_store::HubReceiptPreparation;
use gobby_ingress::sessions::lookup::BoundSession;
use gobby_sessions::model::SessionRow;
use gobby_workflows::engine::driver::{
    BlockingBudget, DriverError, DriverInput, DriverOutcome, OutcomeSnapshot, RuleDriver,
};
use gobby_workflows::engine::receipt_effects::StagedEffects;
use gobby_workflows::event::{HookDecision, HookEvent, HookEventType, HookResponse};
use serde_json::{Value, json};

use super::compaction::door::installed_pass;
use crate::hook_execution::{
    Delivery, ENVELOPE, EXTERNAL, HUB, Hub, LIVE, OWNER, PROJECT, Parts, Prepared, Receipts,
    SESSION, binding, claude_render_for, decided, hub_tool_call, no_receipt, prepared, run,
};
use crate::hooks_ingress::{
    Home, PEER, delivery as http_delivery, live_post, observe, scripted_door,
};

pub(crate) mod admission;
mod unfinished;

const DEFERRED: &str = "_help_deferred_activation";
/// The prompt's own deadline: far enough that the blocking budget of 20 seconds, extended
/// by `EXTENSION`, ends first (gworkflows engine/driver.rs:138).
const HOOK: Duration = Duration::from_secs(60);
/// What the startup pass gives back to the budget, and the deadline the timeout row runs to.
const EXTENSION: Duration = Duration::from_secs(5);
const START_BLOCK: &str = "blocked by a synthetic startup rule";
const SAFETY: &str =
    "Workflow evaluation failed; blocking tool call for safety: DefinitionsUnavailable";

/// What a rule pass was given.
#[derive(Clone, Debug, PartialEq)]
struct Call {
    event: HookEventType,
    /// The address of the blocking budget the pass shares, if it was given one.
    budget: Option<usize>,
    /// The budget's end for the pass's deadline, read before the pass ran.
    instant: Option<Instant>,
    /// Whether the pass could read the session helpers.
    queries: bool,
}

/// What the synthetic start's pass does before it answers.
#[derive(Clone, Copy)]
enum OnStart {
    Answers,
    /// Gives `EXTENSION` back to the budget, as a wait for the session's turn does.
    Extends,
    /// Runs until the budget's end, then times out.
    Expires,
}

type Answer = fn(HookEventType) -> Result<DriverOutcome, DriverError>;

/// The bound rule pass: it records each call and answers by event type.
struct Passes {
    calls: Mutex<Vec<Call>>,
    answer: Answer,
    start: OnStart,
}

impl Passes {
    fn new(answer: Answer, start: OnStart) -> Arc<Self> {
        Arc::new(Self {
            calls: Mutex::new(Vec::new()),
            answer,
            start,
        })
    }

    fn calls(&self) -> Vec<Call> {
        self.calls
            .lock()
            .map(|calls| calls.clone())
            .unwrap_or_default()
    }

    fn events(&self) -> Vec<HookEventType> {
        self.calls().into_iter().map(|call| call.event).collect()
    }
}

impl RuleDriver for Passes {
    fn evaluate<'a>(
        &'a self,
        input: DriverInput<'a>,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        self.evaluate_within(input, None)
    }

    fn evaluate_within<'a>(
        &'a self,
        input: DriverInput<'a>,
        budget: Option<&'a BlockingBudget>,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        let event = input.event.event_type;
        let deadline = input.deadline;
        if let Ok(mut calls) = self.calls.lock() {
            calls.push(Call {
                event,
                budget: budget.map(|budget| std::ptr::from_ref(budget).addr()),
                instant: budget.map(|budget| budget.instant(deadline)),
                queries: input.session_queries.is_some(),
            });
        }
        Box::pin(async move {
            if event == HookEventType::SessionStart {
                match self.start {
                    OnStart::Answers => {}
                    OnStart::Extends => {
                        if let Some(budget) = budget {
                            budget.extend(EXTENSION);
                        }
                    }
                    OnStart::Expires => {
                        let end = budget.map_or(deadline, |budget| budget.instant(deadline));
                        tokio::time::sleep_until(end.into()).await;
                        return Err(DriverError::DeadlineExceeded);
                    }
                }
            }
            (self.answer)(event)
        })
    }

    fn outcome_snapshot(&self) -> OutcomeSnapshot {
        OutcomeSnapshot::new()
    }
}

fn marker(key: &str) -> StagedEffects {
    StagedEffects {
        session_variables: Some(json!({ key: 1 })),
        ..StagedEffects::default()
    }
}

/// An allow that stages `startup_marker` for the synthetic start and `activity_marker` for
/// any other hook.
fn marking(event: HookEventType) -> Result<DriverOutcome, DriverError> {
    let key = if event == HookEventType::SessionStart {
        "startup_marker"
    } else {
        "activity_marker"
    };
    Ok(DriverOutcome {
        staged_effects: marker(key),
        ..decided(HookResponse::default())
    })
}

/// The synthetic start blocks with `START_BLOCK` after staging `startup_marker`.
fn blocking_start(event: HookEventType) -> Result<DriverOutcome, DriverError> {
    if event != HookEventType::SessionStart {
        return marking(event);
    }
    Ok(DriverOutcome {
        staged_effects: marker("startup_marker"),
        ..decided(HookResponse {
            decision: HookDecision::Block,
            reason: Some(START_BLOCK.to_owned()),
            ..HookResponse::default()
        })
    })
}

/// The synthetic start's pass fails, and not by timing out.
fn failing_start(event: HookEventType) -> Result<DriverOutcome, DriverError> {
    if event == HookEventType::SessionStart {
        return Err(DriverError::DefinitionsUnavailable);
    }
    marking(event)
}

fn failing(_event: HookEventType) -> Result<DriverOutcome, DriverError> {
    Err(DriverError::DefinitionsUnavailable)
}

/// The webhook lane: each blocking call's event and deadline are recorded, and nothing is
/// sent or broadcast.
#[derive(Clone, Default)]
struct Hooks(Arc<Mutex<Vec<(HookEventType, Instant)>>>);

impl Hooks {
    fn blocking_deadline(&self, event: HookEventType) -> Option<Instant> {
        let calls = self.0.lock().ok()?;
        calls
            .iter()
            .find(|(called, _)| *called == event)
            .map(|(_, deadline)| *deadline)
    }
}

impl Webhooks for Hooks {
    fn blocking<'a>(
        &'a self,
        event: &'a HookEvent,
        deadline: Instant,
    ) -> BoxFut<'a, Result<Option<HookResponse>, DispatchError>> {
        if let Ok(mut calls) = self.0.lock() {
            calls.push((event.event_type, deadline));
        }
        Box::pin(async { Ok(None) })
    }

    fn dispatch<'a>(
        &'a self,
        _event: &'a HookEvent,
        _response: &'a HookResponse,
    ) -> BoxFut<'a, Result<(), DispatchError>> {
        Box::pin(async { Ok(()) })
    }

    fn close(&self, _timeout: Duration) -> BoxFut<'_, Result<(), DispatchError>> {
        Box::pin(async { Ok(()) })
    }
}

impl HookBroadcast for Hooks {
    fn broadcast<'a>(
        &'a self,
        _scope: &'a EpochScope,
        _admission: Option<(&'a BoundSession, &'a SessionRow)>,
        _event: &'a HookEvent,
        _exported: &'a HookResponse,
    ) -> BoxFut<'a, ()> {
        Box::pin(async {})
    }
}

impl LaneOverrides for Hooks {
    fn webhooks(&self) -> Option<WebhookPorts> {
        Some(WebhookPorts {
            broadcast: Arc::new(self.clone()),
            webhooks: Arc::new(self.clone()),
        })
    }
}

type Outcome = Result<AdapterOutcome, AdapterExecutionError>;

/// A hub holding the Claude session `SESSION`, whose start a help prompt deferred.
struct Door {
    hub: Hub,
    hooks: Hooks,
}

impl Door {
    fn new() -> Result<Self> {
        let hub = Hub::new(Some(HUB))?;
        hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
        hub.variables(SESSION, &json!({ DEFERRED: true }))?;
        Ok(Self {
            hub,
            hooks: Hooks::default(),
        })
    }

    /// The door's answer to `delivery`, over the bound pass `passes` and the receipt store
    /// `receipts`.
    fn deliver(
        &self,
        passes: &Arc<Passes>,
        receipts: &Arc<Receipts>,
        delivery: &Delivery,
    ) -> Result<Outcome> {
        let parts = Parts {
            receipts: Some(receipts.clone()),
            lanes: Some(Arc::new(self.hooks.clone())),
            ..Parts::with(passes)
        };
        run(&binding(&self.hub, parts), delivery)
    }

    /// The session's stored deferral flag.
    fn deferred(&self) -> Result<Value> {
        let mut admin = connect_readwrite_without_grant(self.hub.database.url())?;
        let row = admin.query_one(
            "SELECT (variables -> $2)::text FROM session_variables
             WHERE session_id = $1::text::uuid",
            &[&SESSION, &DEFERRED],
        )?;
        let flag: Option<String> = row.get(0);
        Ok(serde_json::from_str(
            &flag.context("the session stores no deferral flag")?,
        )?)
    }
}

/// The session's next prompt, not a help prompt, admitted with `deadline`.
fn prompt(hub: &Hub, deadline: Instant) -> Delivery {
    let input = json!({
        "session_id": EXTERNAL,
        "cwd": hub.project_dir,
        "machine_id": HUB,
        "hook_event_name": "UserPromptSubmit",
        "prompt": "hello",
    });
    Delivery::claude("user-prompt-submit", EpochScope::Local, input)
        .header(SESSION)
        .envelope(ENVELOPE)
        .deadline(deadline)
}

/// Whether the door answered and refused nothing: a refused prompt carries a top-level block.
fn answered(outcome: &Outcome) -> bool {
    matches!(outcome, Ok(answer) if answer.response.get("decision").is_none())
}

/// The session variables each prepared receipt stages.
fn staged_variables(receipts: &[Prepared]) -> Vec<Value> {
    receipts
        .iter()
        .map(|receipt| receipt.staged_effects["session_variables"].clone())
        .collect()
}

/// Condition 1 (session_materialize.py:131-147): the deferred start's rules and its blocking
/// webhooks spend the prompt's one budget. Its pass runs through the door's driver with the
/// session helpers, and the time it gives back is the prompt's too.
#[test]
fn a_deferred_start_spends_the_deliverys_one_budget() -> Result<()> {
    let door = Door::new()?;
    let passes = Passes::new(marking, OnStart::Extends);
    let delivery = prompt(&door.hub, Instant::now() + HOOK);
    let outcome = door.deliver(&passes, &Receipts::new(prepared), &delivery)?;

    let calls = passes.calls();
    assert_eq!(
        passes.events(),
        [HookEventType::SessionStart, HookEventType::BeforeAgent],
        "the deferred start's pass runs ahead of the prompt's own"
    );
    let (start, activity) = (&calls[0], &calls[1]);
    assert!(
        start.budget.is_some() && start.budget == activity.budget,
        "both passes spend one budget: {calls:?}"
    );
    assert!(start.queries, "the startup pass reads the session helpers");
    let (Some(started), Some(acted)) = (start.instant, activity.instant) else {
        anyhow::bail!("a pass read no budget: {calls:?}");
    };
    assert_eq!(
        acted.duration_since(started),
        EXTENSION,
        "the time the startup pass gave back is the prompt's"
    );
    assert_eq!(
        door.hooks.blocking_deadline(HookEventType::SessionStart),
        Some(acted),
        "the start's blocking webhooks stop where the shared budget ends"
    );
    assert!(answered(&outcome), "{outcome:?}");
    Ok(())
}

/// Condition 2 (session_materialize.py:131-185, hooks.py:281-300): what the deferred start's
/// pass stages lands once in the prompt's one receipt, with the prompt's own effects, and the
/// start is no longer deferred.
#[test]
fn a_deferred_starts_staged_effects_land_in_the_deliverys_one_receipt() -> Result<()> {
    let door = Door::new()?;
    let passes = Passes::new(marking, OnStart::Answers);
    let receipts = Receipts::new(prepared);
    let delivery = prompt(&door.hub, Instant::now() + HOOK);
    let outcome = door.deliver(&passes, &receipts, &delivery)?;

    assert!(answered(&outcome), "answered, not refused: {outcome:?}");
    let seen = receipts.seen();
    assert_eq!(
        seen.iter()
            .map(|receipt| (receipt.session_id.as_str(), receipt.envelope_id.as_str()))
            .collect::<Vec<_>>(),
        [(SESSION, ENVELOPE)],
        "the prompt prepares one receipt"
    );
    assert_eq!(
        staged_variables(&seen),
        [json!({"startup_marker": 1, "activity_marker": 1})],
        "the receipt carries the start's effects once, with the prompt's own"
    );
    assert_eq!(
        door.deferred()?,
        json!(false),
        "the start is no longer deferred"
    );
    Ok(())
}

/// session_materialize.py:131-145: a blocked deferred start answers the prompt with its block,
/// still records what its pass staged, runs no activity pass, and stays deferred: Python
/// returns before the clear at :185.
#[test]
fn a_blocked_deferred_start_still_records_what_it_staged() -> Result<()> {
    let door = Door::new()?;
    let passes = Passes::new(blocking_start, OnStart::Answers);
    let receipts = Receipts::new(prepared);
    let delivery = prompt(&door.hub, Instant::now() + HOOK);
    let outcome = door.deliver(&passes, &receipts, &delivery)?;

    let answer = outcome.as_ref().ok().map(|answer| {
        (
            answer.response.get("decision"),
            answer.response.get("reason"),
        )
    });
    assert_eq!(
        answer,
        Some((Some(&json!("block")), Some(&json!(START_BLOCK)))),
        "the prompt is answered with the start's block: {outcome:?}"
    );
    assert_eq!(
        staged_variables(&receipts.seen()),
        [json!({"startup_marker": 1})],
        "the one receipt carries what the blocked start staged, and no activity effect"
    );
    assert_eq!(
        passes.events(),
        [HookEventType::SessionStart],
        "no activity pass runs"
    );
    assert_eq!(door.deferred()?, json!(true), "the start stays deferred");
    Ok(())
}

/// rule_evaluator.py:185-203: a startup pass that fails, and not by timing out, decides
/// nothing; the prompt's own pass runs and nothing of the failed pass reaches the receipt.
/// A tool call's failed pass still blocks for safety (rule_evaluator.py:191-199), deferred
/// start or not; the plain case is seam/rule_driver.rs
/// `a_failed_rule_pass_is_never_an_allow_for_a_tool_call`.
#[test]
fn a_failing_deferred_start_rule_does_not_refuse_the_delivery() -> Result<()> {
    let door = Door::new()?;
    let passes = Passes::new(failing_start, OnStart::Answers);
    let receipts = Receipts::new(prepared);
    let delivery = prompt(&door.hub, Instant::now() + HOOK);
    let outcome = door.deliver(&passes, &receipts, &delivery)?;

    assert_eq!(
        passes.events().first(),
        Some(&HookEventType::SessionStart),
        "the deferred start was attempted"
    );
    assert!(answered(&outcome), "not refused: {outcome:?}");
    assert_eq!(
        passes.events(),
        [HookEventType::SessionStart, HookEventType::BeforeAgent],
        "the prompt's own pass ran"
    );
    assert_eq!(
        staged_variables(&receipts.seen()),
        [json!({"activity_marker": 1})],
        "the receipt carries only the prompt's own effects"
    );
    assert_eq!(
        door.deferred()?,
        json!(false),
        "the start past its failed pass is no longer deferred (session_materialize.py:185)"
    );

    door.hub.variables(SESSION, &json!({ DEFERRED: true }))?;
    let tool_passes = Passes::new(failing, OnStart::Answers);
    let tool = Delivery::claude(
        "pre-tool-use",
        EpochScope::Local,
        hub_tool_call(&door.hub.project_dir),
    )
    .header(SESSION)
    .envelope(ENVELOPE);
    let outcome = door.deliver(&tool_passes, &Receipts::new(no_receipt), &tool)?;
    let output = outcome
        .as_ref()
        .ok()
        .and_then(|answer| answer.response.get("hookSpecificOutput"));
    assert_eq!(
        output.map(|output| (
            output.get("permissionDecision"),
            output.get("permissionDecisionReason")
        )),
        Some((Some(&json!("deny")), Some(&json!(SAFETY)))),
        "a failed tool pass blocks for safety: {outcome:?}"
    );
    assert_eq!(
        tool_passes.events(),
        [HookEventType::BeforeTool],
        "a tool call runs no deferred start"
    );
    Ok(())
}

/// hook_manager.py:490-497: a deferred start whose pass runs out its deadline is a handler
/// error, not a refusal. The prompt is allowed with the reason "Handler error: ..." and its
/// own pass is skipped (rule_evaluator.py:185-189 re-raises the timeout; gingress
/// sessions/activation.rs:97-104). Claude renders no reason on an allowed prompt, so the
/// answer is compared with Claude's rendering of that response.
#[test]
fn a_deferred_start_rule_timeout_answers_a_handler_error() -> Result<()> {
    let door = Door::new()?;
    let passes = Passes::new(marking, OnStart::Expires);
    let receipts = Receipts::new(prepared);
    let deadline = Instant::now() + EXTENSION;
    let outcome = door.deliver(&passes, &receipts, &prompt(&door.hub, deadline))?;

    assert_eq!(
        passes.events().first(),
        Some(&HookEventType::SessionStart),
        "the deferred start was attempted"
    );
    assert!(
        Instant::now() >= deadline,
        "the startup pass ran to its deadline"
    );
    assert!(answered(&outcome), "not refused: {outcome:?}");
    let mut response = outcome
        .map_err(|error| anyhow::anyhow!("refused: {error:?}"))?
        .response;
    response.remove("_gobby_delivery_receipt");
    assert_eq!(
        response,
        claude_render_for(
            "user-prompt-submit",
            HookResponse {
                reason: Some("Handler error: DeadlineExceeded".to_owned()),
                ..HookResponse::default()
            }
        ),
        "the prompt is allowed as a handler error"
    );
    assert_eq!(
        passes.events(),
        [HookEventType::SessionStart],
        "the prompt's own pass is skipped"
    );
    assert!(
        staged_variables(&receipts.seen())
            .iter()
            .all(|variables| variables.get("startup_marker").is_none()),
        "no receipt carries a startup effect"
    );
    Ok(())
}

/// A machine other than the hub.
const FOREIGN: &str = "c3d4e5f6-0718-4293-a4b5-c6d7e8f90a1c";

/// The session's next prompt as `prompt`, with `header` in place of the session header.
fn prompt_with(hub: &Hub, header: Option<&str>) -> Delivery {
    let input = json!({
        "session_id": EXTERNAL,
        "cwd": hub.project_dir,
        "machine_id": HUB,
        "hook_event_name": "UserPromptSubmit",
        "prompt": "hello",
    });
    let delivery = Delivery::claude("user-prompt-submit", EpochScope::Local, input)
        .envelope(ENVELOPE)
        .deadline(Instant::now() + HOOK);
    match header {
        Some(header) => delivery.header(header),
        None => delivery,
    }
}

/// Whether any prepared receipt carries a startup effect.
fn carries_startup(receipts: &Receipts) -> bool {
    staged_variables(&receipts.seen())
        .iter()
        .any(|variables| variables.get("startup_marker").is_some())
}

/// P2 (a): a session the door refuses for the delivery starts nothing and writes nothing, whether
/// a help prompt deferred its start or the delivery just materialized it. This is stricter than
/// Python, which starts any session its lookup materialized (hook_manager.py:487-489), and the
/// same refusal the door's live pass applies (settle_session).
#[test]
fn a_session_the_door_refuses_starts_nothing() -> Result<()> {
    let door = Door::new()?;
    let passes = Passes::new(marking, OnStart::Answers);
    let receipts = Receipts::new(prepared);
    let delivery = prompt_with(&door.hub, Some("not-a-session-uuid"));
    let outcome = door.deliver(&passes, &receipts, &delivery)?;
    assert!(outcome.is_ok(), "{outcome:?}");
    assert!(
        !passes.events().contains(&HookEventType::SessionStart),
        "no deferred start runs: {:?}",
        passes.events()
    );
    assert!(
        !carries_startup(&receipts),
        "no receipt carries a startup effect"
    );
    assert_eq!(door.deferred()?, json!(true), "the start stays deferred");

    let fresh = Hub::new(Some(HUB))?;
    let passes = Passes::new(marking, OnStart::Answers);
    let receipts = Receipts::new(prepared);
    let tool = Delivery::claude(
        "pre-tool-use",
        EpochScope::Local,
        hub_tool_call(&fresh.project_dir),
    )
    .header("not-a-session-uuid")
    .envelope(ENVELOPE);
    let parts = Parts {
        receipts: Some(receipts.clone()),
        ..Parts::with(&passes)
    };
    let outcome = run(&binding(&fresh, parts), &tool)?;
    assert_eq!(outcome.as_ref().map(|outcome| outcome.evaluated), Ok(false));
    assert_eq!(
        passes.events(),
        [HookEventType::BeforeTool],
        "a just-materialized session the door refuses gets no start"
    );
    assert!(
        !carries_startup(&receipts),
        "no receipt carries a startup effect"
    );
    Ok(())
}

/// P2 (b): with no bound row and no header, a local delivery adopts the hub's own row, and its
/// deferred start runs and settles in the delivery's one receipt.
#[test]
fn an_adoptable_hub_session_starts_and_settles_in_the_receipt() -> Result<()> {
    let door = Door::new()?;
    let passes = Passes::new(marking, OnStart::Answers);
    let receipts = Receipts::new(prepared);
    let outcome = door.deliver(&passes, &receipts, &prompt_with(&door.hub, None))?;
    assert!(answered(&outcome), "{outcome:?}");
    assert_eq!(
        passes.events(),
        [HookEventType::SessionStart, HookEventType::BeforeAgent]
    );
    let seen = receipts.seen();
    assert_eq!(
        seen.iter()
            .map(|receipt| receipt.session_id.as_str())
            .collect::<Vec<_>>(),
        [SESSION],
        "one receipt, for the adopted session"
    );
    assert_eq!(
        staged_variables(&seen),
        [json!({"startup_marker": 1, "activity_marker": 1})]
    );
    assert_eq!(door.deferred()?, json!(false));
    Ok(())
}

#[test]
fn deferred_start_binds_the_local_definition_once_at_the_door() -> Result<()> {
    let door = Door::new()?;
    let mut admin = connect_readwrite_without_grant(door.hub.database.url())?;
    admin.batch_execute(
        r#"INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
           VALUES ('fixture-deferred-start', 1, 'fixture');
           INSERT INTO agent_definitions (id, name, enabled, definition_json, source)
           VALUES (gen_random_uuid(), 'fixture-deferred', true,
             '{"prompts":{"agent":"Synthetic agent."},"workflows":{"rule_selectors":{}}}', 'custom');
           INSERT INTO config_store (key, value) VALUES ('default_agent', '"fixture-deferred"')"#,
    )?;
    door.hub
        .pool
        .rebind_fence(WriteFence::new("fixture-deferred-start", 1));
    let passes = Passes::new(marking, OnStart::Answers);
    let receipts = Receipts::new(prepared);
    let mut binding_version = None;
    for _ in 0..2 {
        let outcome = door.deliver(&passes, &receipts, &prompt_with(&door.hub, None))?;
        assert!(answered(&outcome), "{outcome:?}");
        let binding = admin.query_one(
            "SELECT d.name, b.session_project_id::text, b.xmin::text
             FROM session_agent_definition_bindings b JOIN agent_definitions d ON d.id = b.definition_id
             WHERE b.session_id = $1::text::uuid",
            &[&SESSION],
        )?;
        assert_eq!(binding.get::<_, String>(0), "fixture-deferred");
        assert_eq!(binding.get::<_, String>(1), PROJECT);
        let version = binding.get::<_, String>(2);
        if let Some(first) = &binding_version {
            assert_eq!(&version, first, "replay rewrote the definition binding");
        }
        binding_version = Some(version);
    }
    assert_eq!(
        passes.events(),
        [
            HookEventType::SessionStart,
            HookEventType::BeforeAgent,
            HookEventType::BeforeAgent
        ]
    );
    Ok(())
}

/// P2 (e): a row of another machine is never adopted for a start, even when the header names it
/// (hook_execution.rs `a_foreign_machine_session_row_is_not_the_pass_session` pins the live pass).
#[test]
fn a_foreign_machine_session_is_not_started() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    connect_readwrite_without_grant(hub.database.url())?.execute(
        "INSERT INTO machines (id, owner_user_id) VALUES ($1::text::uuid, $2::text::uuid)",
        &[&FOREIGN, &OWNER],
    )?;
    hub.session(SESSION, EXTERNAL, FOREIGN, "claude", PROJECT)?;
    hub.variables(SESSION, &json!({ DEFERRED: true }))?;
    let door = Door {
        hub,
        hooks: Hooks::default(),
    };
    let passes = Passes::new(marking, OnStart::Answers);
    let receipts = Receipts::new(prepared);
    let delivery = prompt(&door.hub, Instant::now() + HOOK);
    let outcome = door.deliver(&passes, &receipts, &delivery)?;
    assert!(outcome.is_ok(), "{outcome:?}");
    assert!(
        !passes.events().contains(&HookEventType::SessionStart),
        "no deferred start runs: {:?}",
        passes.events()
    );
    assert!(
        !carries_startup(&receipts),
        "no receipt carries a startup effect"
    );
    assert_eq!(door.deferred()?, json!(true), "the start stays deferred");
    Ok(())
}

// HOOK-3 seam (iii), #27011: the verdict session and the receipt session of a live tool
// decision whose deferred start ends the delivery. Python settles the receipt on the session
// (hook_manager.py:484-486) and returns the start's answer before it marks the delivery
// evaluated (:488-506, :759-760), so a non-denial answer retries as `no_verdict` and settles no
// claim (hooks.py:594-603); a denial is final (:618-619). A tool decision reaches the deferred
// start only through a session registered on that delivery (session_lookup.py:771,
// preparation.rs registration): help deferral fires for prompts only.

/// A Claude thread no stored session names, so the tool call registers one.
const FRESH: &str = "d4e5f607-1829-4a3b-8c4d-5e6f708192a3";
/// The hook process a claimed delivery's socket peer reports.
const HOOK_PID: u32 = 918_273_645;

/// A door over a hub that stores no session for `FRESH`.
fn fresh_door() -> Result<Door> {
    Ok(Door {
        hub: Hub::new(Some(HUB))?,
        hooks: Hooks::default(),
    })
}

/// A live tool decision for `FRESH`, sent with no session header, answered within `deadline`.
fn fresh_tool(hub: &Hub, deadline: Instant) -> Delivery {
    let mut input = hub_tool_call(&hub.project_dir);
    input["session_id"] = json!(FRESH);
    input["source_event_id"] = json!(format!("live-{LIVE}"));
    Delivery::claude("pre-tool-use", EpochScope::Local, input)
        .live(LIVE)
        .deadline(deadline)
}

/// This test's own process as the CLI that started `FRESH`: its startup pin, the context its
/// hook reports, the hub's API key and the socket peer the kernel proved, and a signing key, so a
/// settled claim mints its credential (session_claim.rs:74-84, cli_claim.rs:240-242).
fn claimed(hub: &Hub, delivery: Delivery) -> Result<Delivery> {
    let pid = std::process::id();
    let born = process_facts(pid)
        .ok_or_else(|| anyhow!("process {pid} is unreadable"))?
        .birth
        .created_at;
    connect_readwrite_without_grant(hub.database.url())?.execute(
        "INSERT INTO session_startup_marks (machine_id, source, external_id, cli_pid, cli_create_time)
         VALUES ($1::text::uuid, 'claude', $2, $3, $4)",
        &[&HUB, &FRESH, &i32::try_from(pid)?, &born],
    )?;
    ensure_capability_signing_key(&hub.home)?;
    let start = ProcessStart::from_unix_micros((born * 1_000_000.0).round() as i64);
    let mut delivery = delivery.hub_key().peer(Some(VerifiedSocketPeer::new(
        HOOK_PID,
        start,
        Some(PeerClaimant::Cli {
            parent_pid: pid,
            cli_pid: pid,
            start,
        }),
    )));
    delivery.input["terminal_context"] = json!({"parent_pid": pid, "parent_create_time": born});
    Ok(delivery)
}

/// The session the delivery registered for `FRESH`.
fn registered(hub: &Hub) -> Result<String> {
    let row = connect_readwrite_without_grant(hub.database.url())?.query_one(
        "SELECT id::text FROM sessions WHERE external_id = $1",
        &[&FRESH],
    )?;
    Ok(row.get(0))
}

/// Each receipt's session and the delivery it names.
fn receipt_names(receipts: &Receipts) -> Vec<(String, String)> {
    receipts
        .seen()
        .into_iter()
        .map(|receipt| (receipt.session_id, receipt.envelope_id))
        .collect()
}

/// A live tool decision whose start runs out of budget is refused without a receipt. Its budget
/// starts here, so the caller's setup takes nothing from it.
fn refused_by_its_start(door: &Door, delivery: Delivery) -> Result<Delivery> {
    let passes = Passes::new(marking, OnStart::Expires);
    let receipts = Receipts::new(prepared);
    let delivery = delivery.deadline(Instant::now() + EXTENSION);
    let outcome = door.deliver(&passes, &receipts, &delivery)?;
    assert_eq!(
        passes.events(),
        [HookEventType::SessionStart],
        "a real start ran and ended the delivery; no tool pass ran: {:?}",
        outcome.as_ref().map(|answer| answer.evaluated)
    );
    assert!(
        matches!(outcome, Err(AdapterExecutionError::Unavailable { .. })),
        "{outcome:?}"
    );
    assert_eq!(receipt_names(&receipts), []);
    Ok(delivery)
}

/// The tool call's answer without its receipt.
fn bare(outcome: &Outcome) -> Option<serde_json::Map<String, Value>> {
    outcome.as_ref().ok().map(|answer| {
        let mut response = answer.response.clone();
        response.remove("_gobby_delivery_receipt");
        response
    })
}

/// Runs `delivery` behind an HTTP request: mail is shown only while the request's admission is
/// open.
struct Posted {
    door: HookExecution,
    delivery: Delivery,
    /// Whether the last answer was the pass's own verdict.
    evaluated: Mutex<bool>,
}

impl AdapterExecution for Posted {
    fn execute(&self, _: AdmittedDelivery) -> BoxFut<'_, Outcome> {
        Box::pin(async move {
            let answer = self.door.execute(self.delivery.admitted()).await;
            *self.evaluated.lock().expect("the last answer") =
                answer.as_ref().is_ok_and(|answer| answer.evaluated);
            answer
        })
    }
}

/// Posts `delivery` over the hub's own receipt store. Whether its pass was the verdict, and the
/// answer's status and body.
fn posted(door: &Door, passes: &Arc<Passes>, delivery: Delivery) -> Result<(bool, String)> {
    let parts = Parts {
        receipts: Some(Arc::new(HubReceiptPreparation::new(
            Arc::clone(&door.hub.pool),
            Arc::new(chrono::Utc::now),
        ))),
        lanes: Some(Arc::new(door.hooks.clone())),
        ..Parts::with(passes)
    };
    let adapter = Arc::new(Posted {
        door: binding(&door.hub, parts),
        delivery,
        evaluated: Mutex::new(false),
    });
    let home = Home::new(Some(HUB));
    let front = scripted_door(&home.path, Arc::clone(&adapter), json!({}));
    let body = http_delivery(
        "claude",
        "pre-tool-use",
        hub_tool_call(&door.hub.project_dir),
    );
    let peer: SocketAddr = PEER.parse()?;
    let answer = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            observe(
                front
                    .handle(live_post(LIVE, &body, SESSION), peer, false)
                    .await,
            )
            .await
        });
    let evaluated = *adapter.evaluated.lock().expect("the last answer");
    Ok((evaluated, answer.to_string()))
}

/// Row 1. A start that runs out of time under a live tool decision refuses the tool. The session
/// it registered stays, and the next call settles its one receipt there. It shows the mail only
/// to the CLI that owns the session.
///
/// Documented difference: Python answers an allow with a receipt (hook_manager.py:484-506). The
/// next calls run while the first call may still run its start, so they leave it alone.
#[test]
fn deferred_start_gives_no_verdict_and_keeps_the_receipt_session() -> Result<()> {
    const MAIL: &str = "synthetic mail after a refused start";
    let door = fresh_door()?;
    let owned = claimed(&door.hub, fresh_tool(&door.hub, Instant::now() + EXTENSION))?;
    let owned = refused_by_its_start(&door, owned)?;
    let session = registered(&door.hub)?;

    door.hub
        .session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let mut admin = connect_readwrite_without_grant(door.hub.database.url())?;
    // Registration records the owner of a known CLI only, and this test process is none.
    admin.execute(
        "UPDATE sessions SET terminal_context = $2::text::jsonb WHERE id = $1::text::uuid",
        &[&session, &owned.input["terminal_context"].to_string()],
    )?;
    admin.execute(
        "INSERT INTO inter_session_messages (id, from_session, to_session, content, priority,
             sent_at, message_type)
         VALUES (gen_random_uuid(), $1::text::uuid, $2::text::uuid, $3, 'normal', now(),
             'message')",
        &[&SESSION, &session, &MAIL],
    )?;

    // The first call's budget ends only the blocking reserve ahead of its deadline, too little time
    // for the calls below. An hour more keeps the start with the first call.
    let left: f64 = admin
        .query_one(
            "SELECT extract(epoch FROM (variables ->> '_session_start_unfinished')::timestamptz
                 - clock_timestamp())::float8
             FROM session_variables WHERE session_id = $1::text::uuid",
            &[&session],
        )?
        .get(0);
    let read = Instant::now();
    let later = (chrono::Utc::now() + Duration::from_secs(3600)).to_rfc3339();
    admin.execute(
        "UPDATE session_variables
         SET variables = jsonb_set(variables, '{_session_start_unfinished}', to_jsonb($2::text))
         WHERE session_id = $1::text::uuid",
        &[&session, &later],
    )?;

    // A caller that proves nothing is served, and the mail stays owed.
    let passes = Passes::new(marking, OnStart::Answers);
    let unproven = fresh_tool(&door.hub, Instant::now() + HOOK);
    let (evaluated, text) = posted(&door, &passes, unproven)?;
    eprintln!(
        "seconds left of the first call's own deadline: {left:.3} before the next call, {:.3} after",
        left - read.elapsed().as_secs_f64()
    );
    assert!(evaluated, "the unproven call got no verdict: {text}");
    assert!(
        !text.contains(MAIL),
        "an unproven caller saw the mail: {text}"
    );
    let owed: bool = admin
        .query_one(
            "SELECT delivered_at IS NULL FROM inter_session_messages",
            &[],
        )?
        .get(0);
    assert!(owed, "the mail counts as delivered");

    // The CLI repeats its call.
    let (evaluated, text) = posted(&door, &passes, owned.deadline(Instant::now() + HOOK))?;
    assert!(evaluated, "the next call's own pass is the verdict: {text}");
    assert!(text.contains(MAIL), "the mail was not shown: {text}");
    assert_eq!(
        passes.events(),
        [HookEventType::BeforeTool, HookEventType::BeforeTool]
    );
    let stored = admin
        .query(
            "SELECT session_id::text, original_envelope_id::text FROM hook_receipt_effects",
            &[],
        )?
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect::<Vec<(String, String)>>();
    assert_eq!(
        stored,
        [(session, format!("live-{LIVE}"))],
        "one receipt, on the kept session, under the live id"
    );

    // The session never started, and a stored rule still decides on its tools.
    let rule = json!({
        "event": "before_tool",
        "effects": [{"type": "block", "reason": START_BLOCK}],
    });
    connect_readwrite_without_grant(door.hub.database.url())?.execute(
        "INSERT INTO rule_definitions (id, name, priority, definition_json, enabled, tags)
         VALUES (gen_random_uuid(), 'synthetic-after-start', 10, $1::text::jsonb, true,
                 '[\"default\"]'::jsonb)",
        &[&rule.to_string()],
    )?;
    let config = ConfigEpoch {
        revision: 1,
        active_values: Arc::default(),
    };
    let parts = Parts {
        receipts: Some(Receipts::new(prepared)),
        lanes: Some(Arc::new(door.hooks.clone())),
        ..Parts::with(&installed_pass(&door.hub, config)?)
    };
    let blocked = fresh_tool(&door.hub, Instant::now() + HOOK);
    let outcome = run(&binding(&door.hub, parts), &blocked)?;
    let answer = outcome.map_err(|error| anyhow!("the rule did not decide: {error:?}"))?;
    assert!(answer.evaluated);
    let text = json!(answer.response).to_string();
    assert!(text.contains(START_BLOCK), "{text}");
    assert!(encodes_denial(&answer.response), "{text}");
    Ok(())
}

/// Row 2 (control, PASS in RED). A start that does not end the delivery leaves the tool call's
/// own pass to run, and that pass is the verdict.
#[test]
fn a_live_pass_after_a_start_that_did_not_end_the_delivery_is_a_verdict() -> Result<()> {
    let door = fresh_door()?;
    let passes = Passes::new(marking, OnStart::Answers);
    let receipts = Receipts::new(prepared);
    let delivery = fresh_tool(&door.hub, Instant::now() + HOOK);
    let outcome = door.deliver(&passes, &receipts, &delivery)?;

    assert_eq!(
        passes.events(),
        [HookEventType::SessionStart, HookEventType::BeforeTool]
    );
    assert!(answered(&outcome), "{outcome:?}");
    let session = registered(&door.hub)?;
    assert_eq!(
        receipt_names(&receipts),
        [(session, format!("live-{LIVE}"))]
    );
    assert_eq!(
        outcome.as_ref().ok().map(|answer| answer.evaluated),
        Some(true)
    );
    Ok(())
}

/// Row 3 (RED on the adapter's `evaluated` only). A start that denies a live tool decision ends
/// it without a verdict; the denial is final on the wire all the same, which
/// hooks_ingress.rs `live_decision_answers_only_an_evaluated_verdict` guards, so it settles its
/// claim (hooks.py:618-619; session_claim.rs `settles` through `encodes_denial`).
#[test]
fn a_denying_deferred_start_is_final_without_a_verdict() -> Result<()> {
    let door = fresh_door()?;
    let passes = Passes::new(blocking_start, OnStart::Answers);
    let receipts = Receipts::new(prepared);
    let delivery = claimed(&door.hub, fresh_tool(&door.hub, Instant::now() + HOOK))?;
    let outcome = door.deliver(&passes, &receipts, &delivery)?;

    assert_eq!(passes.events(), [HookEventType::SessionStart]);
    assert_eq!(
        bare(&outcome),
        Some(claude_render_for(
            "pre-tool-use",
            HookResponse {
                decision: HookDecision::Block,
                reason: Some(START_BLOCK.to_owned()),
                ..HookResponse::default()
            }
        )),
        "{outcome:?}"
    );
    let session = registered(&door.hub)?;
    assert_eq!(
        receipt_names(&receipts),
        [(session, format!("live-{LIVE}"))]
    );
    assert_eq!(
        staged_variables(&receipts.seen()),
        [json!({"startup_marker": 1})],
        "the receipt carries what the start staged"
    );
    assert!(
        outcome
            .as_ref()
            .is_ok_and(|answer| answer.credential.is_some()),
        "the final denial settles its claim"
    );
    assert_eq!(
        outcome.as_ref().ok().map(|answer| answer.evaluated),
        Some(false)
    );
    Ok(())
}

/// Row 4 control (PASS in RED). The claim setup mints: a claimed tool call whose own pass ran
/// settles and carries its credential.
#[test]
fn a_claimed_tool_verdict_mints_its_credential() -> Result<()> {
    let door = fresh_door()?;
    let passes = Passes::new(marking, OnStart::Answers);
    let receipts = Receipts::new(prepared);
    let delivery = claimed(&door.hub, fresh_tool(&door.hub, Instant::now() + HOOK))?;
    let outcome = door.deliver(&passes, &receipts, &delivery)?;

    assert_eq!(
        passes.events(),
        [HookEventType::SessionStart, HookEventType::BeforeTool]
    );
    assert!(answered(&outcome), "{outcome:?}");
    assert_eq!(
        outcome.as_ref().ok().map(|answer| answer.evaluated),
        Some(true)
    );
    assert!(
        outcome
            .as_ref()
            .is_ok_and(|answer| answer.credential.is_some()),
        "a settled claim mints"
    );
    Ok(())
}

/// Row 4. A start that ends a claimed live tool decision refuses the tool, so the answer carries
/// no credential and its claim settles nothing. The session stays.
#[test]
fn a_start_ended_tool_decision_settles_no_claim() -> Result<()> {
    let door = fresh_door()?;
    let delivery = claimed(&door.hub, fresh_tool(&door.hub, Instant::now() + EXTENSION))?;
    refused_by_its_start(&door, delivery)?;
    registered(&door.hub)?;
    Ok(())
}
