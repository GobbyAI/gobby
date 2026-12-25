//! An edit hook holds the session rows it marks until it commits. A foreign key check on the
//! same rows, taken in the opposite order, must not deadlock with it.

use std::future::Future;

use chrono::Utc;
use gobby_core::route_family::BoxFut;
use gobby_core::session_variables::advisory_lock_keys;
use gobby_sessions::compact_continuation::{SameTerminal, take_marker};
use gobby_sessions::hook_rows::HookMutationScope;
use tokio::sync::oneshot;
use tokio_postgres::{Client, Transaction, error::SqlState};

use super::*;

const PEER: Uuid = Uuid::from_u128(20509);
const LIMIT: Duration = Duration::from_secs(10);
const LOWER_EDIT_PEER: Uuid = Uuid::from_u128(20499);
const MARKER_GATE: Uuid = Uuid::from_u128(20500);
const TERMINAL_PID: u32 = 4000;

struct SharedTerminal;

impl SameTerminal for SharedTerminal {
    fn pid(&self) -> u32 {
        TERMINAL_PID
    }

    fn verifies<'a>(&'a self, stored: &'a Value) -> BoxFut<'a, bool> {
        Box::pin(async move { stored["parent_pid"] == TERMINAL_PID })
    }
}

async fn blocking_waiter(observer: &Transaction<'_>, blocker: i32) -> Result<i32> {
    loop {
        if let Some(row) = observer
            .query_opt(
                "SELECT pid FROM pg_locks WHERE NOT granted
                 AND $1 = ANY(pg_blocking_pids(pid)) LIMIT 1",
                &[&blocker],
            )
            .await?
        {
            return Ok(row.get(0));
        }
        // test-quality: allow SLEEP_IN_TEST -- bounded poll for a known backend's waiter
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn marker_over_edit_peers(
    kind: HookEventType,
    hook_first: bool,
) -> Result<[Option<SqlState>; 2]> {
    let fixture = Fixture::new().await?;
    let context = json!({"parent_pid": TERMINAL_PID});
    let mut client = fixture.pool.get().await?;
    for (id, external_id) in [
        (LOWER_EDIT_PEER, "low-edit-peer"),
        (MARKER_GATE, "marker-gate"),
    ] {
        client
            .execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id,
                                       status, session_type, terminal_context)
                 VALUES ($1, $2, $3, 'codex', $4, 'active', 'terminal', $5)",
                &[&id, &external_id, &HUB, &PROJECT, &context],
            )
            .await?;
    }
    client
        .execute(
            "UPDATE sessions SET terminal_context = $1, session_type = 'terminal' WHERE id = $2",
            &[&context, &SESSION],
        )
        .await?;
    let key = format!("edit:low-edit-peer:{}", fixture.root());
    fixture
        .seed(
            LOWER_EDIT_PEER,
            &json!({(CALLS): {(&key): call_entry(fixture.root())}}),
        )
        .await?;
    if kind == HookEventType::AfterTool {
        let own = format!("edit:call:{}", fixture.root());
        fixture
            .seed(
                SESSION,
                &json!({(CALLS): {(own): call_entry(fixture.root())}}),
            )
            .await?;
    }
    let gate = Client::transaction(&mut client).await?;
    gate.query_one(
        "SELECT id FROM sessions WHERE id = $1 FOR UPDATE",
        &[&MARKER_GATE],
    )
    .await?;
    let gate_pid: i32 = gate.query_one("SELECT pg_backend_pid()", &[]).await?.get(0);
    let (start_marker, marker_ready) = oneshot::channel();
    let (start_hook, hook_ready) = oneshot::channel();
    let proof = SharedTerminal;
    let marker = async {
        marker_ready.await?;
        take_marker(
            &fixture.pool,
            HookMutationScope {
                machine_id: HUB,
                project_id: PROJECT,
            },
            SESSION,
            "codex",
            "edit-owner",
            Some(&proof),
            Utc::now(),
        )
        .await?;
        Ok(())
    };
    let hook = async {
        hook_ready.await?;
        run_hook(&fixture, kind).await
    };
    let release = async {
        let marker_pid = if hook_first {
            // Park the hook before either path acquires session rows.
            let mut variable_client = fixture.pool.get().await?;
            let tx = Client::transaction(&mut variable_client).await?;
            for key in advisory_lock_keys(&SessionVariableMutation {
                session_id: SESSION,
            }) {
                tx.execute("SELECT pg_advisory_xact_lock(hashtext($1))", &[&key])
                    .await?;
            }
            let pid: i32 = tx.query_one("SELECT pg_backend_pid()", &[]).await?.get(0);
            start_hook.send(()).expect("hook still waiting to start");
            blocking_waiter(&gate, pid).await?;
            start_marker
                .send(())
                .expect("marker still waiting to start");
            let marker_pid = blocking_waiter(&gate, gate_pid).await?;
            tx.commit().await?;
            marker_pid
        } else {
            start_marker
                .send(())
                .expect("marker still waiting to start");
            let marker_pid = blocking_waiter(&gate, gate_pid).await?;
            start_hook.send(()).expect("hook still waiting to start");
            marker_pid
        };
        // The marker holds the lower peer while the hook attempts to lock it.
        let hook_pid = blocking_waiter(&gate, marker_pid).await?;
        anyhow::ensure!(hook_pid != marker_pid && hook_pid != gate_pid);
        Ok::<_, anyhow::Error>(gate.commit().await?)
    };
    let (hook, marker, released) =
        tokio::time::timeout(LIMIT, async { tokio::join!(hook, marker, release) })
            .await
            .context("edit hook and marker transaction did not finish")?;
    released?;
    let refused = [refusal(hook)?, refusal(marker)?];
    if refused == [None, None] {
        assert_eq!(
            fixture.variables(LOWER_EDIT_PEER).await?[CALLS][&key]["overlapped"],
            true
        );
    }
    Ok(refused)
}

#[tokio::test]
async fn reservation_and_compact_marker_use_one_session_row_order() -> Result<()> {
    assert_eq!(
        [
            marker_over_edit_peers(HookEventType::BeforeTool, false).await?,
            marker_over_edit_peers(HookEventType::BeforeTool, true).await?,
        ],
        [[None, None], [None, None]],
        "[reservation, compact marker SQLSTATE], marker first then hook first"
    );
    Ok(())
}

#[tokio::test]
async fn release_and_compact_marker_use_one_session_row_order() -> Result<()> {
    assert_eq!(
        [
            marker_over_edit_peers(HookEventType::AfterTool, false).await?,
            marker_over_edit_peers(HookEventType::AfterTool, true).await?,
        ],
        [[None, None], [None, None]],
        "[release, compact marker SQLSTATE], marker first then hook first"
    );
    Ok(())
}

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

async fn race_with_messages(kind: HookEventType) -> Result<[Option<SqlState>; 2]> {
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
    if refused == [None, None] {
        assert_eq!(
            fixture.variables(SIBLING).await?[CALLS][&key]["overlapped"],
            true
        );
    }
    Ok(refused)
}

#[tokio::test]
async fn a_reservation_does_not_deadlock_with_message_inserts() -> Result<()> {
    assert_eq!(
        race_with_messages(HookEventType::BeforeTool).await?,
        [None, None],
        "[reservation, messages] SQLSTATE"
    );
    Ok(())
}

#[tokio::test]
async fn a_release_does_not_deadlock_with_message_inserts() -> Result<()> {
    assert_eq!(
        race_with_messages(HookEventType::AfterTool).await?,
        [None, None],
        "[release, messages] SQLSTATE"
    );
    Ok(())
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
