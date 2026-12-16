use std::sync::{Arc, Mutex};

use anyhow::{Result, anyhow};
use chrono::{DateTime, Utc};
use gobby_core::postgres_pool::Pool;
use gobby_sessions::end_status::{EndDisposition, EndStatusOutcome, end_session_status_in};
use gobby_sessions::events::StatusEffects;
use gobby_sessions::hook_rows::HookMutationScope;
use gobby_sessions::mutate::StatusSink;
use uuid::Uuid;

mod support;

use support::{MACHINE, MARKER, PROJECT, SESSION, with_session};

const OTHER: Uuid = Uuid::from_u128(0x32000000000040008000000000000009);
const SCOPE: HookMutationScope = HookMutationScope {
    machine_id: MACHINE,
    project_id: PROJECT,
};
const STALE: &str = "2026-01-01T00:00:00Z";

fn record_effects() -> (Arc<Mutex<Vec<StatusEffects>>>, StatusSink) {
    let effects = Arc::new(Mutex::new(Vec::new()));
    let sink: StatusSink = {
        let effects = Arc::clone(&effects);
        Arc::new(move |effect| effects.lock().expect("end effects").push(effect))
    };
    (effects, sink)
}

/// The outcome's name and the row after the call: its status, whether the contested expiry
/// marker remains, whether `updated_at` moved, and each status effect's event and transition.
#[derive(Debug, PartialEq)]
struct Observed {
    outcome: &'static str,
    status: Option<String>,
    marker: bool,
    updated_at_moved: bool,
    effects: Vec<(&'static str, Option<String>)>,
}

fn outcome_name(outcome: &EndStatusOutcome) -> &'static str {
    match outcome {
        EndStatusOutcome::Applied(_) => "applied",
        EndStatusOutcome::Unchanged(_) => "unchanged",
        EndStatusOutcome::AlreadyTerminal => "already_terminal",
        EndStatusOutcome::AwaitingHandoff => "awaiting_handoff",
        EndStatusOutcome::NotFoundInScope => "not_found_in_scope",
    }
}

/// Puts the fixture row at `status` and `session_type`, with a stale `updated_at` and the
/// contested expiry marker present.
async fn reset(pool: &Pool, status: Option<&str>, session_type: &str) -> Result<()> {
    let stale: DateTime<Utc> = STALE.parse()?;
    pool.transaction(None, async |tx| -> Result<()> {
        tx.execute(
            "UPDATE sessions SET status = $2, session_type = $3, updated_at = $4 WHERE id = $1",
            &[&SESSION, &status, &session_type, &stale],
        )
        .await?;
        tx.execute(
            "UPDATE session_variables
             SET variables = variables || jsonb_build_object($2::text, '{\"cause\": \"terminal_drain\"}'::jsonb)
             WHERE session_id = $1",
            &[&SESSION, &MARKER],
        )
        .await?;
        Ok(())
    })
    .await
}

async fn end(
    pool: &Pool,
    session_id: Uuid,
    scope: HookMutationScope,
    disposition: EndDisposition,
) -> Result<Observed> {
    let (effects, sink) = record_effects();
    let outcome = pool
        .transaction(None, async |tx| -> Result<_> {
            Ok(end_session_status_in(tx, session_id, scope, disposition, sink).await?)
        })
        .await?;
    let stale: DateTime<Utc> = STALE.parse()?;
    let row = pool
        .transaction(None, async |tx| -> Result<_> {
            Ok(tx
                .query_one(
                    "SELECT s.status, s.updated_at, jsonb_exists(v.variables, $2::text)
                     FROM sessions s JOIN session_variables v ON v.session_id = s.id
                     WHERE s.id = $1",
                    &[&SESSION, &MARKER],
                )
                .await?)
        })
        .await?;
    let updated_at: DateTime<Utc> = row.try_get(1)?;
    let effects = effects
        .lock()
        .map_err(|_| anyhow!("end effects poisoned"))?
        .iter()
        .map(|effect| {
            assert_eq!(effect.session_id, SESSION);
            assert_eq!(effect.project_id, PROJECT);
            (
                effect.event,
                effect
                    .transition
                    .as_ref()
                    .map(|transition| transition.status.clone()),
            )
        })
        .collect();
    Ok(Observed {
        outcome: outcome_name(&outcome),
        status: row.try_get(0)?,
        marker: row.try_get(2)?,
        updated_at_moved: updated_at != stale,
        effects,
    })
}

fn observed(
    outcome: &'static str,
    status: Option<&str>,
    marker: bool,
    updated_at_moved: bool,
    effects: &[(&'static str, Option<&str>)],
) -> Observed {
    Observed {
        outcome,
        status: status.map(str::to_owned),
        marker,
        updated_at_moved,
        effects: effects
            .iter()
            .map(|(event, status)| (*event, status.map(str::to_owned)))
            .collect(),
    }
}

#[test]
fn end_status_follows_the_disposition_and_the_locked_row() -> Result<()> {
    use EndDisposition::{Compact, Idle, Ordinary, SpawnedClear};
    let applied = |status: &'static str, event: &'static str| {
        observed(
            "applied",
            Some(status),
            true,
            true,
            &[(event, Some(status))],
        )
    };
    let unchanged = |status: &'static str| {
        observed(
            "unchanged",
            Some(status),
            true,
            true,
            &[("session_updated", None)],
        )
    };
    let untouched =
        |outcome: &'static str, status: Option<&str>| observed(outcome, status, true, false, &[]);
    let cases: Vec<(Option<&str>, &str, EndDisposition, Observed)> = vec![
        (
            Some("active"),
            "terminal",
            Ordinary,
            applied("expired", "session_expired"),
        ),
        (
            Some("active"),
            "terminal",
            Compact,
            applied("awaiting_handoff", "session_updated"),
        ),
        (
            Some("active"),
            "terminal",
            Idle,
            applied("expired", "session_expired"),
        ),
        (
            Some("paused"),
            "terminal",
            Idle,
            applied("expired", "session_expired"),
        ),
        (
            Some("active"),
            "terminal",
            SpawnedClear,
            applied("expired", "session_expired"),
        ),
        (
            Some("active"),
            "web_chat",
            Idle,
            applied("idle", "session_updated"),
        ),
        (Some("idle"), "web_chat", Idle, unchanged("idle")),
        (Some("paused"), "web_chat", Idle, unchanged("paused")),
        (
            Some("interrupted"),
            "web_chat",
            Idle,
            unchanged("interrupted"),
        ),
        (
            Some("paused"),
            "web_chat",
            Ordinary,
            applied("expired", "session_expired"),
        ),
        (
            Some("awaiting_handoff"),
            "terminal",
            Ordinary,
            untouched("awaiting_handoff", Some("awaiting_handoff")),
        ),
        (
            Some("awaiting_handoff"),
            "web_chat",
            Idle,
            untouched("awaiting_handoff", Some("awaiting_handoff")),
        ),
        (
            Some("awaiting_handoff"),
            "terminal",
            Compact,
            unchanged("awaiting_handoff"),
        ),
        (
            Some("awaiting_handoff"),
            "terminal",
            SpawnedClear,
            applied("expired", "session_expired"),
        ),
        (
            Some("expired"),
            "terminal",
            Ordinary,
            untouched("already_terminal", Some("expired")),
        ),
        (
            Some("expired"),
            "terminal",
            Compact,
            untouched("already_terminal", Some("expired")),
        ),
        (
            Some("expired"),
            "web_chat",
            Idle,
            untouched("already_terminal", Some("expired")),
        ),
        (
            Some("deleted"),
            "terminal",
            SpawnedClear,
            untouched("already_terminal", Some("deleted")),
        ),
        (
            None,
            "terminal",
            Ordinary,
            untouched("not_found_in_scope", None),
        ),
    ];
    with_session("active", async |pool| {
        for (start, session_type, disposition, expected) in cases {
            reset(&pool, start, session_type).await?;
            let actual = end(&pool, SESSION, SCOPE, disposition).await?;
            assert_eq!(actual, expected, "{start:?} {session_type} {disposition:?}");
        }
        Ok(())
    })
}

#[test]
fn end_status_answers_not_found_outside_the_scope() -> Result<()> {
    let untouched = |status: &str| observed("not_found_in_scope", Some(status), true, false, &[]);
    let foreign_machine = HookMutationScope {
        machine_id: OTHER,
        project_id: PROJECT,
    };
    let foreign_project = HookMutationScope {
        machine_id: MACHINE,
        project_id: OTHER,
    };
    with_session("active", async |pool| {
        for (start, session_id, scope) in [
            ("active", SESSION, foreign_machine),
            ("active", SESSION, foreign_project),
            ("expired", SESSION, foreign_project),
            ("awaiting_handoff", SESSION, foreign_machine),
            ("active", OTHER, SCOPE),
        ] {
            reset(&pool, Some(start), "terminal").await?;
            let actual = end(&pool, session_id, scope, EndDisposition::SpawnedClear).await?;
            assert_eq!(actual, untouched(start), "{start} {session_id}");
        }
        Ok(())
    })
}

#[test]
fn end_status_effects_wait_for_the_callers_commit() -> Result<()> {
    with_session("active", async |pool| {
        let (effects, sink) = record_effects();
        let rollback = pool
            .transaction(None, async |tx| -> Result<()> {
                let outcome =
                    end_session_status_in(tx, SESSION, SCOPE, EndDisposition::Ordinary, sink)
                        .await?;
                assert_eq!(outcome_name(&outcome), "applied");
                assert!(effects.lock().map_err(|_| anyhow!("poisoned"))?.is_empty());
                Err(anyhow!("explicit caller rollback"))
            })
            .await;
        assert_eq!(
            rollback.unwrap_err().to_string(),
            "explicit caller rollback"
        );
        assert!(effects.lock().map_err(|_| anyhow!("poisoned"))?.is_empty());
        let status: Option<String> = pool
            .transaction(None, async |tx| -> Result<_> {
                Ok(tx
                    .query_one("SELECT status FROM sessions WHERE id = $1", &[&SESSION])
                    .await?
                    .try_get(0)?)
            })
            .await?;
        assert_eq!(status.as_deref(), Some("active"));
        Ok(())
    })
}
