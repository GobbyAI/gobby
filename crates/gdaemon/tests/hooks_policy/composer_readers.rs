//! A rule reads the state of a target session's composer, in the hook pass and in the gateway pass.

use super::*;
use crate::hook_execution::NODE_PROJECT;
use gobby_sessions::hook_rows::HookRows;
use gobby_sessions::mutate::StatusSink;
use gobby_terminals::composer_ledger::{
    BlockReason, ComposerLedger, EditSummary, HostEvent, InputEffect,
};
use gobby_terminals::repository::session_binding::{BindOutcome, bind_session};
use gobby_terminals::repository::{self, Backend, Ownership, State, Terminal};
use gobby_terminals::write::{Kind, Origin, Step};

const EPOCH: &str = "fixture-host-epoch";
const STATES: [&str; 4] = ["empty", "draft", "held", "unknown"];

/// What the ledger knows about a target's terminal.
#[derive(Clone, Copy)]
enum Composer {
    Empty,
    Draft,
    Held,
    Blocked,
    Untracked,
}

/// How a target session is tied to its terminal.
#[derive(Clone, Copy)]
enum Tie {
    Bound,
    /// Only the session's stored terminal context names the terminal.
    Context,
    /// The terminal is live and names no session.
    Absent,
}

struct Target {
    name: &'static str,
    project: &'static str,
    tie: Tie,
    composer: Composer,
    /// The state the rule reads; `None` when it reads no terminal at all.
    read: Option<&'static str>,
}

const fn target(
    name: &'static str,
    project: &'static str,
    tie: Tie,
    composer: Composer,
    read: Option<&'static str>,
) -> Target {
    Target {
        name,
        project,
        tie,
        composer,
        read,
    }
}

const TARGETS: [Target; 8] = [
    target("empty", PROJECT, Tie::Bound, Composer::Empty, Some("empty")),
    target("draft", PROJECT, Tie::Bound, Composer::Draft, Some("draft")),
    target("held", PROJECT, Tie::Bound, Composer::Held, Some("held")),
    target(
        "blocked",
        PROJECT,
        Tie::Bound,
        Composer::Blocked,
        Some("unknown"),
    ),
    target(
        "untracked",
        PROJECT,
        Tie::Bound,
        Composer::Untracked,
        Some("unknown"),
    ),
    target(
        "named in the context",
        PROJECT,
        Tie::Context,
        Composer::Draft,
        Some("draft"),
    ),
    target("no terminal", PROJECT, Tie::Absent, Composer::Draft, None),
    target(
        "other project",
        NODE_PROJECT,
        Tie::Bound,
        Composer::Draft,
        Some("draft"),
    ),
];

fn session_id(index: usize) -> Uuid {
    Uuid::from_u128(0x5e55_0000 + index as u128)
}

fn terminal(index: usize, project: Uuid) -> Result<Terminal> {
    let now = Utc::now();
    let slot = format!("slot-{index}");
    Ok(Terminal {
        id: Uuid::from_u128(0x7e40_0000 + index as u128),
        backend: Backend::Native,
        ownership: Ownership::Gobby,
        state: State::Live,
        spawn_key: Some(format!("fixture-composer-{index}")),
        machine_id: uuid(HUB)?,
        project_id: project,
        session_id: None,
        agent_run_id: None,
        locator: Some(json!({"host_terminal_id": slot})),
        locator_key: Some(format!("native:{EPOCH}:{slot}")),
        title: None,
        host_epoch: Some(EPOCH.to_owned()),
        rows: Some(24),
        cols: Some(80),
        attempt_generation: 1,
        attempt_started_at: now,
        process: Some(json!({"host_terminal_id": slot, "pgid": 1234, "start_time": 123.25})),
        unresolved_writes: json!({}),
        automatic_write_quarantined_at: None,
        automatic_write_quarantine_action_key: None,
        created_at: now,
        updated_at: now,
        liveness_at: None,
    })
}

fn observe(ledger: &mut ComposerLedger, terminal: &str, composer: Composer, seq: u64) {
    if matches!(composer, Composer::Untracked) {
        return;
    }
    ledger.record_spawn(terminal, EPOCH);
    match composer {
        Composer::Empty | Composer::Untracked => {}
        Composer::Draft => ledger.observe_host_event(
            EPOCH,
            seq,
            HostEvent::Input {
                terminal_id: terminal,
                effect: InputEffect::Edit,
                interrupt: false,
                submit: None,
                edits: EditSummary::Unknown,
            },
            None,
            1.0,
        ),
        Composer::Held => {
            ledger.observe_write(
                terminal,
                Origin::Daemon,
                &Step {
                    kind: Kind::Text,
                    payload: "fixture daemon text".to_owned(),
                    submit: false,
                },
                true,
                1.0,
            );
        }
        Composer::Blocked => ledger.block(terminal, BlockReason::ProviderLimit),
    }
}

/// Stores the caller, every target with its terminal, and one rule per composer state that
/// refuses the call and names the state it read.
fn seeded(hub: &Hub) -> Result<Arc<tokio::sync::Mutex<ComposerLedger>>> {
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    for state in STATES {
        seed_rule(
            hub,
            &format!("fixture-composer-{state}"),
            10,
            json!({
                "event": "before_tool",
                "when": format!(
                    "session_composer_state(event.metadata.get('_platform_session_id'), \
                     tool_input.get('session_id')) == '{state}'"
                ),
                "effects": [{"type": "block", "reason": reason(state)}],
            }),
        )?;
    }
    for (index, target) in TARGETS.iter().enumerate() {
        hub.session(
            &session_id(index).to_string(),
            &format!("fixture-composer-target-{index}"),
            HUB,
            "codex",
            target.project,
        )?;
    }
    let mut ledger = ComposerLedger::default();
    let status: StatusSink = Arc::new(|_| {});
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let rows = HookRows::new(&hub.pool, &status, None, uuid(HUB)?);
        for (index, target) in TARGETS.iter().enumerate() {
            let project = uuid(target.project)?;
            let session = session_id(index);
            let terminal = terminal(index, project)?;
            hub.pool
                .transaction(None, async |tx| {
                    repository::insert(tx, &terminal).await?;
                    match target.tie {
                        Tie::Bound => {
                            let bound =
                                bind_session(tx, terminal.id, session, project, None).await?;
                            ensure!(
                                matches!(bound, BindOutcome::Bound { .. }),
                                "{}: the terminal did not bind",
                                target.name
                            );
                        }
                        Tie::Context => {
                            let context = Map::from_iter([(
                                "gobby_terminal_id".to_owned(),
                                json!(terminal.id.to_string()),
                            )]);
                            let row = rows
                                .replace_terminal_context_in(tx, session, &context)
                                .await?;
                            ensure!(row.is_some(), "{}: no session row", target.name);
                        }
                        Tie::Absent => {}
                    }
                    Ok::<_, anyhow::Error>(())
                })
                .await?;
            observe(
                &mut ledger,
                &terminal.id.to_string(),
                target.composer,
                index as u64 + 1,
            );
        }
        Ok::<_, anyhow::Error>(())
    })?;
    Ok(Arc::new(tokio::sync::Mutex::new(ledger)))
}

fn reason(state: &str) -> String {
    format!("The fixture target's composer reads {state}.")
}

/// The answer each target must give: the refusal that names its state, or none.
fn expected() -> Vec<(&'static str, Option<String>)> {
    TARGETS
        .iter()
        .map(|target| (target.name, target.read.map(reason)))
        .collect()
}

#[test]
fn hook_pass_reads_a_target_sessions_composer() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let composer = seeded(&hub)?;
    let passes = rule_pass(
        Arc::clone(&hub.pool),
        uuid(HUB)?,
        PolicySeams {
            composer: Some(composer),
            ..seams(&hub)
        },
    );
    let port = adapter_execution(context(
        &hub,
        &Arc::default(),
        &Arc::default(),
        passes.hook,
    )?);
    let mut answers = Vec::new();
    for (index, target) in TARGETS.iter().enumerate() {
        let delivery = Delivery::claude(
            "PreToolUse",
            EpochScope::Local,
            json!({
                "session_id": EXTERNAL,
                "cwd": hub.project_dir,
                "machine_id": HUB,
                "hook_event_name": "PreToolUse",
                "tool_name": "mcp__gobby__call_tool",
                "tool_input": {
                    "server_name": "fixture-server",
                    "tool_name": "fixture_send",
                    "arguments": {"session_id": session_id(index).to_string()},
                },
            }),
        )
        .header(SESSION);
        let outcome = run(&port, &delivery)?
            .map_err(|error| anyhow!("{}: the hook delivery failed: {error:?}", target.name))?;
        ensure!(
            outcome.evaluated,
            "{}: the hook did not evaluate",
            target.name
        );
        let output = outcome.response.get("hookSpecificOutput");
        let text = |key: &str| {
            output
                .and_then(|output| output.get(key))
                .and_then(Value::as_str)
        };
        let refused = text("permissionDecision") == Some("deny");
        answers.push((
            target.name,
            refused.then(|| named_state(text("permissionDecisionReason").unwrap_or_default())),
        ));
    }
    assert_eq!(answers, expected());
    Ok(())
}

#[test]
fn gateway_pass_reads_a_target_sessions_composer() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let composer = seeded(&hub)?;
    let passes = rule_pass(
        Arc::clone(&hub.pool),
        uuid(HUB)?,
        PolicySeams {
            composer: Some(composer),
            ..seams(&hub)
        },
    );
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let caller = CallContext::new(SESSION, Some(PROJECT.to_owned()));
    let mut answers = Vec::new();
    for (index, target) in TARGETS.iter().enumerate() {
        let call = CanonicalCall {
            server: "fixture-server".to_owned(),
            tool: "fixture_send".to_owned(),
            arguments: Map::from_iter([(
                "session_id".to_owned(),
                json!(session_id(index).to_string()),
            )]),
        };
        let answer = match runtime.block_on(passes.gateway.before(&caller, &call)) {
            Ok(PolicyOutcome::Allow) => None,
            Ok(PolicyOutcome::Deny(payload)) => Some(named_state(&payload.to_string())),
            other => return Err(anyhow!("{}: unexpected answer {other:?}", target.name)),
        };
        answers.push((target.name, answer));
    }
    assert_eq!(answers, expected());
    Ok(())
}

/// The fixture reason inside a refusal, or the whole refusal when it carries none.
fn named_state(refusal: &str) -> String {
    STATES
        .map(reason)
        .into_iter()
        .find(|reason| refusal.contains(reason.as_str()))
        .unwrap_or_else(|| refusal.to_owned())
}
