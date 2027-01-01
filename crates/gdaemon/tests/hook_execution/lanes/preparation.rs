//! Rows for the preparation lane; its lane pair adds them.
//!
//! Wave B (#26901, L9): the door's preparation owners. Today the door dispatches with no activity
//! pulse, no machine ingress and no transcript processor (hook_dispatch_composition.rs:132-175,
//! ComposedPreparationOwner::effect at hook_preparation_composition.rs:122-178), and passes
//! `UnboundTerminal` as its terminal checks (lanes/composition/chain.rs:566). Every row drives the
//! production door (`HookExecution`) over one migrated hub.
//!
//! The door here is `binding`'s, with one difference: the lane handles and the family context
//! share one `ActivityPulse` the row can read. The handles come from the shared `lane_handles`
//! helper, updated in place, so no new `LaneHandles` literal is added.

#[cfg(unix)]
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, anyhow, ensure};
use gobby_core::admission::{PeerClaimant, ProcessStart, VerifiedSocketPeer};
use gobby_core::family::{
    ConfigEpoch, ContextParts, DegradedServices, Extensions as ContextExtensions, FamilyContext,
    config_channel,
};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::process_identity::process_birth_identity;
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::hook_execution::lanes::LaneHandles;
use gobby_daemon::front_door::hook_execution::{CwdMarkerCheckouts, HookExecution, RulePass};
use gobby_daemon::front_door::hook_runtime::policy::UnboundActivation;
use gobby_daemon::mcp::registry_hook::NativeToolsSlot;
use gobby_daemon::websocket::broker::{BroadcastBroker, BroadcastBrokerPublisher};
use gobby_ingress::adapter_execution::{AdapterExecutionError, AdapterOutcome};
use gobby_sessions::activity_pulse::ActivityPulse;
use gobby_workflows::engine::driver::{
    DriverError, DriverInput, DriverOutcome, OutcomeSnapshot, RuleDriver,
};
use gobby_workflows::event::HookResponse;
use postgres::types::ToSql;
use serde_json::{Value, json};

use crate::hook_execution::claims;
use crate::hook_execution::{
    Checkouts, Delivery, EXTERNAL, HUB, Hub, NODE, NODE_PROJECT, PROJECT, Recorder, SESSION,
    admitted, allow, claude_render_for, hub_tool_call, lane_handles, node, run, unverified, uuid,
};

/// The session a node owns in the remote-scope rows.
const NODE_SESSION: &str = "22222222-3333-4444-8555-777777777777";
const NODE_EXTERNAL: &str = "claude-node-external-1";
/// The claimed task of B3.
const TASK: &str = "7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b9b31";
const TASK_TITLE: &str = "Wave B claimed task";
/// A hook process's own pid, and a CLI pid that is not the recorded owner (chain.rs fixtures).
const HOOK_PID: u32 = 918_273_645;
/// A recorded CLI start that no running process has (chain.rs `CLI_START`).
const STALE_START: i64 = 1_766_998_877;

// ---------------------------------------------------------------------------------------------
// The door and its fixtures
// ---------------------------------------------------------------------------------------------

/// The production door over `hub` with `pass` as its rule pass, whose lane handles and family
/// context both carry `pulse`. The rest is `binding(hub, Parts::with(pass))`.
fn door<D: RuleDriver + 'static>(
    hub: &Hub,
    pass: &Arc<D>,
    pulse: &ActivityPulse,
) -> Result<HookExecution> {
    let handles = lane_handles(&hub.pool, &hub.transcripts, &hub.home, uuid(HUB)?);
    Ok(door_with_handles(hub, pass, pulse, handles))
}

fn door_with_handles<D: RuleDriver + 'static>(
    hub: &Hub,
    pass: &Arc<D>,
    pulse: &ActivityPulse,
    handles: LaneHandles,
) -> HookExecution {
    let mut extensions = ContextExtensions::new();
    extensions.insert(RulePass {
        driver: Arc::clone(pass) as Arc<dyn RuleDriver>,
        tools: Arc::new(NativeToolsSlot::default()),
        activation: Arc::new(UnboundActivation),
        composer: None,
    });
    extensions.insert(hub.transcripts.clone());
    extensions.insert(CwdMarkerCheckouts(Checkouts::new(admitted)));
    extensions.insert(pulse.clone());
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    extensions.insert(LaneHandles {
        comms_mirror_read: None,
        attached_speech: None,
        config: config.clone(),
        activity: Arc::new(pulse.clone()),
        ..handles
    });
    HookExecution::new(FamilyContext::new(ContextParts {
        publisher: Arc::new(BroadcastBrokerPublisher::new(BroadcastBroker::default())),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(Arc::clone(&hub.pool)),
        config,
        home: hub.home.clone(),
        degraded: DegradedServices::default(),
        config_publisher,
        startup: None,
        extensions,
    }))
}

/// Runs `delivery` once through a fresh door, with an allowing pass and `pulse`.
fn deliver(
    hub: &Hub,
    pulse: &ActivityPulse,
    delivery: &Delivery,
) -> Result<Result<AdapterOutcome, AdapterExecutionError>> {
    run(&door(hub, &Recorder::new(allow), pulse)?, delivery)
}

/// Runs a SQL statement on the hub's admin connection.
fn sql(hub: &Hub, statement: &str, params: &[&(dyn ToSql + Sync)]) -> Result<()> {
    connect_readwrite_without_grant(hub.database.url())?.execute(statement, params)?;
    Ok(())
}

/// One text value the hub answers for `query` over `params`.
fn text(hub: &Hub, query: &str, params: &[&(dyn ToSql + Sync)]) -> Result<Option<String>> {
    Ok(connect_readwrite_without_grant(hub.database.url())?
        .query_one(query, params)?
        .try_get(0)?)
}

/// A hub that holds `SESSION`, active, on the hub machine.
fn active_hub() -> Result<Hub> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    set_status(&hub, SESSION, "active")?;
    Ok(hub)
}

fn set_status(hub: &Hub, session: &str, status: &str) -> Result<()> {
    sql(
        hub,
        "UPDATE sessions SET status = $1 WHERE id = $2::text::uuid",
        &[&status, &session],
    )
}

fn status(hub: &Hub, session: &str) -> Result<Option<String>> {
    text(
        hub,
        "SELECT status FROM sessions WHERE id = $1::text::uuid",
        &[&session],
    )
}

fn post_invocation_attention(hub: &Hub, scope: EpochScope, machine: &str) -> Delivery {
    let delivery = Delivery::claude(
        "PostInvocation",
        scope,
        json!({
            "conversationId": EXTERNAL,
            "workspacePaths": [hub.project_dir],
            "machine_id": machine,
            "executionNum": 1,
            "attention_metadata": {"text": "Waiting for feedback", "ttl_ms": 60_000},
        }),
    )
    .source("agy")
    .header(SESSION);
    match scope {
        EpochScope::Local => delivery.hub_key(),
        EpochScope::Remote(_) => delivery,
    }
}

fn after_agent_hub() -> Result<Hub> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "agy", PROJECT)?;
    set_status(&hub, SESSION, "active")?;
    Ok(hub)
}

fn after_agent_attention(hub: &Hub, delivery: &Delivery) -> Result<Option<String>> {
    let handles = lane_handles(&hub.pool, &hub.transcripts, &hub.home, uuid(HUB)?);
    let attention = Arc::clone(&handles.attention);
    let door = door_with_handles(
        hub,
        &Recorder::new(allow),
        &ActivityPulse::default(),
        handles,
    );
    let outcome = run(&door, delivery)?;
    if matches!(delivery.scope, EpochScope::Local) {
        ok(outcome)?;
    } else {
        assert_eq!(outcome, unverified(), "a node cannot claim a hub session");
    }
    let runtime = tokio::runtime::Builder::new_current_thread().build()?;
    Ok(runtime
        .block_on(attention.get_metadata(&format!("session:{SESSION}")))
        .map(|metadata| metadata.text))
}

#[test]
fn an_admitted_agy_post_invocation_applies_attention_without_ending_the_turn() -> Result<()> {
    let hub = after_agent_hub()?;
    let delivery = post_invocation_attention(&hub, EpochScope::Local, HUB);
    let report = after_agent_attention(&hub, &delivery)?;
    assert_eq!(report.as_deref(), Some("Waiting for feedback"));
    assert_eq!(status(&hub, SESSION)?.as_deref(), Some("active"));
    Ok(())
}

#[test]
fn an_agy_post_invocation_cannot_apply_attention_to_a_hub_session_from_a_node() -> Result<()> {
    let hub = after_agent_hub()?;
    let delivery = post_invocation_attention(&hub, node()?, NODE);
    assert_eq!(after_agent_attention(&hub, &delivery)?, None);
    assert_eq!(status(&hub, SESSION)?.as_deref(), Some("active"));
    Ok(())
}

/// Ages every machine's `last_seen` past the ingress refresh window (register.rs:39-70).
fn age_machines(hub: &Hub) -> Result<()> {
    sql(
        hub,
        "UPDATE machines SET last_seen = 'epoch'::timestamptz, hostname = NULL",
        &[],
    )
}

/// The whole machine row of `machine`, as text.
fn machine_row(hub: &Hub, machine: &str) -> Result<Option<String>> {
    text(
        hub,
        "SELECT to_jsonb(m)::text FROM machines m WHERE id = $1::text::uuid",
        &[&machine],
    )
}

/// Whether `machine`'s `last_seen` moved off the aged value, and its hostname.
fn machine_seen(hub: &Hub, machine: &str) -> Result<(bool, Option<String>)> {
    let row = connect_readwrite_without_grant(hub.database.url())?.query_one(
        "SELECT last_seen > 'epoch'::timestamptz, hostname FROM machines WHERE id = $1::text::uuid",
        &[&machine],
    )?;
    Ok((
        row.try_get::<_, Option<bool>>(0)?.unwrap_or(false),
        row.try_get(1)?,
    ))
}

/// A hub tool call of `SESSION`, sent with the hub's API key by the daemon's own process.
fn hub_call(input: Value) -> Delivery {
    Delivery::claude("pre-tool-use", EpochScope::Local, input)
        .header(SESSION)
        .hub_key()
}

/// A node delivery of `hook_type` for `NODE_SESSION`, carrying that node's session token.
fn node_delivery(hook_type: &'static str, input: Value) -> Result<Delivery> {
    Ok(Delivery {
        agent: Some(claims(NODE_SESSION, NODE)),
        ..Delivery::claude(hook_type, node()?, input)
    })
}

fn ok(outcome: Result<AdapterOutcome, AdapterExecutionError>) -> Result<AdapterOutcome> {
    outcome.map_err(|error| anyhow!("door refused: {error:?}"))
}

// ---------------------------------------------------------------------------------------------
// B1: machine ingress
// ---------------------------------------------------------------------------------------------

/// B1a (FAIL at RED: the door attaches no machine ingress). An admitted hub hook refreshes the
/// admitted machine's `last_seen` and the metadata it reports (py
/// hooks/hook_manager_ingress.py:41-84 `_record_machine_ingress`; Rust register.rs:39).
#[test]
fn an_admitted_hook_refreshes_the_admitted_machines_last_seen() -> Result<()> {
    let hub = active_hub()?;
    age_machines(&hub)?;
    let mut input = hub_tool_call(&hub.project_dir);
    input["hostname"] = json!("b1a-host");

    ok(deliver(&hub, &ActivityPulse::default(), &hub_call(input))?)?;

    assert_eq!(
        machine_seen(&hub, HUB)?,
        (true, Some("b1a-host".to_owned())),
        "the admitted machine is refreshed"
    );
    Ok(())
}

/// B1b (FAIL at RED). A machine id in the payload never selects another machine's row: only the
/// admitted machine is refreshed, and the named one stays exactly as it was (py
/// hook_manager_ingress.py:47-53 reads `machineId` only as a candidate; Rust
/// hook_preparation.rs:256 refreshes `scope.machine()` or the hub).
#[test]
fn a_payload_machine_id_refreshes_only_the_admitted_machine() -> Result<()> {
    let hub = active_hub()?;
    age_machines(&hub)?;
    let node_before = machine_row(&hub, NODE)?;
    let mut input = hub_tool_call(&hub.project_dir);
    input["machineId"] = json!(NODE);
    input["hostname"] = json!("b1b-host");

    ok(deliver(&hub, &ActivityPulse::default(), &hub_call(input))?)?;

    assert_eq!(
        machine_row(&hub, NODE)?,
        node_before,
        "the payload's machine is untouched"
    );
    assert_eq!(
        machine_seen(&hub, HUB)?,
        (true, Some("b1b-host".to_owned())),
        "the admitted machine is the one refreshed"
    );
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// B2: activity pulse
// ---------------------------------------------------------------------------------------------

/// B2a (FAIL at RED: the door attaches no pulse). A hook of an admitted, bound, live session
/// records its activity pulse (py hook_manager_ingress.py:133-137
/// `_record_session_activity_pulse`, called at hook_manager.py:508 and :585; Rust
/// hook_preparation.rs:217-250).
#[test]
fn a_live_bound_session_hook_sets_its_activity_pulse() -> Result<()> {
    let hub = active_hub()?;
    let pulse = ActivityPulse::default();

    ok(deliver(
        &hub,
        &pulse,
        &hub_call(hub_tool_call(&hub.project_dir)),
    )?)?;

    assert!(
        pulse.last(SESSION).is_some(),
        "an admitted live session's hook pulses it"
    );
    Ok(())
}

/// B2b (PASS guard). A hook of a session whose row has already ended records no pulse: only an
/// owner-live row is pulsed, so an ended-row replay cannot revive one (Rust
/// hook_preparation.rs:229-245 `TERMINAL_OWNER_STATUSES`; py record_session_activity guarded
/// by the end's clear).
#[test]
fn an_ended_session_hook_sets_no_pulse() -> Result<()> {
    let hub = active_hub()?;
    set_status(&hub, SESSION, "completed")?;
    let pulse = ActivityPulse::default();
    let input = json!({
        "session_id": EXTERNAL,
        "cwd": hub.project_dir,
        "machine_id": HUB,
        "hook_event_name": "SessionEnd",
        "reason": "other",
    });
    let delivery = Delivery::claude("session-end", EpochScope::Local, input)
        .header(SESSION)
        .hub_key();

    let _ = deliver(&hub, &pulse, &delivery)?;

    assert_eq!(pulse.last(SESSION), None, "an ended row is never pulsed");
    assert_eq!(status(&hub, SESSION)?.as_deref(), Some("completed"));
    Ok(())
}

/// B2c (PASS guard). A delivery whose admitted scope does not own the session has no
/// preparation effect: a node hook naming the hub's conversation pulses nothing, refreshes no
/// hub machine and leaves the hub's row as it was (Rust hook_preparation.rs:229-245 machine and
/// project predicates; check_explicit_session_scope, hook_dispatch_composition.rs).
#[test]
fn a_scope_mismatched_delivery_has_no_preparation_effect() -> Result<()> {
    let hub = active_hub()?;
    age_machines(&hub)?;
    let hub_machine = machine_row(&hub, HUB)?;
    let row = text(
        &hub,
        "SELECT to_jsonb(s)::text FROM sessions s WHERE id = $1::text::uuid",
        &[&SESSION],
    )?;
    let pulse = ActivityPulse::default();
    let input = json!({
        "session_id": EXTERNAL,
        "cwd": "/srv/node-app",
        "machine_id": NODE,
        "hook_event_name": "PreToolUse",
        "tool_name": "Read",
        "tool_input": {"file_path": "README.md"},
    });
    let delivery = Delivery {
        agent: Some(claims(SESSION, NODE)),
        ..Delivery::claude("pre-tool-use", node()?, input)
    };

    let _ = deliver(&hub, &pulse, &delivery)?;

    assert_eq!(pulse.last(SESSION), None, "no pulse for the hub's session");
    assert_eq!(
        machine_row(&hub, HUB)?,
        hub_machine,
        "the hub machine is untouched"
    );
    assert_eq!(
        text(
            &hub,
            "SELECT to_jsonb(s)::text FROM sessions s WHERE id = $1::text::uuid",
            &[&SESSION],
        )?,
        row,
        "the hub's row is untouched"
    );
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// B3: task context
// ---------------------------------------------------------------------------------------------

/// What one rule pass saw of the task context.
type TaskView = (Option<String>, Option<Value>);

/// Records the task id and `_task_context` each rule pass reads.
#[derive(Default)]
struct TaskSeen(Mutex<Vec<TaskView>>);

impl RuleDriver for TaskSeen {
    fn evaluate<'a>(
        &'a self,
        input: DriverInput<'a>,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        let view = (
            input.event.task_id.clone(),
            input.event.metadata.get("_task_context").cloned(),
        );
        if let Ok(mut seen) = self.0.lock() {
            seen.push(view);
        }
        Box::pin(async { allow() })
    }

    fn outcome_snapshot(&self) -> OutcomeSnapshot {
        OutcomeSnapshot::new()
    }
}

/// B3 (PASS guard: EnrichTaskContext always reaches the sessions owner,
/// hook_preparation_composition.rs:168-173). An event of a session working on a claimed task
/// reaches the rules with that task's id and context (py hooks/session_lookup.py:848
/// `_enrich_task_context`; Rust hook_preparation.rs:374-428).
#[test]
fn a_claimed_task_session_event_reaches_rules_with_task_context() -> Result<()> {
    let hub = active_hub()?;
    connect_readwrite_without_grant(hub.database.url())?.batch_execute(&format!(
        "INSERT INTO tasks (id, project_id, title, seq_num)
         VALUES ('{TASK}', '{PROJECT}', '{TASK_TITLE}', 1);
         INSERT INTO session_tasks (session_id, task_id, action)
         VALUES ('{SESSION}', '{TASK}', 'worked_on');"
    ))?;
    let seen = Arc::new(TaskSeen::default());

    ok(run(
        &door(&hub, &seen, &ActivityPulse::default())?,
        &hub_call(hub_tool_call(&hub.project_dir)),
    )?)?;

    let views = seen
        .0
        .lock()
        .map_err(|_| anyhow!("the task log is poisoned"))?
        .clone();
    assert_eq!(
        views,
        [(
            Some(TASK.to_owned()),
            Some(json!({"id": TASK, "title": TASK_TITLE, "state": "ready"})),
        )]
    );
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// B4: transcript recheck
// ---------------------------------------------------------------------------------------------

/// The hub home's Claude projects folder, owner-only as Claude makes it: the daemon-derived
/// transcript root for `claude` (paths.rs:21-26, under the handles' `user_home`).
fn claude_root(hub: &Hub) -> Result<PathBuf> {
    let root = hub.home.join(".claude/projects");
    std::fs::create_dir_all(&root)?;
    #[cfg(unix)]
    std::fs::set_permissions(hub.home.join(".claude"), PermissionsExt::from_mode(0o700))?;
    #[cfg(unix)]
    std::fs::set_permissions(&root, PermissionsExt::from_mode(0o700))?;
    Ok(root)
}

/// Claude's project folder name for `cwd` (paths.rs:52-53, :329-335).
fn escaped(cwd: &str) -> String {
    cwd.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

/// Writes a one-line transcript at `path`, owner-only.
fn write_transcript(path: &Path) -> Result<()> {
    let parent = path.parent().context("a transcript has a folder")?;
    std::fs::create_dir_all(parent)?;
    #[cfg(unix)]
    std::fs::set_permissions(parent, PermissionsExt::from_mode(0o700))?;
    std::fs::write(path, "{\"type\":\"user\"}\n")?;
    #[cfg(unix)]
    std::fs::set_permissions(path, PermissionsExt::from_mode(0o600))?;
    Ok(())
}

/// The transcript path the hub stores for `session`.
fn stored_transcript(hub: &Hub, session: &str) -> Result<Option<String>> {
    text(
        hub,
        "SELECT transcript_path FROM sessions WHERE id = $1::text::uuid",
        &[&session],
    )
}

/// The in-root path a moved transcript used to have; nothing is there now.
fn moved_from(root: &Path) -> PathBuf {
    root.join("-moved-project")
        .join(format!("{EXTERNAL}.jsonl"))
}

/// A Local hook of `SESSION` for `hook_type`, reporting `reported` as its transcript.
fn local_hook(hub: &Hub, hook_type: &'static str, name: &str, reported: &Path) -> Delivery {
    let mut input = json!({
        "session_id": EXTERNAL,
        "cwd": hub.project_dir,
        "machine_id": HUB,
        "hook_event_name": name,
        "transcript_path": reported.display().to_string(),
    });
    match name {
        "PreToolUse" | "PostToolUse" => {
            input["tool_name"] = json!("Read");
            input["tool_input"] = json!({"file_path": "README.md"});
            if name == "PostToolUse" {
                input["tool_response"] = json!("ok");
            }
        }
        _ => input["stop_hook_active"] = json!(false),
    }
    Delivery::claude(hook_type, EpochScope::Local, input)
        .header(SESSION)
        .hub_key()
}

/// B4a (FAIL at RED: the door attaches no processor or transcript folders, so the recheck goes
/// to the lane's `remaining` and does nothing). A Local tool or turn hook of a session whose
/// stored transcript moved records the transcript found inside the daemon's Claude root: a path
/// different from the seeded one, resolving to the moved file (py
/// hook_manager_ingress.py:86-118 `_recheck_pending_transcript` over BEFORE_TOOL, AFTER_TOOL,
/// AFTER_AGENT and STOP; Rust hook_preparation.rs:430-500). Cases: BeforeTool, AfterTool, Stop.
/// AfterAgent has no Claude hook (capabilities.rs:291-325); its case runs through the real AGY
/// adapter, whose PostInvocation maps to AfterAgent (capabilities.rs:269), over an AGY session
/// whose transcript is found under the daemon's AGY root (paths.rs:43-45, :363-367).
#[test]
fn a_local_tool_hook_records_the_moved_in_root_transcript() -> Result<()> {
    let hub = active_hub()?;
    let root = claude_root(&hub)?;
    let moved = root
        .join(escaped(&hub.project_dir))
        .join(format!("{EXTERNAL}.jsonl"));
    write_transcript(&moved)?;
    let seeded = moved_from(&root);

    for (hook_type, name) in [
        ("pre-tool-use", "PreToolUse"),
        ("post-tool-use", "PostToolUse"),
        ("stop", "Stop"),
    ] {
        hub.transcript(SESSION, &seeded)?;
        let _ = deliver(
            &hub,
            &ActivityPulse::default(),
            &local_hook(&hub, hook_type, name, &moved),
        )?;

        let stored = stored_transcript(&hub, SESSION)?;
        assert_ne!(
            stored.as_deref(),
            Some(seeded.to_string_lossy().as_ref()),
            "{name}: the moved transcript is recorded"
        );
        let resolved = stored
            .as_deref()
            .map(|path| Path::new(path).canonicalize())
            .transpose()?;
        assert_eq!(
            resolved,
            Some(moved.canonicalize()?),
            "{name}: the recorded path is the in-root transcript"
        );
    }

    // AfterAgent, through AGY's PostInvocation, on an AGY session of its own hub.
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "agy", PROJECT)?;
    set_status(&hub, SESSION, "active")?;
    let brain = hub.home.join(".gemini/antigravity-cli/brain");
    std::fs::create_dir_all(&brain)?;
    #[cfg(unix)]
    for folder in [
        ".gemini",
        ".gemini/antigravity-cli",
        ".gemini/antigravity-cli/brain",
    ] {
        std::fs::set_permissions(hub.home.join(folder), PermissionsExt::from_mode(0o700))?;
    }
    let moved = brain
        .join(EXTERNAL)
        .join(".system_generated/logs/transcript_full.jsonl");
    write_transcript(&moved)?;
    let seeded = brain
        .join("moved-conversation")
        .join(".system_generated/logs/transcript_full.jsonl");
    hub.transcript(SESSION, &seeded)?;
    let delivery = Delivery::claude(
        "PostInvocation",
        EpochScope::Local,
        json!({
            "conversationId": EXTERNAL,
            "workspacePaths": [hub.project_dir],
            "machine_id": HUB,
            "executionNum": 1,
        }),
    )
    .source("agy")
    .header(SESSION)
    .hub_key();
    let _ = deliver(&hub, &ActivityPulse::default(), &delivery)?;

    let stored = stored_transcript(&hub, SESSION)?;
    let resolved = stored
        .as_deref()
        .map(|path| Path::new(path).canonicalize())
        .transpose()?;
    assert_eq!(
        resolved,
        Some(moved.canonicalize()?),
        "AfterAgent: the recorded path is the in-root AGY transcript"
    );
    Ok(())
}

/// B4b (PASS guard). A transcript outside the daemon's roots is never recorded. Cases: the
/// stored transcript moved and only an outside-root file is reported; and a usable stored
/// transcript with an outside-root report. The stored path stays as seeded (py
/// session_start/transcripts.py `recheck_pending_transcript_path` confines to the source
/// folder; Rust paths.rs:195-232 `usable_hook_transcript`, `find_hook_transcript_replacement`).
#[test]
fn an_outside_root_transcript_leaves_the_stored_path_unchanged() -> Result<()> {
    let hub = active_hub()?;
    let root = claude_root(&hub)?;
    let outside = tempfile::tempdir()?;
    let reported = outside.path().join(format!("{EXTERNAL}.jsonl"));
    write_transcript(&reported)?;
    let usable = root
        .join("-usable-project")
        .join(format!("{EXTERNAL}.jsonl"));
    write_transcript(&usable)?;

    for (case, seeded) in [("moved", moved_from(&root)), ("usable", usable)] {
        hub.transcript(SESSION, &seeded)?;
        let _ = deliver(
            &hub,
            &ActivityPulse::default(),
            &local_hook(&hub, "pre-tool-use", "PreToolUse", &reported),
        )?;
        assert_eq!(
            stored_transcript(&hub, SESSION)?,
            Some(seeded.to_string_lossy().into_owned()),
            "{case}: the stored path is unchanged"
        );
    }
    Ok(())
}

/// B4c (PASS guard). A candidate inside the root that resolves outside it, through a link, is
/// refused before any read or row update: the stored path stays as seeded (Rust
/// raw_read.rs:285-320 confines the resolved path; paths.rs:110-120 `confine`).
#[test]
#[cfg(unix)]
fn a_path_resolving_outside_the_roots_leaves_the_stored_path_unchanged() -> Result<()> {
    let hub = active_hub()?;
    let root = claude_root(&hub)?;
    let outside = tempfile::tempdir()?;
    let target = outside.path().join(format!("{EXTERNAL}.jsonl"));
    write_transcript(&target)?;
    let candidate = root
        .join(escaped(&hub.project_dir))
        .join(format!("{EXTERNAL}.jsonl"));
    let folder = candidate.parent().context("a candidate has a folder")?;
    std::fs::create_dir_all(folder)?;
    std::fs::set_permissions(folder, PermissionsExt::from_mode(0o700))?;
    symlink(&target, &candidate)?;
    let seeded = moved_from(&root);
    hub.transcript(SESSION, &seeded)?;

    let _ = deliver(
        &hub,
        &ActivityPulse::default(),
        &local_hook(&hub, "pre-tool-use", "PreToolUse", &candidate),
    )?;

    assert_eq!(
        stored_transcript(&hub, SESSION)?,
        Some(seeded.to_string_lossy().into_owned()),
        "a linked-out candidate is never recorded"
    );
    Ok(())
}

/// B4d (PASS guard). A remote-scope hook never rechecks a transcript against the hub's disk,
/// even when the hub's root holds a file at that session's candidate path (py
/// hook_manager_ingress.py:103-107 passes the local machine id; Rust hook_preparation.rs:570-580
/// is Local only).
#[test]
fn a_remote_scope_hook_does_not_recheck_the_transcript() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(NODE_SESSION, NODE_EXTERNAL, NODE, "claude", NODE_PROJECT)?;
    set_status(&hub, NODE_SESSION, "active")?;
    let root = claude_root(&hub)?;
    let candidate = root
        .join(escaped("/srv/node-app"))
        .join(format!("{NODE_EXTERNAL}.jsonl"));
    write_transcript(&candidate)?;
    let seeded = root
        .join("-node-moved")
        .join(format!("{NODE_EXTERNAL}.jsonl"));
    hub.transcript(NODE_SESSION, &seeded)?;
    let input = json!({
        "session_id": NODE_EXTERNAL,
        "cwd": "/srv/node-app",
        "machine_id": NODE,
        "hook_event_name": "PreToolUse",
        "tool_name": "Read",
        "tool_input": {"file_path": "README.md"},
        "transcript_path": candidate.display().to_string(),
    });

    let _ = deliver(
        &hub,
        &ActivityPulse::default(),
        &node_delivery("pre-tool-use", input)?,
    )?;

    assert_eq!(
        stored_transcript(&hub, NODE_SESSION)?,
        Some(seeded.to_string_lossy().into_owned()),
        "a node's transcript is never rechecked on the hub"
    );
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// B6: live CLI SessionEnd
// ---------------------------------------------------------------------------------------------

/// This test process: a live pid and its start, in whole seconds as the row records it.
fn live_process() -> Result<(u32, i64)> {
    let pid = std::process::id();
    let identity = process_birth_identity(pid).context("this process has a birth identity")?;
    // Whole seconds stay within the liveness tolerance of one second (birth.rs:43-48).
    Ok((pid, identity.created_at.floor() as i64))
}

/// A hub whose `SESSION` is an active terminal session owned by the CLI `pid` started at
/// `start` (seconds), as `terminal_context` records it.
fn seat_hub(pid: u32, start: i64) -> Result<Hub> {
    let hub = active_hub()?;
    sql(
        &hub,
        "UPDATE sessions SET session_type = 'terminal', terminal_context =
             jsonb_build_object('parent_pid', $1::bigint, 'parent_create_time', $2::bigint)
         WHERE id = $3::text::uuid",
        &[&i64::from(pid), &start, &SESSION],
    )?;
    Ok(hub)
}

/// A hook process whose parent is the CLI `pid` started at `start` (chain.rs `hook_of`).
fn hook_of(pid: u32, start: i64) -> VerifiedSocketPeer {
    let start = ProcessStart::from_unix_micros(start * 1_000_000);
    VerifiedSocketPeer::new(
        HOOK_PID,
        start,
        Some(PeerClaimant::Cli {
            parent_pid: pid,
            cli_pid: pid,
            start,
        }),
    )
}

/// A SessionEnd of `SESSION` from `peer`, sent with the hub's API key.
fn session_end(hub: &Hub, peer: Option<VerifiedSocketPeer>) -> Delivery {
    let input = json!({
        "session_id": EXTERNAL,
        "cwd": hub.project_dir,
        "machine_id": HUB,
        "hook_event_name": "SessionEnd",
        "reason": "other",
    });
    Delivery::claude("session-end", EpochScope::Local, input)
        .header(SESSION)
        .hub_key()
        .peer(peer)
}

/// The status and `terminal_context` the hub stores for `SESSION`.
fn seat_row(hub: &Hub) -> Result<(Option<String>, Option<String>)> {
    let row = connect_readwrite_without_grant(hub.database.url())?.query_one(
        "SELECT status, terminal_context::text FROM sessions WHERE id = $1::text::uuid",
        &[&SESSION],
    )?;
    Ok((row.try_get(0)?, row.try_get(1)?))
}

/// B6b (FAIL at RED: the door's terminal checks are `UnboundTerminal`, which takes no recorded
/// process for live). A SessionEnd for a terminal session whose recorded CLI is still running,
/// sent by a process that is not that CLI's seat, is acknowledged and ignored: no rule pass,
/// and the row keeps its status and owner (py hooks/agent_run_ingress.py:33,
/// terminal_ownership.py:130-145 `recorded_process_is_alive`, terminal_context.py:118; Rust
/// gingress lookup.rs:198-206 `SkipLiveCli`, preparation.rs:350-353).
#[test]
fn a_live_off_seat_cli_session_end_is_ignored_with_no_effects() -> Result<()> {
    let (pid, start) = live_process()?;
    let hub = seat_hub(pid, start)?;
    let before = seat_row(&hub)?;
    let pass = Recorder::new(allow);
    // The daemon's own process proves no CLI, so it is not the recorded seat.
    let delivery = session_end(
        &hub,
        Some(VerifiedSocketPeer::new(
            std::process::id(),
            ProcessStart::from_unix_micros(0),
            None,
        )),
    );

    let outcome = ok(run(
        &door(&hub, &pass, &ActivityPulse::default())?,
        &delivery,
    )?)?;

    assert_eq!(pass.seen(), None, "an ignored end runs no rule pass");
    assert_eq!(
        outcome.response,
        claude_render_for("session-end", HookResponse::default()),
        "the ignored end is acknowledged"
    );
    assert_eq!(
        seat_row(&hub)?,
        before,
        "the row keeps its status and owner"
    );
    Ok(())
}

/// B6c (PASS guard). The same SessionEnd sent from the recorded CLI's own seat is not ignored:
/// it reaches the rule pass (py terminal_context.py:118 seat membership; Rust lookup.rs:203).
#[test]
fn a_same_seat_session_end_is_not_ignored() -> Result<()> {
    let (pid, start) = live_process()?;
    let hub = seat_hub(pid, start)?;
    let pass = Recorder::new(allow);

    let _ = run(
        &door(&hub, &pass, &ActivityPulse::default())?,
        &session_end(&hub, Some(hook_of(pid, start))),
    )?;

    ensure!(pass.seen().is_some(), "the seat's own end reaches the pass");
    Ok(())
}

/// B6d (PASS guard). A SessionEnd for a row whose recorded CLI start time no running process has
/// (a reused pid) is not ignored, whoever sends it: the recorded process is not alive (py
/// terminal_ownership.py:130-145, the one-second create-time tolerance; Rust birth.rs:43-48).
#[test]
fn a_stale_creation_time_session_end_is_not_ignored() -> Result<()> {
    let (pid, _) = live_process()?;
    let hub = seat_hub(pid, STALE_START)?;
    let pass = Recorder::new(allow);
    let delivery = session_end(
        &hub,
        Some(VerifiedSocketPeer::new(
            std::process::id(),
            ProcessStart::from_unix_micros(0),
            None,
        )),
    );

    let _ = run(&door(&hub, &pass, &ActivityPulse::default())?, &delivery)?;

    ensure!(
        pass.seen().is_some(),
        "a stale owner's end reaches the pass"
    );
    Ok(())
}
