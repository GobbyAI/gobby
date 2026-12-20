//! Rows for keying the inherited-TTY subagent count by tool call id (#27021 D3). A replay of the
//! counting tool call after the subagent ended counts nothing; a new call counts.
//!
//! Python counterpart: `_ensure_bound_grok_native_subagent` (src/gobby/hooks/event_handlers/
//! _agent.py:110) adjusts the counter through `adjust_counter_and_derive_boolean`
//! (src/gobby/workflows/state_manager.py:663) on every delivery, so Python's replay after the
//! subagent ended counts again (python-differences row A2).

mod support;

use anyhow::Result;
use gobby_core::postgres_pool::Pool;
use gobby_sessions::inherited_tty_subagent::{InheritedTtyCount, count_inherited_tty_subagent};
use serde_json::{Value, json};
use support::{MACHINE, PROJECT, SESSION, with_session};
use uuid::Uuid;

const CALL: &str = "grok-call-1";
const OTHER: Uuid = Uuid::from_u128(0x32000000000040008000000000000021);

const COUNTED_ONE: InheritedTtyCount = InheritedTtyCount::Counted {
    subagent_count: 1,
    is_subagent: true,
};

/// The subagent ended: its counter and flag go back to zero; other variables stay.
async fn end(pool: &Pool, session: Uuid) -> Result<()> {
    pool.get()
        .await?
        .execute(
            "UPDATE session_variables
             SET variables = variables || '{\"subagent_count\": 0, \"is_subagent\": false}'::jsonb
             WHERE session_id = $1",
            &[&session],
        )
        .await?;
    Ok(())
}

/// The session's stored counter and flag.
async fn counters(pool: &Pool, session: Uuid) -> Result<(Value, Value)> {
    let row = pool
        .get()
        .await?
        .query_opt(
            "SELECT variables FROM session_variables WHERE session_id = $1",
            &[&session],
        )
        .await?;
    let variables: Value = row.map(|row| row.get(0)).unwrap_or(Value::Null);
    Ok((
        variables["subagent_count"].clone(),
        variables["is_subagent"].clone(),
    ))
}

async fn count(pool: &Pool, session: Uuid, call: Option<&str>) -> Option<InheritedTtyCount> {
    count_inherited_tty_subagent(pool, session, call).await.ok()
}

/// R4. Count, end the subagent, then replay the counting call: nothing is counted and the ended
/// counters stay. A new call id counts. R5: the first call id, never counted, counts once.
#[test]
fn a_replay_after_the_subagent_ended_counts_nothing() -> Result<()> {
    with_session("active", async |pool| {
        assert_eq!(
            count(&pool, SESSION, Some(CALL)).await,
            Some(COUNTED_ONE),
            "R5 guard"
        );
        end(&pool, SESSION).await?;

        let replay = count(&pool, SESSION, Some(CALL)).await;

        assert_eq!(
            (replay, counters(&pool, SESSION).await?),
            (
                Some(InheritedTtyCount::AlreadyActive),
                (json!(0), json!(false))
            ),
            "the replay of {CALL} after the subagent ended counted again"
        );
        assert_eq!(
            count(&pool, SESSION, Some("grok-call-2")).await,
            Some(COUNTED_ONE),
            "a new call id counts"
        );
        Ok(())
    })
}

/// R4 guard. Without a call id (the agent lane's caller) every count after an end counts, as in
/// Python.
#[test]
fn a_count_without_a_call_id_counts_after_each_end() -> Result<()> {
    with_session("active", async |pool| {
        assert_eq!(count(&pool, SESSION, None).await, Some(COUNTED_ONE));
        end(&pool, SESSION).await?;
        assert_eq!(count(&pool, SESSION, None).await, Some(COUNTED_ONE));
        assert_eq!(counters(&pool, SESSION).await?, (json!(1), json!(true)));
        Ok(())
    })
}

/// S2 (23402). Another session that counted the same call id suppresses nothing here.
#[test]
fn another_sessions_counted_call_id_suppresses_nothing() -> Result<()> {
    with_session("active", async |pool| {
        pool.get()
            .await?
            .execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num,
                     status)
                 VALUES ($1, 'other-session', $2, 'grok', $3, 10, 'active')",
                &[&OTHER, &MACHINE, &PROJECT],
            )
            .await?;
        assert_eq!(count(&pool, OTHER, Some(CALL)).await, Some(COUNTED_ONE));
        end(&pool, OTHER).await?;

        assert_eq!(
            count(&pool, SESSION, Some(CALL)).await,
            Some(COUNTED_ONE),
            "{OTHER}'s count of {CALL} suppressed this session's"
        );
        Ok(())
    })
}
