//! #27453: a hook that waits for a checkout's shell lock keeps no pool connection, and an edit
//! that cannot be released in time still closes its call.

use std::cell::Cell;

use futures_util::future::{join, join_all};
use gobby_core::write_fence::WriteFence;

use super::*;
use crate::hook_handlers::after_tool::after_tool;

const SPARE: Duration = Duration::from_secs(30);
/// Long enough for every waiter to reach the lock.
const SETTLED_IN: Duration = Duration::from_millis(500);
const OTHER_CALL: &str = "other";

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Call {
    /// After an edit: releases its checkout entry.
    Edit,
    /// After a shell call: settles its receipt.
    Settle,
    /// Before a shell call: registers its receipt.
    Register,
    /// After an MCP call: needs no checkout.
    Mcp,
}

impl Call {
    fn tool(self) -> &'static str {
        match self {
            Self::Edit => "apply_patch",
            Self::Settle | Self::Register => "Bash",
            Self::Mcp => "mcp__gobby__call_tool",
        }
    }

    pub(super) async fn run(
        self,
        pool: &Arc<Pool>,
        binding: WakeBinding<'_>,
        id: &str,
        root: &str,
        limits: (Instant, Option<Instant>),
    ) -> Result<(), HandlerError> {
        let kind = match self {
            Self::Register => HookEventType::BeforeTool,
            _ => HookEventType::AfterTool,
        };
        let mut event = tool_event(
            kind,
            json!({
                "tool_name": self.tool(),
                "tool_input": {"command": "synthetic"},
                "verification_execution_id": id,
            }),
        );
        event.cwd = Some(root.to_owned());
        event.metadata.insert(
            "_platform_session_id".into(),
            json!(binding.session.to_string()),
        );
        let turns = RecordedTurns::default();
        with_tools_at(
            pool,
            &turns,
            Some(binding),
            Some(id),
            limits,
            LaneShellLedger,
            async |tools| match self {
                Self::Register => tools.begin_shell_receipt(&event, SESSION).await,
                _ => after_tool(&mut event, tools).await.map(|_| ()),
            },
        )
        .await
    }
}

fn open_calls(root: &str, calls: &[(Call, String)]) -> Value {
    let now = OffsetDateTime::now_utc().unix_timestamp() as f64;
    let mut bindings = Map::new();
    let mut receipts = Map::new();
    let mut snapshots = Map::new();
    for (call, id) in calls {
        bindings.insert(
            format!("codex:{id}"),
            json!({"tool_name": call.tool(), "pending": true, "started_at": now, "checkout_tasks": {root: null}}),
        );
        match call {
            Call::Edit => {
                receipts.insert(
                    format!("edit:{id}:{root}"),
                    json!({"root": root, "started_at": now}),
                );
            }
            Call::Settle => {
                receipts.insert(
                    id.clone(),
                    json!({
                        "root": root, "started_at": now, "attributable": false,
                        "overlapped": false, "dirty": {}, "registration": Uuid::new_v4()
                    }),
                );
                snapshots.insert(id.clone(), json!({"checkout_root": root, "owned": {}}));
            }
            Call::Register | Call::Mcp => {}
        }
    }
    json!({
        "task_tool_bindings": bindings,
        "worktree_shell_calls": receipts,
        "claimed_shell_snapshots": snapshots,
    })
}

pub(super) async fn add_checkout(pool: &Pool, root: &str) -> anyhow::Result<()> {
    pool.get()
        .await?
        .execute(
            "INSERT INTO project_checkouts (machine_id, project_id, root_path) VALUES ($1, $2, $3)",
            &[&HUB, &PROJECT, &root],
        )
        .await?;
    Ok(())
}

fn pending(variables: &Value, id: &str) -> bool {
    variables["task_tool_bindings"][format!("codex:{id}")]["pending"] == json!(true)
}

fn named(calls: &[Call]) -> Vec<(Call, String)> {
    calls
        .iter()
        .enumerate()
        .map(|(index, call)| (*call, format!("call-{index}")))
        .collect()
}

/// `waiters` need the checkout another transaction holds. With two free connections, an MCP hook
/// must still finish, and each waiter must finish once the checkout is free.
fn an_mcp_hook_passes(waiters: &[Call]) -> anyhow::Result<()> {
    let (_checkout, root) = shell_checkout()?;
    let waiters = named(waiters);
    let mut calls = waiters.clone();
    calls.push((Call::Mcp, "mcp".to_owned()));
    with_pool(open_calls(&root, &calls), async |pool| {
        pool.grow_at_startup(3)?;
        add_checkout(pool, &root).await?;
        let mut client = pool.get().await?;
        let holder = client.build_transaction().start().await?;
        ShellWait::Checkout.hold(&holder, &root).await?;
        let limits = (Instant::now() + SPARE, None);
        let ended = Cell::new(0);
        let waiting = join_all(waiters.iter().map(async |(call, id)| {
            let outcome = call.run(pool, owner(), id, &root, limits).await;
            ended.set(ended.get() + 1);
            outcome
        }));
        let passing = async {
            tokio::time::sleep(SETTLED_IN).await;
            let started = Instant::now();
            let outcome = Call::Mcp.run(pool, owner(), "mcp", &root, limits).await;
            let result = (outcome, started.elapsed(), ended.get());
            holder.rollback().await.map(|()| result)
        };
        let (outcomes, passed) = join(waiting, passing).await;
        let (outcome, took, ended) = passed?;
        drop(client);

        assert_eq!(ended, 0, "no waiter may end while the checkout is held");
        assert!(outcome.is_ok(), "MCP hook after {took:?}: {outcome:?}");
        let after = variables(pool).await?;
        assert!(!pending(&after, "mcp"));
        let mut registered = BTreeSet::new();
        for ((call, id), outcome) in waiters.iter().zip(outcomes) {
            assert!(outcome.is_ok(), "{call:?} {id}: {outcome:?}");
            assert_eq!(pending(&after, id), *call == Call::Register, "{call:?}");
            if *call == Call::Register {
                registered.insert(id.clone());
            }
        }
        let receipts: BTreeSet<String> = after["worktree_shell_calls"]
            .as_object()
            .into_iter()
            .flat_map(|calls| calls.keys().cloned())
            .collect();
        assert_eq!(receipts, registered);
        Ok(())
    })
}

#[test]
fn waiting_edit_releases_leave_the_pool_to_an_mcp_hook() -> anyhow::Result<()> {
    an_mcp_hook_passes(&[Call::Edit, Call::Edit])
}

#[test]
fn a_waiting_settlement_and_registration_leave_the_pool_to_an_mcp_hook() -> anyhow::Result<()> {
    an_mcp_hook_passes(&[Call::Settle, Call::Register])
}

#[test]
fn many_waiters_on_one_checkout_all_finish() -> anyhow::Result<()> {
    let (_checkout, root) = shell_checkout()?;
    let calls = named(&[Call::Edit; 8]);
    with_pool(open_calls(&root, &calls), async |pool| {
        pool.grow_at_startup(3)?;
        add_checkout(pool, &root).await?;
        let mut client = pool.get().await?;
        let holder = client.build_transaction().start().await?;
        ShellWait::Checkout.hold(&holder, &root).await?;
        let limits = (Instant::now() + SPARE, None);
        let waiting = join_all(
            calls
                .iter()
                .map(|(call, id)| call.run(pool, owner(), id, &root, limits)),
        );
        let release = async {
            tokio::time::sleep(SETTLED_IN).await;
            holder.rollback().await
        };
        let (outcomes, released) = join(waiting, release).await;
        released?;
        drop(client);

        let after = variables(pool).await?;
        for ((_, id), outcome) in calls.iter().zip(outcomes) {
            assert!(outcome.is_ok(), "{id}: {outcome:?}");
            assert!(!pending(&after, id), "{id}");
        }
        assert!(after.get("worktree_shell_calls").is_none(), "{after}");
        Ok(())
    })
}

/// What a hook loses between two tries of the checkout lock.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Loss {
    /// The session moves to another machine.
    Session,
    /// Another daemon takes the lease over, and this pool is armed with the new one.
    Superseded,
    /// The daemon gives its lease up and nobody takes it. An admitted hook may still finish.
    Revoked,
}

const LEASE: &str = "checkout-waits";

/// Returns once a try of the checkout lock was seen and has ended. The caller holds that lock in
/// another transaction, so the try was refused.
async fn a_try_is_refused(watch: &tokio_postgres::Transaction<'_>) -> anyhow::Result<()> {
    // Only the login role sees another backend's query text.
    watch.batch_execute("SET LOCAL ROLE NONE").await?;
    let deadline = Instant::now() + SPARE / 3;
    let mut tried: Option<(i32, String)> = None;
    while Instant::now() < deadline {
        watch
            .batch_execute("SELECT pg_stat_clear_snapshot()")
            .await?;
        let trying = watch
            .query_opt(
                "SELECT pid, xact_start::text FROM pg_stat_activity
                 WHERE datname = current_database() AND pid <> pg_backend_pid()
                   AND xact_start IS NOT NULL AND query LIKE '%pg_try_advisory_xact_lock%'",
                &[],
            )
            .await?
            .map(|row| (row.get(0), row.get(1)));
        if tried.is_some() && trying != tried {
            return Ok(());
        }
        tried = trying;
    }
    anyhow::bail!("no try of the held checkout lock was seen")
}

/// The hook runs under its request's capture, as at the door, and loses `loss` between two tries.
fn a_loss_while_waiting(call: Call, loss: Loss) -> anyhow::Result<()> {
    let (_checkout, root) = shell_checkout()?;
    let calls = named(&[call]);
    with_pool(open_calls(&root, &calls), async |pool| {
        pool.grow_at_startup(4)?;
        add_checkout(pool, &root).await?;
        let before = variables(pool).await?;
        let mut client = pool.get().await?;
        let mut other = pool.get().await?;
        if loss != Loss::Session {
            let seed = client.build_transaction().start().await?;
            seed.batch_execute("SET LOCAL ROLE NONE").await?;
            seed.execute(
                "INSERT INTO deployment_runtime
                     (deployment_token, fencing_epoch, grant_signing_secret)
                 VALUES ($1, 1, 'fixture')",
                &[&LEASE],
            )
            .await?;
            seed.commit().await?;
            pool.rebind_fence(WriteFence::new(LEASE, 1));
        }
        let holder = client.build_transaction().start().await?;
        ShellWait::Checkout.hold(&holder, &root).await?;
        let limits = (Instant::now() + SPARE, None);
        let capture = pool.capture_fence();
        let ended = Cell::new(false);
        let waiting = async {
            let hook = call.run(pool, owner(), &calls[0].1, &root, limits);
            let outcome = capture.clone().scope(hook).await;
            ended.set(true);
            outcome
        };
        let losing = async {
            let watch = other.build_transaction().start().await?;
            a_try_is_refused(&watch).await?;
            watch.rollback().await?;
            anyhow::ensure!(!ended.get(), "the hook must wait for the checkout");
            match loss {
                Loss::Session => {
                    other
                        .execute(
                            "UPDATE sessions SET machine_id = $2 WHERE id = $1",
                            &[&SESSION, &NODE],
                        )
                        .await?;
                }
                Loss::Superseded => {
                    let fence = WriteFence::new(LEASE, 2);
                    let taking = other.build_transaction().start().await?;
                    taking
                        .batch_execute(
                            "SET LOCAL ROLE NONE; UPDATE deployment_runtime SET fencing_epoch = 2",
                        )
                        .await?;
                    taking.commit().await?;
                    // The successor's gate: it waits for every try admitted under the old epoch.
                    let gate = other.build_transaction().start().await?;
                    gate.execute("SELECT pg_advisory_xact_lock($1)", &[&fence.key()])
                        .await?;
                    gate.commit().await?;
                    pool.rebind_fence(fence);
                }
                Loss::Revoked => pool.revoke_fence(),
            }
            holder.rollback().await?;
            anyhow::Ok(())
        };
        let (outcome, lost) = join(waiting, losing).await;
        lost?;
        drop((client, other));

        // The stored state comes first, so that a false answer still shows what was written.
        let after = variables(pool).await?;
        if loss == Loss::Revoked {
            assert!(!pending(&after, &calls[0].1), "{outcome:?}: {after}");
            assert!(
                after.get("worktree_shell_calls").is_none(),
                "{outcome:?}: {after}"
            );
            assert!(outcome.is_ok(), "{outcome:?}");
        } else {
            for key in ["worktree_shell_calls", "task_tool_bindings"] {
                assert_eq!(after[key], before[key], "{key}: {outcome:?}");
            }
            assert!(outcome.is_err(), "{outcome:?}");
        }
        assert_eq!(capture.refused(), loss == Loss::Superseded);
        Ok(())
    })
}

#[test]
fn an_edit_release_whose_session_is_lost_while_waiting_writes_nothing() -> anyhow::Result<()> {
    a_loss_while_waiting(Call::Edit, Loss::Session)
}

#[test]
fn a_registration_whose_session_is_lost_while_waiting_writes_nothing() -> anyhow::Result<()> {
    a_loss_while_waiting(Call::Register, Loss::Session)
}

/// Every try keeps the lease of the request, so the new lease does not let the old hook write.
#[test]
fn a_registration_whose_lease_is_superseded_while_waiting_writes_nothing() -> anyhow::Result<()> {
    a_loss_while_waiting(Call::Register, Loss::Superseded)
}

#[test]
fn an_edit_release_whose_lease_is_superseded_while_waiting_writes_nothing() -> anyhow::Result<()> {
    a_loss_while_waiting(Call::Edit, Loss::Superseded)
}

/// The epoch is unchanged, so the admitted hook finishes, as it does without a wait.
#[test]
fn an_edit_release_whose_lease_is_revoked_while_waiting_still_finishes() -> anyhow::Result<()> {
    a_loss_while_waiting(Call::Edit, Loss::Revoked)
}

/// The checkout stays held past the work cutoff. Then, with `replay`, it is freed and the same
/// hook runs again.
fn a_release_that_runs_out_of_time(replay: bool) -> anyhow::Result<()> {
    let (_checkout, root) = shell_checkout()?;
    let calls = [
        (Call::Edit, "edit".to_owned()),
        (Call::Edit, OTHER_CALL.to_owned()),
    ];
    with_pool(open_calls(&root, &calls), async |pool| {
        pool.grow_at_startup(3)?;
        add_checkout(pool, &root).await?;
        let before = variables(pool).await?;
        let other_binding = format!("codex:{OTHER_CALL}");
        let entry = format!("edit:edit:{root}");
        let other_entry = format!("edit:{OTHER_CALL}:{root}");
        let mut client = pool.get().await?;
        let holder = client.build_transaction().start().await?;
        ShellWait::Checkout.hold(&holder, &root).await?;
        let cutoff = Instant::now() + SHELL_TEST_CUTOFF;
        let limits = (cutoff + SPARE, Some(cutoff));
        let outcome = tokio::time::timeout(
            SHELL_TEST_CUTOFF + SHELL_TEST_CLEANUP,
            Call::Edit.run(pool, owner(), "edit", &root, limits),
        )
        .await;
        holder.rollback().await?;
        drop(client);

        let outcome = outcome.map_err(|_| anyhow::anyhow!("the release ignored the cutoff"))?;
        assert!(outcome.is_err(), "a failed release must fail the hook");
        let after = variables(pool).await?;
        assert!(!pending(&after, "edit"), "the call must be closed");
        assert_eq!(
            after["worktree_shell_calls"],
            before["worktree_shell_calls"]
        );
        if replay {
            let limits = (Instant::now() + SPARE, None);
            let outcome = Call::Edit.run(pool, owner(), "edit", &root, limits).await;
            assert!(outcome.is_ok(), "{outcome:?}");
            let after = variables(pool).await?;
            assert!(!pending(&after, "edit"));
            assert!(after["worktree_shell_calls"].get(&entry).is_none());
            assert_eq!(
                after["worktree_shell_calls"][&other_entry],
                before["worktree_shell_calls"][&other_entry]
            );
            assert_eq!(
                after["task_tool_bindings"][&other_binding],
                before["task_tool_bindings"][&other_binding]
            );
        }
        Ok(())
    })
}

#[test]
fn an_edit_whose_release_runs_out_of_time_is_still_completed() -> anyhow::Result<()> {
    a_release_that_runs_out_of_time(false)
}

#[test]
fn a_replay_releases_the_edit_and_leaves_other_calls_alone() -> anyhow::Result<()> {
    a_release_that_runs_out_of_time(true)
}
