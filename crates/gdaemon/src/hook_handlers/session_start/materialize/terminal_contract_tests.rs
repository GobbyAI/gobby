use std::sync::Mutex;

use gobby_workflows::event::{HookEventType, SessionSource};
use serde_json::json;

use super::*;
use crate::hook_handlers::{session_start::admission::StartRowKind, test_support::event};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TerminalBindOutcome {
    Bound,
    HeldByAnother,
    NoCandidate,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TerminalBindAttempt {
    Initial,
    RetryAfterExpiry,
}

#[derive(Debug, Eq, PartialEq)]
enum TerminalCall {
    Bind(Uuid, Option<String>, TerminalBindAttempt),
    Expire(Uuid, Option<String>, TerminalBindOutcome),
}

fn pane(context: Option<&Map<String, Value>>) -> Option<String> {
    context?
        .get("gobby_terminal_id")?
        .as_str()
        .map(str::to_owned)
}

// GREEN replaces this unavailable test boundary with the dormant native adapter.
async fn run_terminal_start(
    _event: &HookEvent,
    _row: &mut LifecycleRow,
    _bind: impl Fn(
        &LifecycleRow,
        Option<&Map<String, Value>>,
        TerminalBindAttempt,
    ) -> TerminalBindOutcome,
    _expire: impl Fn(&LifecycleRow, Option<&Map<String, Value>>, TerminalBindOutcome),
) -> anyhow::Result<()> {
    anyhow::bail!("native SessionStart terminal adapter unavailable")
}

fn materialized() -> LifecycleRow {
    LifecycleRow {
        identity: StartRow {
            id: Uuid::from_u128(701),
            machine_id: Uuid::from_u128(702),
            project_id: Uuid::from_u128(703),
            external_id: "verified-session".into(),
            source: SessionSource::Codex,
            kind: StartRowKind::Terminal,
            status: Some("active".into()),
        },
        parent_id: None,
        agent_run_id: None,
        transcript_path: None,
        terminal_context: json!({"gobby_terminal_id": "previous-terminal", "tty": "/dev/previous"})
            .as_object()
            .cloned(),
    }
}

#[tokio::test]
async fn terminal_adapter_passes_current_context_and_keeps_only_verified_terminal_ids()
-> anyhow::Result<()> {
    for (id_reported, initial, retry, expected_id) in [
        (
            true,
            TerminalBindOutcome::Bound,
            None,
            Some("previous-terminal"),
        ),
        (
            true,
            TerminalBindOutcome::HeldByAnother,
            Some(TerminalBindOutcome::Bound),
            Some("previous-terminal"),
        ),
        (true, TerminalBindOutcome::NoCandidate, None, None),
        (
            true,
            TerminalBindOutcome::HeldByAnother,
            Some(TerminalBindOutcome::NoCandidate),
            None,
        ),
        (
            false,
            TerminalBindOutcome::NoCandidate,
            None,
            Some("previous-terminal"),
        ),
    ] {
        let mut event = event(HookEventType::SessionStart);
        let current = id_reported.then(|| "current-terminal".to_owned());
        let mut context = Map::new();
        context.insert("tty".into(), json!("/dev/current"));
        if let Some(id) = &current {
            context.insert("gobby_terminal_id".into(), json!(id));
        }
        event
            .data
            .insert("terminal_context".into(), Value::Object(context));
        let mut row = materialized();
        let id = row.identity.id;
        let calls = Mutex::new(Vec::new());
        run_terminal_start(
            &event,
            &mut row,
            |row, context, attempt| {
                calls.lock().unwrap().push(TerminalCall::Bind(
                    row.identity.id,
                    pane(context),
                    attempt,
                ));
                match attempt {
                    TerminalBindAttempt::Initial => initial,
                    TerminalBindAttempt::RetryAfterExpiry => retry.expect("unexpected retry"),
                }
            },
            |row, context, outcome| {
                calls.lock().unwrap().push(TerminalCall::Expire(
                    row.identity.id,
                    pane(context),
                    outcome,
                ));
            },
        )
        .await?;
        let mut expected = vec![
            TerminalCall::Bind(id, current.clone(), TerminalBindAttempt::Initial),
            TerminalCall::Expire(id, current.clone(), initial),
        ];
        if retry.is_some() {
            expected.push(TerminalCall::Bind(
                id,
                current,
                TerminalBindAttempt::RetryAfterExpiry,
            ));
        }
        assert_eq!(calls.into_inner().unwrap(), expected);
        assert_eq!(pane(row.terminal_context.as_ref()).as_deref(), expected_id);
        assert_eq!(
            row.terminal_context.as_ref().unwrap()["tty"],
            "/dev/previous"
        );
    }
    Ok(())
}
