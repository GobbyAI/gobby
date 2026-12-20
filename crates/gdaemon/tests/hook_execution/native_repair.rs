//! Row 23 of plan 27005 (addendum 5244a): through the production door, a Codex terminal hook
//! runs the lanes' automatic terminal repair on its saved native seat. A Claude terminal hook
//! and a Codex SessionEnd run none.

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
    fn repair<'a>(&'a self, session: &'a SessionRow) -> BoxFut<'a, Result<(), DomainError>> {
        Box::pin(async move {
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(session.id);
            Ok(())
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

/// Row 23 (FAIL at RED: the lanes attach no automatic terminal repair, so the Codex prompt
/// repairs nothing). Each case runs on its own door, whose lanes carry a recording repair and
/// whose Codex observations port is the fixture's, so a Codex hook takes the Codex step. A
/// Codex terminal prompt asks it once, for its own session. A Claude terminal prompt and a
/// Codex SessionEnd never ask it. Every delivery is accepted.
#[test]
fn door_runs_native_repair_for_codex_terminal_only() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    terminal_seat(&hub, CODEX_SEAT, CODEX_EXTERNAL, "codex")?;
    terminal_seat(&hub, CLAUDE_SEAT, CLAUDE_EXTERNAL, "claude")?;
    let codex = (CODEX_SEAT, CODEX_EXTERNAL);
    let claude = (CLAUDE_SEAT, CLAUDE_EXTERNAL);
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
            ("claude prompt", true, Vec::new()),
            ("codex end", true, Vec::new()),
        ]
    );
    Ok(())
}
