//! PreCompact and PostCompact through the composed native door (#27259).
//!
//! The rows of `compaction_ports` call the handler bodies. These deliver the hook itself, so
//! they fail while the door answers both events as unbound. AGY sends neither hook, and Droid
//! sends no PostCompact (gingress adapters/capabilities.rs).

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use anyhow::anyhow;
use chrono::DateTime;
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::hook_execution::HookExecution;
use gobby_daemon::front_door::hook_execution::lanes::{
    CompactionDelivery, CompactionPart, TurnComposer, WebhookPorts, WorkerHandoff,
};
use gobby_daemon::front_door::hook_runtime::observer_host::ObserverHost;
use gobby_daemon::front_door::hook_runtime::policy::{
    PolicySeams, UnboundActivation, UnboundPendingContexts, UnboundRunTermination, rule_pass,
};
use gobby_daemon::hook_handlers::compaction::{
    CompactionAttention, CompactionEffect, CompactionPorts, CompactionSummaries, CompactionTarget,
};
use gobby_ingress::pipeline::compaction::{CompactionReader, UnboundCompactionReader};
use gobby_ingress::seams::HandlerError;
use gobby_ingress::sessions::lookup::BoundSession;
use gobby_sessions::hook_rows::HookMutationScope;
use gobby_workflows::condition::{Args, HelperError, HelperFuture};
use gobby_workflows::engine::driver::{
    BlockingBudget, DriverError, DriverInput, DriverOutcome, OutcomeSnapshot, RuleDriver,
};
use gobby_workflows::engine::lifecycle::{ProxyContext, ProxyHooks, ProxyResult};
use gobby_workflows::engine::pass::{DeferredProxyHook, HelperContext, HelperHost, PassDriver};
use gobby_workflows::event::HookEvent;
use serde_json::Map;

use super::super::tool::{Blocking, webhook_block};
use super::compaction_ports::{Calls, Doubles};
use super::*;
use crate::hook_execution::{
    Built, Delivery, EXTERNAL, Logs, NODE, NODE_PROJECT, PROJECT, Parts, Recorder, Reply, SESSION,
    allow, binding, codex_port, deny, hub_tool_call, run as run_door, session_text,
};

mod chat;

/// Each CLI that sends a PreCompact, its hook name, and the trigger its own manual compact
/// reports: Droid's reads `auto` (gingress adapters/droid.rs).
const PRE: [(&str, &str, &str); 4] = [
    ("claude", "pre-compact", "manual"),
    ("codex", "PreCompact", "manual"),
    ("droid", "PreCompact", "auto"),
    ("grok", "pre_compact", "manual"),
];
/// Each CLI whose PostCompact runs at once. Claude's waits for its transcript boundary.
const POST: [(&str, &str); 2] = [("codex", "PostCompact"), ("grok", "post_compact")];
const STAMP: &str = "compact_notification_started_at";
const MODEL: &str = "synthetic-model";
const WINDOW: i32 = 200_000;
const USED: i32 = 190_000;

/// Stored usage: confidence, tokens, window and model.
type Usage = (String, Option<i32>, Option<i32>, Option<String>);

/// The production lanes behind the door, with only the turn composer and the worker handoff
/// replaced, over one session of `source`.
struct Door {
    hub: Hub,
    door: HookExecution,
    calls: Arc<Calls>,
}

impl Door {
    fn new(source: &str) -> Result<Self> {
        Self::replying(source, allow, None)
    }

    fn replying(source: &str, reply: Reply, stop: Option<StopControl>) -> Result<Self> {
        Self::adjusted(source, reply, |parts, _, _| parts.stop = stop)
    }

    /// The door over `parts` as `adjust` leaves them.
    fn adjusted(
        source: &str,
        reply: Reply,
        adjust: impl FnOnce(&mut Parts, &Hub, &Arc<Calls>),
    ) -> Result<Self> {
        let hub = Hub::new(Some(HUB))?;
        hub.session(SESSION, EXTERNAL, HUB, source, PROJECT)?;
        connect_readwrite_without_grant(hub.database.url())?.execute(
            "UPDATE sessions SET status = 'interrupted', model = $2, context_window = $3,
                    context_used_tokens = $4, context_usage_confidence = 'reported'
              WHERE id = $1::text::uuid",
            &[&SESSION, &MODEL, &WINDOW, &USED],
        )?;
        let calls = Arc::new(Calls::default());
        let built: Built = Arc::default();
        let mut parts = Parts {
            codex: Some(codex_port(&built)),
            lanes: Some(Arc::new(Doubles(Arc::clone(&calls)))),
            ..Parts::with(&Recorder::new(reply))
        };
        adjust(&mut parts, &hub, &calls);
        let door = binding(&hub, parts);
        Ok(Self { hub, door, calls })
    }

    /// Delivers one hook from the hub and requires the door to answer it.
    fn deliver(&self, source: &'static str, hook: &'static str, input: Value) -> Result<()> {
        self.answer(source, hook, input).map(drop)
    }

    /// [`Self::deliver`], with the CLI's response.
    fn answer(
        &self,
        source: &'static str,
        hook: &'static str,
        input: Value,
    ) -> Result<Map<String, Value>> {
        let delivery = Delivery::claude(hook, EpochScope::Local, input)
            .source(source)
            .header(SESSION);
        run_door(&self.door, &delivery)?
            .map(|outcome| outcome.response)
            .map_err(|error| anyhow!("{source} {hook} refused: {error:?}"))
    }

    fn compact(&self, source: &'static str, hook: &'static str, trigger: &str) -> Result<()> {
        self.deliver(source, hook, compact_input(&self.hub, hook, trigger))
    }

    /// The seat's status, composer submits and Codex compact watches.
    fn seat(&self) -> Result<(String, usize, usize)> {
        let status = connect_readwrite_without_grant(self.hub.database.url())?
            .query_one(
                "SELECT status FROM sessions WHERE id = $1::text::uuid",
                &[&SESSION],
            )?
            .get(0);
        Ok((
            status,
            self.calls.submits.load(Ordering::Relaxed),
            self.calls.watches.load(Ordering::Relaxed),
        ))
    }

    fn usage(&self) -> Result<Usage> {
        let row = connect_readwrite_without_grant(self.hub.database.url())?.query_one(
            "SELECT context_usage_confidence, context_used_tokens, context_window, model
               FROM sessions WHERE id = $1::text::uuid",
            &[&SESSION],
        )?;
        Ok((row.get(0), row.get(1), row.get(2), row.get(3)))
    }

    fn variables(&self) -> Result<Value> {
        let row = connect_readwrite_without_grant(self.hub.database.url())?.query_opt(
            "SELECT variables::text FROM session_variables WHERE session_id = $1::text::uuid",
            &[&SESSION],
        )?;
        Ok(match row {
            Some(row) => serde_json::from_str(&row.get::<_, String>(0))?,
            None => json!({}),
        })
    }

    fn boundaries(&self) -> usize {
        self.calls.boundaries.load(Ordering::Relaxed)
    }
}

fn compact_input(hub: &Hub, hook: &str, trigger: &str) -> Value {
    json!({
        "session_id": EXTERNAL,
        "cwd": hub.project_dir,
        "machine_id": HUB,
        "hook_event_name": hook,
        "trigger": trigger,
    })
}

/// The usage a compaction leaves: no figure, with the window and model kept.
fn cleared() -> Usage {
    (
        "unknown".to_owned(),
        None,
        Some(WINDOW),
        Some(MODEL.to_owned()),
    )
}

/// The usage every row starts with.
fn reported() -> Usage {
    (
        "reported".to_owned(),
        Some(USED),
        Some(WINDOW),
        Some(MODEL.to_owned()),
    )
}

/// set_handoff's delivery interrupts the turn, and the continuation prompt is refused for an
/// `interrupted` seat. `awaiting_handoff` is the one protected status it may type into
/// (continuation_retry.py:96), so each manual compact must reach it. RED: every seat stays
/// `interrupted`, with no submit and no watch.
///
/// `user` and `compact` name a manual compact too. Droid's adapter sets its trigger itself.
#[test]
fn a_manual_compact_moves_an_interrupted_seat_to_awaiting_handoff() -> Result<()> {
    let mut seats = Vec::new();
    let mut expected = Vec::new();
    let others = PRE
        .into_iter()
        .filter(|(source, ..)| *source != "droid")
        .flat_map(|(source, hook, _)| [(source, hook, "user"), (source, hook, "compact")]);
    for (source, hook, trigger) in PRE.into_iter().chain(others) {
        let door = Door::new(source)?;
        door.compact(source, hook, trigger)?;
        seats.push((source, trigger, door.seat()?));
        let watches = usize::from(source == "codex");
        let seat = ("awaiting_handoff".to_owned(), 1, watches);
        expected.push((source, trigger, seat));
    }
    assert_eq!(seats, expected);
    Ok(())
}

/// Control, passes on RED: an automatic compact typed nothing and hands nothing off. Claude's is
/// held for its boundary, and Droid reports none.
#[test]
fn an_automatic_compact_leaves_the_seat_as_it_was() -> Result<()> {
    for (source, hook) in [("codex", "PreCompact"), ("grok", "pre_compact")] {
        let door = Door::new(source)?;
        door.compact(source, hook, "auto")?;
        assert_eq!(door.seat()?, ("interrupted".to_owned(), 0, 0), "{source}");
    }
    Ok(())
}

/// Python writes no session status while the daemon stops. RED: the submit is not recorded.
#[test]
fn a_manual_compact_during_a_stop_records_its_submit_and_no_status() -> Result<()> {
    let (stop, _requests) = StopControl::new();
    let reservation = stop.begin(tokio::time::Instant::now());
    assert!(reservation.is_ok(), "the stop is reserved");
    assert!(stop.in_progress());
    let door = Door::replying("claude", allow, Some(stop))?;
    door.compact("claude", "pre-compact", "manual")?;
    assert_eq!(door.seat()?, ("interrupted".to_owned(), 1, 0));
    Ok(())
}

/// The stored figure feeds the context-pressure rules, so it must go with the context it
/// measured. RED: the old figure stays, with no boundary notice and no notification time.
#[test]
fn a_post_compact_clears_the_usage_and_reports_one_boundary() -> Result<()> {
    let mut seen = Vec::new();
    for (source, hook) in POST {
        let door = Door::new(source)?;
        door.compact(source, hook, "manual")?;
        let stamped = door.variables()?.get(STAMP).is_some();
        seen.push((source, door.usage()?, door.boundaries(), stamped));
    }
    assert_eq!(
        seen,
        POST.map(|(source, _)| (source, cleared(), 1, true))
            .to_vec()
    );
    Ok(())
}

/// The production rule pass, over the hub's installed rules.
pub(in super::super) struct Installed(Arc<dyn RuleDriver>);

pub(in super::super) fn installed_pass(hub: &Hub, config: ConfigEpoch) -> Result<Arc<Installed>> {
    let passes = rule_pass(
        Arc::clone(&hub.pool),
        uuid(HUB)?,
        PolicySeams {
            hub_paths: None,
            proxies: Arc::new(Unused),
            observer_host: ObserverHost {
                user_home: hub.home.clone(),
                archive_dir: hub.home.join("synthetic-archive"),
                transcript_permits: Arc::clone(hub.transcripts.permits()),
                config: config_channel(config).1,
                native_failures: Default::default(),
            },
            registrations: Arc::new(NativeToolsSlot::default()),
            helpers: Arc::new(Unused),
            runs: Arc::new(UnboundRunTermination::default()),
            pending_tool_contexts: Arc::new(UnboundPendingContexts),
            activation: Arc::new(UnboundActivation),
            inline_tools: NativeToolsSlot::default(),
            composer: None,
        },
    );
    Ok(Arc::new(Installed(passes.hook.driver)))
}

impl RuleDriver for Installed {
    fn evaluate<'a>(
        &'a self,
        input: DriverInput<'a>,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        self.0.evaluate(input)
    }

    fn evaluate_within<'a>(
        &'a self,
        input: DriverInput<'a>,
        budget: Option<&'a BlockingBudget>,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        self.0.evaluate_within(input, budget)
    }

    fn outcome_snapshot(&self) -> OutcomeSnapshot {
        self.0.outcome_snapshot()
    }

    fn installed_pass(&self) -> Option<Arc<PassDriver>> {
        self.0.installed_pass()
    }
}

/// The rule under test defers no proxy hook and calls no helper.
struct Unused;

impl ProxyHooks for Unused {
    fn run<'a>(
        &'a self,
        _: &'a [DeferredProxyHook],
        _: &'a Map<String, Value>,
        _: ProxyContext<'a>,
    ) -> BoxFut<'a, Result<ProxyResult, DriverError>> {
        Box::pin(async { Ok(ProxyResult::Unchanged) })
    }
}

impl HelperHost for Unused {
    fn has_function(&self, _: &str) -> bool {
        false
    }

    fn rule_now(&self) -> Result<DateTime<Utc>, HelperError> {
        Ok(Utc::now())
    }

    fn call<'a>(&'a self, _: HelperContext<'a>, _: &'a str, _: Args) -> HelperFuture<'a> {
        Box::pin(async { Err(HelperError::Seam) })
    }
}

/// A seat over the block limit is refused its tool calls by the pressure its last tool call
/// observed. Once the PostCompact has cleared the figure, the next observed call shows none and
/// the same call passes. The production rule pass runs one synthetic rule over that pressure.
/// RED: the call after the compact is refused like the one before it.
#[test]
fn the_next_observed_tool_call_after_a_post_compact_shows_no_pressure_and_no_block() -> Result<()> {
    const BAND: &str = "context_compact_mid_turn_pressure_band";
    const MESSAGE: &str = "context_compact_block_message";
    const REFUSAL: &str = "synthetic pressure refusal";
    let base = Door::new("codex")?;
    let hub = base.hub;
    let rule = json!({
        "event": "before_tool",
        "when": format!("variables.get('{BAND}') == 'block'"),
        "effects": [{"type": "block", "reason": REFUSAL}],
    });
    connect_readwrite_without_grant(hub.database.url())?.execute(
        "INSERT INTO rule_definitions (id, name, priority, definition_json, enabled, tags)
         VALUES (gen_random_uuid(), 'synthetic-pressure-block', 10, $1::text::jsonb, true,
                 '[\"default\"]'::jsonb)",
        &[&rule.to_string()],
    )?;
    let pass = installed_pass(&hub, ConfigEpoch::unpublished())?;
    let built: Built = Arc::default();
    let parts = Parts {
        codex: Some(codex_port(&built)),
        lanes: Some(Arc::new(Doubles(Arc::clone(&base.calls)))),
        ..Parts::with(&pass)
    };
    let seat = Door {
        door: binding(&hub, parts),
        hub,
        calls: base.calls,
    };
    let refused = |id: &str| -> Result<bool> {
        let mut call = hub_tool_call(&seat.hub.project_dir);
        call["tool_use_id"] = json!(id);
        let answer = seat.answer("codex", "PreToolUse", call)?;
        Ok(json!(answer).to_string().contains(REFUSAL))
    };
    let observed = |id: &str| -> Result<(Value, bool)> {
        let mut call = hub_tool_call(&seat.hub.project_dir);
        call["hook_event_name"] = json!("PostToolUse");
        call["tool_use_id"] = json!(id);
        call["tool_response"] = json!("synthetic output");
        seat.deliver("codex", "PostToolUse", call)?;
        let variables = seat.variables()?;
        let figure = variables[MESSAGE]
            .as_str()
            .is_some_and(|text| !text.is_empty());
        Ok((variables[BAND].clone(), figure))
    };

    assert_eq!(observed("synthetic-1")?, (json!("block"), true));
    assert!(
        refused("synthetic-2")?,
        "control: the seat is over its limit"
    );

    seat.compact("codex", "PostCompact", "manual")?;
    assert_eq!(seat.usage()?, cleared());
    assert_eq!(observed("synthetic-3")?, (json!("none"), false));
    assert!(!refused("synthetic-4")?, "the figure went with its context");
    Ok(())
}

/// Claude's PostCompact waits for the parent transcript's boundary and runs with the session's
/// next hook. RED: that hook leaves the old figure.
#[test]
fn a_claude_post_compact_clears_the_usage_once_its_boundary_is_written() -> Result<()> {
    let door = Door::new("claude")?;
    let folder = door.hub.home.join(".claude/projects/synthetic-project");
    std::fs::create_dir_all(&folder)?;
    let transcript = folder.join(format!("{EXTERNAL}.jsonl"));
    std::fs::write(&transcript, "")?;
    door.hub.transcript(SESSION, &transcript)?;

    let mut post = compact_input(&door.hub, "PostCompact", "manual");
    post["transcript_path"] = json!(transcript);
    door.deliver("claude", "post-compact", post)?;
    assert_eq!(
        (door.usage()?, door.boundaries()),
        (reported(), 0),
        "the PostCompact waits for its boundary"
    );

    std::fs::write(
        &transcript,
        "{\"subtype\":\"compact_boundary\",\"uuid\":\"synthetic-boundary\",\"timestamp\":\"2026-12-25T00:00:00Z\"}\n",
    )?;
    let mut call = hub_tool_call(&door.hub.project_dir);
    call["transcript_path"] = json!(transcript);
    door.deliver("claude", "pre-tool-use", call)?;
    assert_eq!((door.usage()?, door.boundaries()), (cleared(), 1));
    Ok(())
}

/// Only Grok compacts in place with no SessionStart after it, so only its PostCompact closes out
/// the old context and continues the handoff. The fixture attaches no worker, so each
/// continuation asked for logs one fixed warning. RED: Grok keeps its marker and asks for none.
#[test]
fn only_a_grok_post_compact_closes_out_its_context_and_continues() -> Result<()> {
    const CONTINUE_FAILED: &str = "PostCompact could not continue the handoff";
    let mut seen = Vec::new();
    for (source, hook) in POST {
        let door = Door::new(source)?;
        door.hub
            .variables(SESSION, &json!({"handoff_source": "compact"}))?;
        let logs = Logs::default();
        let writer = logs.clone();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, || door.compact(source, hook, "manual"))?;
        let variables = door.variables()?;
        let asked = logs
            .lines()
            .iter()
            .filter(|line| line.contains(CONTINUE_FAILED))
            .count();
        seen.push((
            source,
            variables.get("handoff_source").is_some(),
            variables.get("_agent_context_rehydrate_pending") == Some(&json!(true)),
            asked,
        ));
    }
    assert_eq!(seen, [("codex", true, false, 0), ("grok", false, true, 1)]);
    Ok(())
}

/// Control, passes on RED: a rule that denies the compact stops its handler.
#[test]
fn a_denied_compact_writes_nothing() -> Result<()> {
    for (source, hook, trigger) in PRE {
        let door = Door::replying(source, deny, None)?;
        door.compact(source, hook, trigger)?;
        assert_eq!(door.seat()?, ("interrupted".to_owned(), 0, 0), "{source}");
    }
    Ok(())
}

/// The cross-lane doubles with a blocking webhook that denies the hook.
struct WebhookDenies(Arc<Calls>);

impl LaneOverrides for WebhookDenies {
    fn turns(&self) -> Option<Arc<dyn TurnComposer>> {
        Doubles(Arc::clone(&self.0)).turns()
    }

    fn worker_handoff(&self) -> Option<Arc<dyn WorkerHandoff>> {
        Doubles(Arc::clone(&self.0)).worker_handoff()
    }

    fn webhooks(&self) -> Option<WebhookPorts> {
        Blocking(webhook_block).webhooks()
    }
}

/// Control, passes on RED: a blocking webhook stops the handler as a rule does.
#[test]
fn a_webhook_blocked_compact_writes_nothing() -> Result<()> {
    for (source, hook, trigger) in PRE {
        let door = Door::adjusted(source, allow, |parts, _, calls| {
            parts.lanes = Some(Arc::new(WebhookDenies(Arc::clone(calls))));
        })?;
        door.compact(source, hook, trigger)?;
        assert_eq!(door.seat()?, ("interrupted".to_owned(), 0, 0), "{source}");
    }
    Ok(())
}

/// Every session row with its variables, in id order.
fn all_rows(hub: &Hub) -> Result<Vec<(String, Option<String>)>> {
    Ok(connect_readwrite_without_grant(hub.database.url())?
        .query(
            "SELECT row_to_json(s)::text, v.variables::text FROM sessions s
               LEFT JOIN session_variables v ON v.session_id = s.id ORDER BY s.id",
            &[],
        )?
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect())
}

/// A compact that binds no session writes nothing. The door registers a row for most unknown
/// sessions; an ACP child without its parent stays unbound. The second door counts what reaches
/// the lane: both hooks do, with no session. RED: neither reaches it.
#[test]
fn an_unbound_compact_changes_no_row() -> Result<()> {
    let counting = Counting::default();
    let counted = Door::adjusted("codex", allow, |parts, _, _| {
        parts.lanes = Some(Arc::new(counting.clone()));
    })?;
    for door in [Door::new("codex")?, counted] {
        let before = all_rows(&door.hub)?;
        assert_eq!(before.len(), 1);
        for hook in ["PreCompact", "PostCompact"] {
            let mut input = compact_input(&door.hub, hook, "manual");
            input["session_id"] = json!("external-unknown");
            input["terminal_context"] = json!({"gobby_acp_child": "1"});
            let delivery = Delivery::claude(hook, EpochScope::Local, input).source("codex");
            run_door(&door.door, &delivery)?
                .map_err(|error| anyhow!("{hook} refused: {error:?}"))?;
            assert_eq!(all_rows(&door.hub)?, before, "{hook}");
            assert_eq!(
                (door.seat()?, door.boundaries()),
                (("interrupted".to_owned(), 0, 0), 0),
                "{hook}"
            );
        }
    }
    assert_eq!(counting.0.unbound.load(Ordering::Relaxed), 2);
    Ok(())
}

/// Two projects hold a session with one external id. A compact that names this project, with no
/// session in its header, changes this project's row and leaves the other as it was. RED: this
/// project's row stays `interrupted` too.
#[test]
fn a_compact_changes_no_row_of_another_project() -> Result<()> {
    const OTHER: &str = "44444444-2222-4333-8444-555555555555";
    let door = Door::new("codex")?;
    door.hub
        .session(OTHER, EXTERNAL, HUB, "codex", NODE_PROJECT)?;
    door.hub
        .variables(OTHER, &json!({"handoff_source": "synthetic"}))?;
    connect_readwrite_without_grant(door.hub.database.url())?.execute(
        "UPDATE sessions SET status = 'interrupted', context_used_tokens = $2,
                context_usage_confidence = 'reported' WHERE id = $1::text::uuid",
        &[&OTHER, &USED],
    )?;
    let other = |hub: &Hub| -> Result<Option<(String, Option<String>)>> {
        Ok(all_rows(hub)?
            .into_iter()
            .find(|(row, _)| row.contains(OTHER)))
    };
    let before = other(&door.hub)?;
    assert!(before.is_some());
    for hook in ["PreCompact", "PostCompact"] {
        let mut input = compact_input(&door.hub, hook, "manual");
        input["project_id"] = json!(PROJECT);
        let delivery = Delivery::claude(hook, EpochScope::Local, input).source("codex");
        run_door(&door.door, &delivery)?.map_err(|error| anyhow!("{hook} refused: {error:?}"))?;
        assert_eq!(other(&door.hub)?, before, "{hook}");
    }
    assert_eq!(door.seat()?, ("awaiting_handoff".to_owned(), 1, 1));
    assert_eq!((door.usage()?, door.boundaries()), (cleared(), 1));
    Ok(())
}

/// Security control, passes on RED: a node's hook that names a hub session writes nothing to it,
/// whether the door refuses the delivery or answers it.
#[test]
fn a_nodes_compact_writes_nothing_to_a_hub_session() -> Result<()> {
    let door = Door::new("codex")?;
    for hook in ["PreCompact", "PostCompact"] {
        let mut input = compact_input(&door.hub, hook, "manual");
        input["machine_id"] = json!(NODE);
        let mut delivery = Delivery::claude(hook, EpochScope::Local, input)
            .source("codex")
            .header(SESSION);
        delivery.rescope(EpochScope::Remote(uuid(NODE)?));
        let _ = run_door(&door.door, &delivery)?;
        assert_eq!(door.seat()?, ("interrupted".to_owned(), 0, 0), "{hook}");
        assert_eq!((door.usage()?, door.boundaries()), (reported(), 0));
        assert_eq!(door.variables()?.get(STAMP), None);
    }
    Ok(())
}

/// Security control H1, passes on RED: a hub-local hook that names another machine's session
/// writes nothing to it, whether the door refuses the delivery or answers it.
#[test]
fn a_hub_compact_writes_nothing_to_a_nodes_session() -> Result<()> {
    let door = Door::new("codex")?;
    connect_readwrite_without_grant(door.hub.database.url())?.execute(
        "UPDATE sessions SET machine_id = $2::text::uuid WHERE id = $1::text::uuid",
        &[&SESSION, &NODE],
    )?;
    let before = session_text(&door.hub, SESSION)?;
    for hook in ["PreCompact", "PostCompact"] {
        let input = compact_input(&door.hub, hook, "manual");
        let delivery = Delivery::claude(hook, EpochScope::Local, input)
            .source("codex")
            .header(SESSION);
        let _ = run_door(&door.door, &delivery)?;
        assert_eq!(session_text(&door.hub, SESSION)?, before, "{hook}");
        assert_eq!(door.variables()?, json!({}), "{hook}");
        assert_eq!(
            (door.seat()?, door.boundaries()),
            (("interrupted".to_owned(), 0, 0), 0),
            "{hook}"
        );
    }
    Ok(())
}

/// Security control H2, passes on RED: another session row owns this seat's live terminal, and no
/// proof says the two are one seat, so a manual compact moves neither row.
#[test]
fn a_compact_without_a_proof_moves_no_seat_whose_terminal_another_row_owns() -> Result<()> {
    const OTHER: &str = "44444444-2222-4333-8444-555555555555";
    const TERMINAL: &str = "99999999-aaaa-4bbb-8ccc-dddddddddddd";
    for (source, hook, trigger) in PRE {
        let door = Door::new(source)?;
        door.hub
            .session(OTHER, "external-other", HUB, source, PROJECT)?;
        let mut admin = connect_readwrite_without_grant(door.hub.database.url())?;
        admin.execute(
            "UPDATE sessions SET terminal_context = jsonb_build_object('gobby_terminal_id', $1::text)",
            &[&TERMINAL],
        )?;
        admin.execute(
            "INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id, project_id,
                                    session_id, locator, locator_key, host_epoch)
             VALUES ($1::text::uuid, 'native', 'gobby', 'live', 'fixture', $2::text::uuid,
                     $3::text::uuid, $4::text::uuid, '{}', 'fixture', 'fixture')",
            &[&TERMINAL, &HUB, &PROJECT, &OTHER],
        )?;
        let mut rows = || -> Result<Vec<(String, Option<String>)>> {
            Ok(admin
                .query(
                    "SELECT s.status, v.variables::text FROM sessions s
                       LEFT JOIN session_variables v ON v.session_id = s.id ORDER BY s.id",
                    &[],
                )?
                .iter()
                .map(|row| (row.get(0), row.get(1)))
                .collect())
        };
        let before = rows()?;
        assert_eq!(before.len(), 2);
        door.compact(source, hook, trigger)?;
        assert_eq!(rows()?, before, "{source}");
    }
    Ok(())
}

/// Delivers a manual Codex compact and returns the seat with its warnings that name `warning`.
fn compact_with_warnings(door: &Door, warning: &str) -> Result<((String, usize, usize), usize)> {
    let logs = Logs::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    tracing::subscriber::with_default(subscriber, || {
        door.compact("codex", "PreCompact", "manual")
    })?;
    let warned = logs
        .lines()
        .iter()
        .filter(|line| line.contains(warning))
        .count();
    Ok((door.seat()?, warned))
}

/// The attention store is display state, so its failure must not keep the seat from its
/// continuation. Python stops here instead (_agent.py:682). The store fails as it can in
/// production: its publishing task dies. RED: the seat stays `interrupted`.
#[test]
fn a_failed_attention_write_still_hands_the_seat_off() -> Result<()> {
    let door = Door::adjusted("codex", allow, |parts, hub, _| {
        parts.attention = Some(Arc::new(AttentionStore::new(
            Arc::clone(&hub.pool),
            || (Utc::now(), Instant::now()),
            |_frame| panic!("the synthetic attention publisher is down"),
        )));
    })?;
    assert_eq!(
        compact_with_warnings(&door, "PreCompact could not publish its attention")?,
        (("awaiting_handoff".to_owned(), 1, 1), 1)
    );
    Ok(())
}

/// The cross-lane doubles without a turn composer: production's runs, over no worker.
struct HandoffOnly(Arc<Calls>);

impl LaneOverrides for HandoffOnly {
    fn worker_handoff(&self) -> Option<Arc<dyn WorkerHandoff>> {
        Some(Arc::clone(&self.0) as Arc<dyn WorkerHandoff>)
    }
}

/// A composer worker that cannot record the submit must not keep the seat from its continuation.
/// The production composer logs its own failure and answers `Ok`. RED: the seat stays
/// `interrupted`, with no submit tried.
///
/// Without a worker a submit waits for one outside the hook. A limit under a nanosecond leaves
/// no wait, so this submit fails within the hook.
#[test]
fn a_failed_submit_still_hands_the_seat_off() -> Result<()> {
    let door = Door::adjusted("codex", allow, |parts, _, calls| {
        parts.lanes = Some(Arc::new(HandoffOnly(Arc::clone(calls))));
        parts.config = ConfigEpoch {
            revision: 1,
            active_values: Arc::new(Map::from_iter([(
                "hooks.composer_submit_wait_seconds".to_owned(),
                json!(1e-12),
            )])),
        };
    })?;
    assert_eq!(
        compact_with_warnings(&door, "Turn composer op failed")?,
        (("awaiting_handoff".to_owned(), 0, 1), 1)
    );
    Ok(())
}

/// What the door hands the compaction lane for one hook.
#[derive(Default)]
struct Asked {
    attention: AtomicUsize,
    summaries: AtomicUsize,
    foreign: AtomicBool,
    unbound: AtomicUsize,
}

/// A compaction lane whose attention owner counts and whose summary owner counts and fails.
#[derive(Clone, Default)]
struct Counting(Arc<Asked>);

impl LaneOverrides for Counting {
    fn compaction(&self) -> Option<Arc<dyn CompactionPart>> {
        Some(Arc::new(self.clone()))
    }
}

impl CompactionPart for Counting {
    fn delivery<'a>(
        &'a self,
        bound: Option<&'a BoundSession>,
        scope: HookMutationScope,
        shutting_down: bool,
        now: DateTime<Utc>,
    ) -> Box<dyn CompactionDelivery + 'a> {
        self.0
            .unbound
            .fetch_add(usize::from(bound.is_none()), Ordering::Relaxed);
        Box::new(CountingDelivery {
            asked: &self.0,
            bound,
            scope,
            shutting_down,
            now,
        })
    }

    fn transcript(&self) -> Arc<dyn CompactionReader> {
        Arc::new(UnboundCompactionReader)
    }
}

struct CountingDelivery<'a> {
    asked: &'a Asked,
    bound: Option<&'a BoundSession>,
    scope: HookMutationScope,
    shutting_down: bool,
    now: DateTime<Utc>,
}

impl CompactionDelivery for CountingDelivery<'_> {
    fn ports(&self) -> CompactionPorts<'_> {
        CompactionPorts {
            bound: self.bound,
            scope: self.scope,
            shutting_down: self.shutting_down,
            now: self.now,
            attention: Some(self.asked),
            sessions: None,
            terminal: None,
            summaries: Some(self.asked),
        }
    }
}

impl Asked {
    fn check(&self, target: CompactionTarget) {
        let own = Some(target.id) == uuid(SESSION).ok()
            && Some(target.scope.machine_id) == uuid(HUB).ok()
            && Some(target.scope.project_id) == uuid(PROJECT).ok();
        self.foreign.fetch_or(!own, Ordering::Relaxed);
    }
}

impl CompactionAttention for Asked {
    fn publish<'a>(
        &'a self,
        target: CompactionTarget,
        _: &'a BoundSession,
    ) -> CompactionEffect<'a> {
        self.check(target);
        self.attention.fetch_add(1, Ordering::Relaxed);
        Box::pin(async { Ok(()) })
    }
}

impl CompactionSummaries for Asked {
    fn schedule<'a>(&'a self, target: CompactionTarget, _: &'a HookEvent) -> CompactionEffect<'a> {
        self.check(target);
        self.summaries.fetch_add(1, Ordering::Relaxed);
        Box::pin(async {
            Err(HandlerError::SeamUnavailable {
                message: "the synthetic summary owner is down".to_owned(),
            })
        })
    }
}

/// Every PreCompact shows the seat compacting and asks for one summary, whatever its trigger,
/// and a summary that cannot start does not fail the hook. RED: neither owner is asked.
#[test]
fn every_pre_compact_reports_attention_and_asks_for_one_summary() -> Result<()> {
    let mut seen = Vec::new();
    let automatic = [
        ("codex", "PreCompact", "auto"),
        ("grok", "pre_compact", "auto"),
    ];
    for (source, hook, trigger) in PRE.into_iter().chain(automatic) {
        let hub = Hub::new(Some(HUB))?;
        hub.session(SESSION, EXTERNAL, HUB, source, PROJECT)?;
        let counting = Counting::default();
        let built: Built = Arc::default();
        let door = binding(
            &hub,
            Parts {
                codex: Some(codex_port(&built)),
                lanes: Some(Arc::new(counting.clone())),
                ..Parts::with(&Recorder::new(allow))
            },
        );
        let delivery =
            Delivery::claude(hook, EpochScope::Local, compact_input(&hub, hook, trigger))
                .source(source)
                .header(SESSION);
        run_door(&door, &delivery)?
            .map_err(|error| anyhow!("{source} {trigger} refused: {error:?}"))?;
        let asked = &counting.0;
        seen.push((
            source,
            trigger,
            asked.attention.load(Ordering::Relaxed),
            asked.summaries.load(Ordering::Relaxed),
            asked.foreign.load(Ordering::Relaxed),
        ));
    }
    let expected: Vec<_> = PRE
        .into_iter()
        .chain(automatic)
        .map(|(source, _, trigger)| (source, trigger, 1, 1, false))
        .collect();
    assert_eq!(seen, expected);
    Ok(())
}
