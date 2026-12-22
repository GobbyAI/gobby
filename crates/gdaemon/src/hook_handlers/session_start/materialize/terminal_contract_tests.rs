use std::sync::Mutex;

use gobby_workflows::event::{HookEventType, SessionSource};
use serde_json::json;

use super::native::{self, StartTerminalEffects, TerminalBindAttempt, TerminalBindOutcome};
use super::*;
use crate::hook_handlers::{session_start::admission::StartRowKind, test_support::event};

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

type BindTerminal<'a> = dyn Fn(&LifecycleRow, Option<&Map<String, Value>>, TerminalBindAttempt) -> TerminalBindOutcome
    + Sync
    + 'a;
type ExpireTerminal<'a> =
    dyn Fn(&LifecycleRow, Option<&Map<String, Value>>, TerminalBindOutcome) + Sync + 'a;

struct TerminalWitness<'a> {
    bind: &'a BindTerminal<'a>,
    expire: &'a ExpireTerminal<'a>,
}

impl StartTerminalEffects for TerminalWitness<'_> {
    fn bind<'a>(
        &'a self,
        row: &'a LifecycleRow,
        current: Option<&'a Map<String, Value>>,
        attempt: TerminalBindAttempt,
    ) -> BoxFut<'a, Result<TerminalBindOutcome, HandlerError>> {
        Box::pin(async move { Ok((self.bind)(row, current, attempt)) })
    }

    fn expire_stale<'a>(
        &'a self,
        row: &'a LifecycleRow,
        current: Option<&'a Map<String, Value>>,
        initial: TerminalBindOutcome,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async move {
            (self.expire)(row, current, initial);
            Ok(())
        })
    }

    fn record_clear_submit<'a>(
        &'a self,
        _: &'a LifecycleRow,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        panic!("the terminal witness does not clear a session")
    }
}

impl StartLifecyclePorts for TerminalWitness<'_> {
    fn derive_transcript<'a>(
        &'a self,
        _: &'a HookEvent,
        _: Option<&'a StartRow>,
        _: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, HandlerError>> {
        panic!("the terminal witness does not derive a transcript")
    }

    fn write<'a>(
        &'a self,
        _: &'a HookEvent,
        _: &'a LifecycleScope,
        _: SessionStartWrite<'a>,
        _: Option<&'a str>,
    ) -> BoxFut<'a, Result<StartWrite, HandlerError>> {
        panic!("the terminal witness has an already settled row")
    }

    fn read(&self, _: Uuid) -> BoxFut<'_, Result<Option<LifecycleRow>, HandlerError>> {
        panic!("the terminal witness has an already settled row")
    }

    fn bind_terminal<'a>(
        &'a self,
        event: &'a HookEvent,
        row: &'a LifecycleRow,
        retry: bool,
    ) -> BoxFut<'a, Result<TerminalBinding, HandlerError>> {
        Box::pin(native::bind_terminal(self, event, row, retry))
    }

    fn expire_terminal<'a>(
        &'a self,
        event: &'a HookEvent,
        row: &'a LifecycleRow,
        initial: TerminalBinding,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        native::expire_terminal(self, event, row, initial)
    }

    fn effect<'a>(
        &'a self,
        _: &'a HookEvent,
        _: &'a LifecycleRow,
        _: LifecycleEffect,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        panic!("the terminal witness only exercises bind and expiry")
    }
}

async fn run_terminal_start(
    event: &HookEvent,
    row: &mut LifecycleRow,
    bind: impl Fn(
        &LifecycleRow,
        Option<&Map<String, Value>>,
        TerminalBindAttempt,
    ) -> TerminalBindOutcome
    + Sync,
    expire: impl Fn(&LifecycleRow, Option<&Map<String, Value>>, TerminalBindOutcome) + Sync,
) -> anyhow::Result<()> {
    let terminal = TerminalWitness {
        bind: &bind,
        expire: &expire,
    };
    let initial = native::bind_terminal(&terminal, event, row, false).await?;
    expire_and_retry(event, row, initial, &terminal).await?;
    Ok(())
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
        admission: RowAdmission::Live,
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
