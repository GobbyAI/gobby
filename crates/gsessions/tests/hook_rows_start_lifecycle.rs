#[path = "hook_rows_start_lifecycle/clear_locks.rs"]
mod clear_locks;
#[path = "hook_rows_start_lifecycle/ghost_locks.rs"]
mod ghost_locks;
mod support;

use std::sync::Arc;

use anyhow::Result;
use gobby_core::{
    domain_error::DomainError,
    postgres_pool::{Pool, TransactionError},
    route_family::BoxFut,
};
use gobby_sessions::clear_lineage::{
    ClearSuccessorClaims, VerifiedClearSuccessor, bind_verified_clear_successor,
};
use gobby_sessions::hook_rows::{
    CompactRecovery, CompactSelection, HookMutationScope, HookRows, HookStartRefresh,
    StartRefreshKind,
    start_refresh::{CompactRefresh, HookStartTarget, StartFact},
};
use gobby_sessions::model::SessionRow;
use gobby_sessions::mutate::StatusSink;
use gobby_tasks::write::claims::release_retired_session_claim;
use serde_json::{Value, json};
use support::{MACHINE, PROJECT, SESSION, with_session};
use uuid::Uuid;

const EXTERNAL: &str = "fixture-session";
const SUCCESSOR: Uuid = Uuid::from_u128(0x32000000000040008000000000000005);
const SCOPE: HookMutationScope = HookMutationScope {
    machine_id: MACHINE,
    project_id: PROJECT,
};

async fn set_up_terminal(pool: &Pool) -> Result<()> {
    let context = json!({"parent_pid": 73, "parent_create_time": 11, "tty": "/dev/fixture"});
    pool.transaction(None, async |tx| -> Result<_, TransactionError> {
        tx.execute(
            "UPDATE sessions SET session_type = 'terminal', terminal_context = $2
             WHERE id = $1",
            &[&SESSION, &context],
        )
        .await?;
        tx.execute(
            "UPDATE session_variables SET variables = variables || $2 WHERE session_id = $1",
            &[&SESSION, &json!({"handoff_source": "compact"})],
        )
        .await?;
        Ok(())
    })
    .await?;
    Ok(())
}

async fn snapshot(pool: &Pool) -> Result<Value> {
    Ok(pool
        .transaction(None, async |tx| -> Result<_, TransactionError> {
            let row = tx
                .query_one(
                    "SELECT jsonb_build_object('session', to_jsonb(s), 'variables', v.variables)
                     FROM sessions s JOIN session_variables v ON v.session_id = s.id
                     WHERE s.id = $1",
                    &[&SESSION],
                )
                .await?;
            Ok(row.try_get(0)?)
        })
        .await?)
}

async fn seed_aged_compact_session(pool: &Pool, hours: i32) -> Result<Value> {
    set_up_terminal(pool).await?;
    let ledger = json!({"/fixture": {"gone.rs": {"digest": null, "edited_at": 1.0}}});
    pool.transaction(None, async |tx| -> Result<_, TransactionError> {
        tx.execute(
            "UPDATE sessions SET updated_at = now() - make_interval(hours => $2) WHERE id = $1",
            &[&SESSION, &hours],
        )
        .await?;
        tx.execute(
            "UPDATE session_variables SET variables = variables || $2 WHERE session_id = $1",
            &[&SESSION, &json!({"session_unclaimed_edits": ledger})],
        )
        .await?;
        Ok(())
    })
    .await?;
    snapshot(pool).await
}

#[derive(Clone, Copy)]
struct RefreshTarget<'a> {
    scope: HookMutationScope,
    source: &'a str,
    external: &'a str,
    kind: &'a str,
}

const TARGET: RefreshTarget<'static> = RefreshTarget {
    scope: SCOPE,
    source: "codex",
    external: EXTERNAL,
    kind: "terminal",
};

async fn canonical_refresh(
    rows: &HookRows<'_>,
    target: RefreshTarget<'_>,
) -> Result<Option<SessionRow>> {
    Ok(rows
        .refresh_session_start(HookStartRefresh {
            target: start_target(target),
            accepted_transcript_path: None,
            kind: StartRefreshKind::CanonicalCompact,
        })
        .await?)
}

struct NoClaims;

impl ClearSuccessorClaims for NoClaims {
    fn release_if_owned(&self, _: Uuid, _: Uuid) -> BoxFut<'_, Result<bool, DomainError>> {
        panic!("the fixture predecessor has no claims to release")
    }
}

async fn verified_clear(
    pool: &Pool,
    predecessor_external: &str,
    status: &StatusSink,
) -> Result<Option<SessionRow>> {
    Ok(bind_verified_clear_successor(
        pool,
        VerifiedClearSuccessor {
            scope: SCOPE,
            source: TARGET.source,
            predecessor_id: SESSION,
            predecessor_external_id: predecessor_external,
            successor_id: SUCCESSOR,
            successor_external_id: "new-clear-thread",
        },
        &NoClaims,
        status,
    )
    .await?)
}

fn start_target(target: RefreshTarget<'_>) -> HookStartTarget<'_> {
    HookStartTarget {
        session_id: SESSION,
        scope: target.scope,
        source: target.source,
        external_id: target.external,
        session_type: target.kind,
    }
}

async fn prepare_index(rows: &HookRows<'_>) -> Result<()> {
    Ok(rows
        .settle_start_fact(start_target(TARGET), StartFact::IndexAvailable)
        .await?)
}

async fn restore_found_work_gate(rows: &HookRows<'_>) -> Result<()> {
    Ok(rows
        .settle_start_fact(start_target(TARGET), StartFact::RestoreFoundWork)
        .await?)
}

#[test]
fn canonical_start_refresh_preserves_every_mismatched_owner() -> Result<()> {
    with_session("expired", async |pool| {
        set_up_terminal(&pool).await?;
        let status: StatusSink = Arc::new(|_| {});
        let rows = HookRows::new(&pool, &status, None, MACHINE);
        let before = snapshot(&pool).await?;
        for (mismatch, target) in [
            (
                "machine",
                RefreshTarget {
                    scope: HookMutationScope {
                        machine_id: Uuid::nil(),
                        ..SCOPE
                    },
                    ..TARGET
                },
            ),
            (
                "project",
                RefreshTarget {
                    scope: HookMutationScope {
                        project_id: Uuid::nil(),
                        ..SCOPE
                    },
                    ..TARGET
                },
            ),
            (
                "source",
                RefreshTarget {
                    source: "droid",
                    ..TARGET
                },
            ),
            (
                "external ID",
                RefreshTarget {
                    external: "unverified-id",
                    ..TARGET
                },
            ),
            (
                "kind",
                RefreshTarget {
                    kind: "web_chat",
                    ..TARGET
                },
            ),
        ] {
            assert!(
                canonical_refresh(&rows, target).await?.is_none(),
                "{mismatch}"
            );
            assert_eq!(snapshot(&pool).await?, before, "{mismatch}");
        }
        assert_eq!(
            canonical_refresh(&rows, TARGET).await?.map(|row| row.id),
            Some(SESSION),
        );
        let after = snapshot(&pool).await?;
        assert_eq!(after["session"]["status"], "active");
        assert_eq!(after["session"]["external_id"], EXTERNAL);
        assert!(after["variables"].get("handoff_source").is_none());
        assert_eq!(after["variables"]["keep"], true);
        Ok(())
    })
}

/// R4 (S20): the row can go between its lookup and this write, which no hook can time.
#[test]
fn a_compact_start_names_a_row_that_is_gone_or_deleted() -> Result<()> {
    with_session("deleted", async |pool| {
        set_up_terminal(&pool).await?;
        let status: StatusSink = Arc::new(|_| {});
        let rows = HookRows::new(&pool, &status, None, MACHINE);
        let mut gone = start_target(TARGET);
        gone.session_id = SUCCESSOR;
        let before = snapshot(&pool).await?;
        let missing = rows.refresh_compact_start(gone, None).await?;
        assert_eq!(snapshot(&pool).await?, before, "the missing target");
        let created: bool = pool
            .transaction(None, async |tx| -> Result<_, TransactionError> {
                let row = tx
                    .query_one(
                        "SELECT EXISTS (SELECT 1 FROM sessions WHERE id = $1)
                             OR EXISTS (SELECT 1 FROM session_variables WHERE session_id = $1)",
                        &[&SUCCESSOR],
                    )
                    .await?;
                Ok(row.try_get(0)?)
            })
            .await?;
        assert!(!created, "the missing target stays absent");
        assert!(matches!(missing, CompactRefresh::NotFound), "{missing:?}");

        let deleted = rows
            .refresh_compact_start(start_target(TARGET), None)
            .await?;
        assert_eq!(snapshot(&pool).await?, before, "the deleted target");
        assert!(matches!(deleted, CompactRefresh::Deleted), "{deleted:?}");
        Ok(())
    })
}

async fn seed_unclaimed_edit_sibling(pool: &Pool) -> Result<Value> {
    let ledger = json!({"/fixture": {"gone.rs": {"digest": null, "edited_at": 1.0}}});
    pool.transaction(None, async |tx| -> Result<_, TransactionError> {
        tx.execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num,
                                   status, session_type, terminal_context, created_at, had_edits)
             SELECT $2, 'unclaimed-sibling', machine_id, source, project_id, seq_num + 1,
                    'active', 'terminal', terminal_context, created_at + INTERVAL '1 second', FALSE
             FROM sessions WHERE id = $1",
            &[&SESSION, &SUCCESSOR],
        )
        .await?;
        tx.execute(
            "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2)",
            &[&SUCCESSOR, &json!({"session_unclaimed_edits": ledger})],
        )
        .await?;
        Ok(())
    })
    .await?;
    Ok(ledger)
}

async fn assert_unclaimed_edit_sibling(pool: &Pool, ledger: &Value) -> Result<()> {
    let (status, had_edits, stored) = pool
        .transaction(None, async |tx| -> Result<_, TransactionError> {
            let row = tx
                .query_one(
                    "SELECT s.status, s.had_edits, v.variables -> 'session_unclaimed_edits'
                     FROM sessions s JOIN session_variables v ON v.session_id = s.id
                     WHERE s.id = $1",
                    &[&SUCCESSOR],
                )
                .await?;
            Ok((
                row.try_get::<_, String>(0)?,
                row.try_get::<_, bool>(1)?,
                row.try_get::<_, Value>(2)?,
            ))
        })
        .await?;
    assert_eq!(status, "active");
    assert!(!had_edits);
    assert_eq!(&stored, ledger);
    Ok(())
}

#[test]
fn a_compact_refresh_retains_an_unclaimed_edit_sibling() -> Result<()> {
    with_session("expired", async |pool| {
        set_up_terminal(&pool).await?;
        let ledger = seed_unclaimed_edit_sibling(&pool).await?;
        let before = snapshot(&pool).await?;
        let status: StatusSink = Arc::new(|_| {});
        let rows = HookRows::new(&pool, &status, None, MACHINE);

        let result = rows
            .refresh_compact_start(start_target(TARGET), None)
            .await?;

        assert!(
            matches!(result, CompactRefresh::Conflict),
            "ledger-only compact sibling must block refresh: {result:?}"
        );
        assert_eq!(snapshot(&pool).await?, before);
        assert_unclaimed_edit_sibling(&pool, &ledger).await
    })
}

#[test]
fn compact_recovery_retains_an_unclaimed_edit_sibling() -> Result<()> {
    with_session("awaiting_handoff", async |pool| {
        set_up_terminal(&pool).await?;
        let ledger = seed_unclaimed_edit_sibling(&pool).await?;
        let before = snapshot(&pool).await?;
        let context = before["session"]["terminal_context"]
            .as_object()
            .expect("fixture terminal context");
        let status: StatusSink = Arc::new(|_| {});
        let rows = HookRows::new(&pool, &status, None, MACHINE);

        let result = rows
            .recover_compact_in_scope(SESSION, SCOPE, TARGET.source, context)
            .await?;

        assert!(
            matches!(&result, CompactRecovery::Conflict(ids) if ids.as_slice() == [SUCCESSOR]),
            "ledger-only compact sibling must block recovery"
        );
        assert_eq!(snapshot(&pool).await?, before);
        assert_unclaimed_edit_sibling(&pool, &ledger).await
    })
}

#[test]
fn compact_recovery_refuses_a_marked_session_past_the_revival_horizon() -> Result<()> {
    with_session("expired", async |pool| {
        let before = seed_aged_compact_session(&pool, 25).await?;
        let context = before["session"]["terminal_context"]
            .as_object()
            .expect("fixture terminal context");
        let status: StatusSink = Arc::new(|_| {});
        let rows = HookRows::new(&pool, &status, None, MACHINE);

        let result = rows
            .recover_compact_in_scope(SESSION, SCOPE, TARGET.source, context)
            .await?;

        assert!(
            matches!(result, CompactRecovery::Changed),
            "stale compact recovery must refuse activation"
        );
        assert_eq!(snapshot(&pool).await?, before);
        Ok(())
    })
}

#[test]
fn compact_recovery_revives_a_marked_session_within_the_revival_horizon() -> Result<()> {
    with_session("expired", async |pool| {
        let before = seed_aged_compact_session(&pool, 23).await?;
        let context = before["session"]["terminal_context"]
            .as_object()
            .expect("fixture terminal context");
        let status: StatusSink = Arc::new(|_| {});
        let rows = HookRows::new(&pool, &status, None, MACHINE);

        let selected = rows
            .compact_preparation_row(MACHINE, PROJECT, TARGET.source, context)
            .await?;
        assert!(matches!(selected, CompactSelection::Candidate(row) if row.id == SESSION));
        let result = rows
            .recover_compact_in_scope(SESSION, SCOPE, TARGET.source, context)
            .await?;
        assert!(matches!(result, CompactRecovery::Recovered(external) if external == EXTERNAL));
        let after = snapshot(&pool).await?;
        assert_eq!(after["session"]["status"], "active");
        assert_eq!(after["variables"], before["variables"]);
        Ok(())
    })
}

#[test]
fn compact_preparation_misses_a_marked_session_past_the_revival_horizon() -> Result<()> {
    with_session("expired", async |pool| {
        let before = seed_aged_compact_session(&pool, 25).await?;
        let context = before["session"]["terminal_context"]
            .as_object()
            .expect("fixture terminal context");
        let status: StatusSink = Arc::new(|_| {});
        let rows = HookRows::new(&pool, &status, None, MACHINE);

        let selected = rows
            .compact_preparation_row(MACHINE, PROJECT, TARGET.source, context)
            .await?;

        assert!(
            matches!(selected, CompactSelection::Miss),
            "stale compact preparation must miss the marked row"
        );
        assert_eq!(snapshot(&pool).await?, before);
        Ok(())
    })
}

#[test]
fn canonical_compact_refresh_refuses_a_marked_session_past_the_revival_horizon() -> Result<()> {
    with_session("expired", async |pool| {
        let before = seed_aged_compact_session(&pool, 25).await?;
        let status: StatusSink = Arc::new(|_| {});
        let rows = HookRows::new(&pool, &status, None, MACHINE);

        let result = rows
            .refresh_compact_start(start_target(TARGET), None)
            .await?;

        assert!(
            matches!(result, CompactRefresh::Unreconciled),
            "stale canonical compact refresh must refuse activation"
        );
        assert_eq!(snapshot(&pool).await?, before);
        Ok(())
    })
}

#[test]
fn canonical_compact_refresh_revives_a_marked_session_within_the_revival_horizon() -> Result<()> {
    with_session("expired", async |pool| {
        let before = seed_aged_compact_session(&pool, 23).await?;
        let status: StatusSink = Arc::new(|_| {});
        let rows = HookRows::new(&pool, &status, None, MACHINE);

        let result = rows
            .refresh_compact_start(start_target(TARGET), None)
            .await?;

        assert!(matches!(result, CompactRefresh::Activated(row) if row.id == SESSION));
        let after = snapshot(&pool).await?;
        assert_eq!(after["session"]["status"], "active");
        let mut expected = before["variables"].clone();
        expected
            .as_object_mut()
            .expect("fixture session variables")
            .remove("handoff_source");
        assert_eq!(after["variables"], expected);
        Ok(())
    })
}

#[test]
fn verified_clear_refuses_a_changed_predecessor_before_retirement() -> Result<()> {
    with_session("active", async |pool| {
        set_up_terminal(&pool).await?;
        pool.transaction(None, async |tx| -> Result<_, TransactionError> {
            tx.execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num,
                     status, session_type, terminal_context)
                 SELECT $2, 'new-clear-thread', machine_id, source, project_id, 10,
                     'active', session_type, terminal_context FROM sessions WHERE id = $1",
                &[&SESSION, &SUCCESSOR],
            )
            .await?;
            Ok(())
        })
        .await?;
        let status: StatusSink = Arc::new(|_| {});
        let before = snapshot(&pool).await?;
        assert!(
            verified_clear(&pool, "stale-thread", &status)
                .await?
                .is_none()
        );
        assert_eq!(snapshot(&pool).await?, before);
        assert_eq!(
            verified_clear(&pool, EXTERNAL, &status)
                .await?
                .map(|row| row.id),
            Some(SESSION),
        );
        let after = snapshot(&pool).await?;
        assert_eq!(after["session"]["status"], "expired");
        assert_eq!(after["variables"]["fresh_session_retired"], true);
        assert_eq!(after["variables"]["keep"], true);
        Ok(())
    })
}

#[test]
fn retired_clear_releases_only_the_predecessors_open_claim() -> Result<()> {
    with_session("expired", async |pool| {
        let task_id = Uuid::new_v4();
        pool.transaction(None, async |tx| -> Result<_, TransactionError> {
            tx.execute(
                "INSERT INTO tasks (id, project_id, title, seq_num, claimed_by_session_id)
                 VALUES ($1, $2, 'fixture clear claim', 1, $3)",
                &[&task_id, &PROJECT, &SESSION],
            )
            .await?;
            Ok(())
        })
        .await?;
        assert!(!release_retired_session_claim(&pool, task_id, SESSION).await?);
        pool.transaction(None, async |tx| -> Result<_, TransactionError> {
            tx.execute(
                "UPDATE session_variables SET variables = variables || $2 WHERE session_id = $1",
                &[&SESSION, &json!({"fresh_session_retired": true})],
            )
            .await?;
            Ok(())
        })
        .await?;
        assert!(!release_retired_session_claim(&pool, task_id, SUCCESSOR).await?);
        assert!(release_retired_session_claim(&pool, task_id, SESSION).await?);
        assert!(!release_retired_session_claim(&pool, task_id, SESSION).await?);
        Ok(())
    })
}

#[test]
fn start_index_availability_uses_local_project_stats_and_latches_true() -> Result<()> {
    with_session("active", async |pool| {
        set_up_terminal(&pool).await?;
        let status: StatusSink = Arc::new(|_| {});
        let rows = HookRows::new(&pool, &status, None, MACHINE);
        let index_state = |total: i32| {
            let pool = &pool;
            async move {
                pool.transaction(None, async |tx| -> Result<_, TransactionError> {
                    tx.execute(
                        "INSERT INTO code_indexed_projects (id) VALUES ($1)
                         ON CONFLICT DO NOTHING",
                        &[&PROJECT],
                    )
                    .await?;
                    tx.execute(
                        "INSERT INTO code_indexed_project_states
                             (machine_id, project_id, root_path, total_symbols)
                         VALUES ($1, $2, '/fixture/project', $3)
                         ON CONFLICT (machine_id, project_id)
                         DO UPDATE SET total_symbols = EXCLUDED.total_symbols",
                        &[&MACHINE, &PROJECT, &total],
                    )
                    .await?;
                    Ok(())
                })
                .await
            }
        };
        prepare_index(&rows).await?;
        assert!(
            snapshot(&pool).await?["variables"]
                .get("code_index_available")
                .is_none()
        );
        index_state(4).await?;
        prepare_index(&rows).await?;
        assert_eq!(
            snapshot(&pool).await?["variables"]["code_index_available"],
            true
        );
        index_state(0).await?;
        prepare_index(&rows).await?;
        assert_eq!(
            snapshot(&pool).await?["variables"]["code_index_available"],
            true
        );
        Ok(())
    })
}

/// Marks the project indexed on this machine, with `total` symbols.
async fn indexed(pool: &Pool, total: i32) -> Result<()> {
    pool.transaction(None, async |tx| -> Result<_, TransactionError> {
        tx.execute(
            "INSERT INTO code_indexed_projects (id) VALUES ($1) ON CONFLICT DO NOTHING",
            &[&PROJECT],
        )
        .await?;
        tx.execute(
            "INSERT INTO code_indexed_project_states
                 (machine_id, project_id, root_path, total_symbols)
             VALUES ($1, $2, '/fixture/project', $3)",
            &[&MACHINE, &PROJECT, &total],
        )
        .await?;
        Ok(())
    })
    .await?;
    Ok(())
}

/// N1 (RED 5376, PASS guard). The ordinary `settle_start_fact` stays active-only: on an expired
/// row it writes nothing, though the fact it settles holds. Only the separate entry point for a
/// row the start accepted may settle an expired one (plan 5376/5377, K3). The active control
/// latches the same fact.
#[test]
fn start_fact_on_an_expired_row_writes_nothing() -> Result<()> {
    with_session("expired", async |pool| {
        set_up_terminal(&pool).await?;
        indexed(&pool, 4).await?;
        let status: StatusSink = Arc::new(|_| {});
        let rows = HookRows::new(&pool, &status, None, MACHINE);
        let before = snapshot(&pool).await?;
        prepare_index(&rows).await?;
        assert_eq!(snapshot(&pool).await?, before);

        pool.transaction(None, async |tx| -> Result<_, TransactionError> {
            tx.execute(
                "UPDATE sessions SET status = 'active' WHERE id = $1",
                &[&SESSION],
            )
            .await?;
            Ok(())
        })
        .await?;
        prepare_index(&rows).await?;
        assert_eq!(
            snapshot(&pool).await?["variables"]["code_index_available"],
            true,
            "the active control settles the fact"
        );
        Ok(())
    })
}

const ARM: &str = "_found_work_gate_armed_at";
const EARLIEST: &str = "2026-01-02T03:04:05+00:00";
const OLDER: &str = "2026-01-01T03:04:05+00:00";
const NEWER: &str = "2026-01-03T03:04:05+00:00";

async fn write_arm(pool: &Pool, arm: &str) -> Result<()> {
    pool.transaction(None, async |tx| -> Result<_, TransactionError> {
        tx.execute(
            "UPDATE session_variables SET variables = variables || $2 WHERE session_id = $1",
            &[&SESSION, &json!({(ARM): arm})],
        )
        .await?;
        Ok(())
    })
    .await?;
    Ok(())
}

#[test]
fn start_found_work_gate_uses_earliest_link_and_keeps_any_valid_latched_arm() -> Result<()> {
    with_session("active", async |pool| {
        set_up_terminal(&pool).await?;
        let status: StatusSink = Arc::new(|_| {});
        let rows = HookRows::new(&pool, &status, None, MACHINE);
        restore_found_work_gate(&rows).await?;
        assert!(snapshot(&pool).await?["variables"].get(ARM).is_none());
        let task = Uuid::new_v4();
        pool.transaction(None, async |tx| -> Result<_, TransactionError> {
            tx.execute(
                "INSERT INTO tasks (id, project_id, title, seq_num)
                 VALUES ($1, $2, 'fixture work', 1)",
                &[&task, &PROJECT],
            )
            .await?;
            tx.execute(
                "INSERT INTO session_tasks (session_id, task_id, action, created_at) VALUES
                   ($1, $2, 'closed', $3::text::timestamptz),
                   ($1, $2, 'claimed', $4::text::timestamptz),
                   ($1, $2, 'worked_on', $5::text::timestamptz)",
                &[&SESSION, &task, &EARLIEST, &NEWER, &OLDER],
            )
            .await?;
            Ok(())
        })
        .await?;
        for (existing, expected) in [("bad timestamp", EARLIEST), (OLDER, OLDER), (NEWER, NEWER)] {
            write_arm(&pool, existing).await?;
            restore_found_work_gate(&rows).await?;
            assert_eq!(snapshot(&pool).await?["variables"][ARM], expected);
        }
        pool.transaction(None, async |tx| -> Result<_, TransactionError> {
            tx.execute(
                "DELETE FROM session_tasks WHERE session_id = $1 AND action IN ('claimed', 'closed')",
                &[&SESSION],
            )
            .await?;
            Ok(())
        })
        .await?;
        restore_found_work_gate(&rows).await?;
        let after = snapshot(&pool).await?;
        assert_eq!(after["variables"].get(ARM), Some(&Value::Null));
        assert_eq!(after["variables"]["keep"], true);
        Ok(())
    })
}
