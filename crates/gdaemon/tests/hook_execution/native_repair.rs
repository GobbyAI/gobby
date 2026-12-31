//! Automatic terminal repair through the production hook door.

use std::sync::{Arc, Mutex, PoisonError};

use anyhow::Result;
use gobby_core::domain_error::DomainError;
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::hook_execution::lanes::LaneOverrides;
use gobby_sessions::model::SessionRow;
use gobby_sessions::ports::AutomaticTerminalRepair;
use serde_json::json;
use uuid::Uuid;

use super::{
    Built, Delivery, HUB, Hub, PROJECT, Parts, Recorder, allow, binding, codex_port, hub_tool_call,
    run, uuid,
};

const CODEX_SEAT: &str = "61616161-2222-4333-8444-555555555555";
const CODEX_EXTERNAL: &str = "codex-seat-external";
const CLAUDE_SEAT: &str = "62626262-2222-4333-8444-555555555555";
const CLAUDE_EXTERNAL: &str = "claude-seat-external";
const BOUND_CLAUDE_SEAT: &str = "63636363-2222-4333-8444-555555555555";
const BOUND_CLAUDE_EXTERNAL: &str = "bound-claude-seat-external";

/// Records the id of each session the door asks it to repair.
#[derive(Default)]
struct RecordedRepair(Mutex<Vec<Uuid>>);

impl RecordedRepair {
    fn calls(&self) -> Vec<Uuid> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl AutomaticTerminalRepair for RecordedRepair {
    fn repair<'a>(
        &'a self,
        session: &'a SessionRow,
    ) -> BoxFut<'a, Result<Option<String>, DomainError>> {
        Box::pin(async move {
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(session.id);
            Ok(None)
        })
    }
}

/// Lanes whose automatic terminal repair is the recording one.
struct Repairing(Arc<RecordedRepair>);

impl LaneOverrides for Repairing {
    fn terminal_repair(&self) -> Option<Arc<dyn AutomaticTerminalRepair>> {
        Some(self.0.clone())
    }
}

/// Stores `id` as an active terminal session of `source` on the hub, in the fixture project.
fn terminal_seat(hub: &Hub, id: &str, external: &str, source: &str) -> Result<()> {
    hub.session(id, external, HUB, source, PROJECT)?;
    connect_readwrite_without_grant(hub.database.url())?.execute(
        "UPDATE sessions SET status = 'active', session_type = 'terminal'
         WHERE id = $1::text::uuid",
        &[&id],
    )?;
    Ok(())
}

/// A local `event_name` hook from `source`, bound to `session` by its header.
fn hook(
    hub: &Hub,
    source: &'static str,
    hook_type: &'static str,
    event_name: &str,
    (session, external): (&str, &str),
) -> Delivery {
    let mut input = hub_tool_call(&hub.project_dir);
    input["session_id"] = json!(external);
    input["hook_event_name"] = json!(event_name);
    input["prompt"] = json!("hello");
    Delivery::claude(hook_type, EpochScope::Local, input)
        .source(source)
        .header(session)
}

/// Terminal prompts ask the repair service for their own session when eligible. A Claude
/// session with a durable holder and a Codex SessionEnd skip that service.
#[test]
fn door_routes_native_repair_for_codex_and_unbound_claude() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    terminal_seat(&hub, CODEX_SEAT, CODEX_EXTERNAL, "codex")?;
    terminal_seat(&hub, CLAUDE_SEAT, CLAUDE_EXTERNAL, "claude")?;
    terminal_seat(&hub, BOUND_CLAUDE_SEAT, BOUND_CLAUDE_EXTERNAL, "claude")?;
    connect_readwrite_without_grant(hub.database.url())?.batch_execute(&format!(
        "INSERT INTO terminals
             (id, backend, ownership, state, spawn_key, machine_id, project_id, session_id)
         VALUES ('64646464-2222-4333-8444-555555555555', 'native', 'gobby', 'pending',
                 'bound-claude', '{HUB}', '{PROJECT}', '{BOUND_CLAUDE_SEAT}');"
    ))?;
    let codex = (CODEX_SEAT, CODEX_EXTERNAL);
    let claude = (CLAUDE_SEAT, CLAUDE_EXTERNAL);
    let bound_claude = (BOUND_CLAUDE_SEAT, BOUND_CLAUDE_EXTERNAL);
    let cases = [
        (
            "codex prompt",
            hook(&hub, "codex", "UserPromptSubmit", "UserPromptSubmit", codex),
        ),
        (
            "claude prompt",
            hook(
                &hub,
                "claude",
                "user-prompt-submit",
                "UserPromptSubmit",
                claude,
            ),
        ),
        (
            "bound claude prompt",
            hook(
                &hub,
                "claude",
                "user-prompt-submit",
                "UserPromptSubmit",
                bound_claude,
            ),
        ),
        (
            "codex end",
            hook(&hub, "codex", "SessionEnd", "SessionEnd", codex),
        ),
    ];
    let mut seen = Vec::new();
    for (case, delivery) in &cases {
        let repair = Arc::new(RecordedRepair::default());
        let pass = Recorder::new(allow);
        let built: Built = Arc::default();
        let door = binding(
            &hub,
            Parts {
                codex: Some(codex_port(&built)),
                lanes: Some(Arc::new(Repairing(Arc::clone(&repair)))),
                ..Parts::with(&pass)
            },
        );
        let accepted = run(&door, delivery)?.is_ok();
        seen.push((*case, accepted, repair.calls()));
    }
    assert_eq!(
        seen,
        [
            ("codex prompt", true, vec![uuid(CODEX_SEAT)?]),
            ("claude prompt", true, vec![uuid(CLAUDE_SEAT)?]),
            ("bound claude prompt", true, Vec::new()),
            ("codex end", true, Vec::new()),
        ]
    );
    Ok(())
}
