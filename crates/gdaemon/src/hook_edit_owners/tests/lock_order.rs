//! An edit hook holds the session rows it marks until it commits. A foreign key check on the
//! same rows, taken in the opposite order, must not deadlock with it.

use std::future::Future;

use gobby_core::session_variables::advisory_lock_keys;
use tokio_postgres::{Client, Transaction, error::SqlState};

use super::*;

const PEER: Uuid = Uuid::from_u128(20509);
const LIMIT: Duration = Duration::from_secs(10);

/// Waits until another connection waits for a lock that `blocker` holds.
pub(super) async fn blocks_another(blocker: &Transaction<'_>) -> Result<()> {
    while blocker
        .query_opt(
            "SELECT pid FROM pg_locks
             WHERE NOT granted AND pg_backend_pid() = ANY(pg_blocking_pids(pid)) LIMIT 1",
            &[],
        )
        .await?
        .is_none()
    {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    Ok(())
}

/// Runs `hook` until it ends or waits for `other`, then runs `finish` beside it. Returns the
/// SQLSTATE of each side that PostgreSQL refused.
async fn race(
    other: Transaction<'_>,
    hook: impl Future<Output = Result<()>>,
    finish: impl AsyncFnOnce(&Transaction<'_>) -> Result<()>,
) -> Result<[Option<SqlState>; 2]> {
    tokio::pin!(hook);
    let (hook, other) = tokio::time::timeout(LIMIT, async {
        let ended = tokio::select! {
            ended = &mut hook => Some(ended),
            waits = blocks_another(&other) => {
                waits?;
                None
            }
        };
        let finish = async {
            finish(&other).await?;
            Ok(other.commit().await?)
        };
        anyhow::Ok(match ended {
            Some(ended) => (ended, finish.await),
            None => tokio::join!(hook, finish),
        })
    })
    .await
    .context("the hook and the other transaction did not end")??;
    Ok([refusal(hook)?, refusal(other)?])
}

fn refusal(result: Result<()>) -> Result<Option<SqlState>> {
    let Err(error) = result else { return Ok(None) };
    let code = error.chain().find_map(|cause| {
        cause
            .downcast_ref::<tokio_postgres::Error>()
            .and_then(tokio_postgres::Error::code)
            .cloned()
    });
    code.map(Some).ok_or(error)
}

/// A fixture whose sibling session has a current call in the checkout the hook edits.
async fn contended() -> Result<(Fixture, String)> {
    let fixture = Fixture::new().await?;
    let key = format!("edit:sibling:{}", fixture.root());
    fixture
        .seed(
            SIBLING,
            &json!({(CALLS): {(&key): call_entry(fixture.root())}}),
        )
        .await?;
    Ok((fixture, key))
}

async fn run_hook(fixture: &Fixture, kind: HookEventType) -> Result<()> {
    let owner = HookEditOwner::new(Arc::clone(&fixture.pool), || UnavailableNode, None);
    let event = legacy_edit(kind, &fixture.worktree, "call", "one.rs");
    match kind {
        HookEventType::BeforeTool => Ok(owner.reserve_edit_path(fixture.scope(), &event).await?),
        _ => {
            owner
                .release_worktree_edit_calls(fixture.scope(), &event)
                .await
        }
    }
}

/// The message insert the daemon runs: a foreign key check on the sender and the recipient.
async fn send(tx: &Transaction<'_>, recipient: Uuid) -> Result<()> {
    tx.execute(
        "INSERT INTO inter_session_messages
         (id, from_session, to_session, content, priority, sent_at, message_type, metadata_json)
         VALUES (gen_random_uuid(), $1, $2, 'fixture', 'normal', NOW(), 'message', NULL)
         ON CONFLICT (id) DO NOTHING",
        &[&SIBLING, &recipient],
    )
    .await?;
    Ok(())
}

async fn race_with_messages(kind: HookEventType) -> Result<()> {
    let (fixture, key) = contended().await?;
    if kind == HookEventType::AfterTool {
        let own = format!("edit:call:{}", fixture.root());
        fixture
            .seed(
                SESSION,
                &json!({(CALLS): {(own): call_entry(fixture.root())}}),
            )
            .await?;
    }
    let mut client = fixture.pool.get().await?;
    client
        .execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
             VALUES ($1, 'message-peer', $2, 'codex', $3, 3, 'active')",
            &[&PEER, &HUB, &PROJECT],
        )
        .await?;
    let messages = Client::transaction(&mut client).await?;
    // Holds the sibling's row. The hook holds its own row, then wants the sibling's.
    send(&messages, PEER).await?;
    let refused = race(messages, run_hook(&fixture, kind), async |tx| {
        send(tx, SESSION).await
    })
    .await?;
    assert_eq!(refused, [None, None], "[hook, messages]");
    assert_eq!(
        fixture.variables(SIBLING).await?[CALLS][&key]["overlapped"],
        true
    );
    Ok(())
}

#[tokio::test]
async fn a_reservation_does_not_deadlock_with_message_inserts() -> Result<()> {
    race_with_messages(HookEventType::BeforeTool).await
}

#[tokio::test]
async fn a_release_does_not_deadlock_with_message_inserts() -> Result<()> {
    race_with_messages(HookEventType::AfterTool).await
}

#[tokio::test]
async fn a_reservation_does_not_deadlock_with_a_task_claim() -> Result<()> {
    let (fixture, key) = contended().await?;
    let mut client = fixture.pool.get().await?;
    let claim = Client::transaction(&mut client).await?;
    // The claimant's foreign key check comes before the claim takes the variable lock.
    claim
        .execute(
            "UPDATE tasks SET claimed_by_session_id = $2 WHERE id = $1",
            &[&OTHER_TASK, &SIBLING],
        )
        .await?;
    let refused = race(
        claim,
        run_hook(&fixture, HookEventType::BeforeTool),
        async |tx| {
            for key in advisory_lock_keys(&SessionVariableMutation {
                session_id: SIBLING,
            }) {
                tx.execute("SELECT pg_advisory_xact_lock(hashtext($1))", &[&key])
                    .await?;
            }
            Ok(())
        },
    )
    .await?;
    assert_eq!(refused, [None, None], "[hook, claim]");
    assert_eq!(
        fixture.variables(SIBLING).await?[CALLS][&key]["overlapped"],
        true
    );
    Ok(())
}

#[tokio::test]
async fn a_reservation_still_holds_off_an_update_of_a_marked_session() -> Result<()> {
    let (fixture, _) = contended().await?;
    let mut client = fixture.pool.get().await?;
    let variables = Client::transaction(&mut client).await?;
    // Stops the hook at its variable write, after it takes the sibling's session row.
    variables
        .execute(
            "SELECT 1 FROM session_variables WHERE session_id = $1 FOR UPDATE",
            &[&SIBLING],
        )
        .await?;
    let mut updated = None;
    let refused = race(
        variables,
        run_hook(&fixture, HookEventType::BeforeTool),
        async |_| {
            let mut client = fixture.pool.get().await?;
            let update = client.transaction().await?;
            update
                .batch_execute("SET LOCAL lock_timeout = '1s'")
                .await?;
            updated = update
                .execute(
                    "UPDATE sessions SET status = 'waiting' WHERE id = $1",
                    &[&SIBLING],
                )
                .await
                .err();
            Ok(())
        },
    )
    .await?;
    assert_eq!(refused, [None, None], "[hook, variables]");
    assert_eq!(
        updated.as_ref().and_then(tokio_postgres::Error::code),
        Some(&SqlState::LOCK_NOT_AVAILABLE)
    );
    Ok(())
}
