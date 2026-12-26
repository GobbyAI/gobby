//! A queued after-tool hook that is archived without running (#27453).
//!
//! A newer turn began after the hook was queued, so its replay is refused. When its result ends a
//! call, that call is closed before the file moves, and no file change is credited that late.

use super::*;
use crate::hook_handlers::shell_receipts;
use crate::hook_handlers::test_support::with_hook_database_on;
use gobby_sessions::hook_rows::HookMutationScope;
use gobby_test_support::hub_guard::database_url_for_tests;
use tokio_postgres::NoTls;

mod file_credit;

const PROJECT: &str = "27453000-0000-4000-8000-0000000000b1";
const OWNER: &str = "27453000-0000-4000-8000-0000000000b2";
const TASK: &str = "27453000-0000-4000-8000-0000000000c1";
const OTHER_MACHINE: &str = "27453000-0000-4000-8000-0000000000e1";
const SESSION: Uuid = Uuid::from_u128(0x27453000_0000_4000_8000_000000000001);
/// Another session of the same project and machine.
const PEER: Uuid = Uuid::from_u128(0x27453000_0000_4000_8000_000000000002);
/// The call whose result waited in the inbox, and the poll that carried the result.
const CALL: &str = "exec-1";
const POLL: &str = "poll-9";
const FILE: &str = "n-1799999999998-archived-call";
const LATER_FILE: &str = "n-1799999999999-archived-call";
const HORIZON: i64 = 1_800_000_000_000;
/// The file that changes in the checkout while the call runs.
const CHANGED: &str = "changed.txt";
/// When the hook was queued, ten minutes after its call started and before the newer turn.
const QUEUED: &str = "2026-12-25T00:00:00Z";
const NEW_TURN: &str = "2026-12-25T01:00:00Z";
const STARTED: f64 = 1_798_156_200.0;
const AFTER_QUEUED: f64 = 1_798_156_801.0;

/// The stored state that belongs to calls.
const CALL_KEYS: [&str; 4] = [
    "task_tool_bindings",
    "worktree_shell_calls",
    "claimed_shell_snapshots",
    "git_operation_ownership",
];

/// Control: the same hook closes its call when it runs. It shows that the envelope is read as the
/// end of the call, by the call's own id and by the alias its binding recorded. A shell call that
/// waits for no separate receipt also credits the session with the file that changed.
#[test]
fn a_replayed_result_ends_its_call() -> Result<()> {
    for (hook, stored, credits) in [
        (
            own_result as fn(&Seat) -> Value,
            background_call as fn(&str) -> Value,
            false,
        ),
        (polled_result, background_call, false),
        (own_result, call_without_receipt, true),
    ] {
        with_inbox(async |seat| {
            seat.store(SESSION, &stored(&seat.root)).await?;
            fs::write(Path::new(&seat.root).join(CHANGED), "changed")?;
            seat.queue(FILE, &hook(seat))?;
            // On a busy machine a pass can be cut at its time limit; a later one runs the hook.
            let mut passes = 0;
            while !seat.pass_runs(FILE).await? {
                passes += 1;
                // The pass can still end just after the wait for it.
                assert!(
                    seat.queued(FILE) || seat.ran(FILE).await?,
                    "a hook that did not run stays queued"
                );
                assert!(passes < 3, "no pass ran the hook");
            }
            let after = seat.variables(SESSION).await?;
            assert!(
                !open(&after["task_tool_bindings"][binding(CALL)]),
                "{after}"
            );
            assert_eq!(credited(&after), credits, "{after}");
            Ok(())
        })?;
    }
    Ok(())
}

/// A replay that is cut at its time limit leaves its hook queued and its call open. The next pass
/// runs the same hook and closes the call.
#[test]
fn a_replay_cut_at_its_time_limit_is_tried_again() -> Result<()> {
    with_inbox(async |seat| {
        let (logs, _guard) = seat.logs()?;
        seat.store(SESSION, &background_call(&seat.root)).await?;
        seat.queue(FILE, &own_result(seat))?;

        let held = seat.pool.get().await?;
        held.batch_execute(&format!(
            "BEGIN; SELECT 1 FROM session_variables WHERE session_id = '{SESSION}' FOR UPDATE"
        ))
        .await?;
        let drained = seat.drain().await;
        let cut = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while logged(&logs, "replayed hook cut at its time limit")?.is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            anyhow::Ok(())
        })
        .await;
        held.batch_execute("ROLLBACK").await?;
        drop(held);
        drained?;
        assert!(matches!(cut, Ok(Ok(()))), "the replay was cut: {cut:?}");
        assert!(seat.queued(FILE), "a cut replay keeps its hook");
        assert!(!seat.ran(FILE).await?);
        let kept = seat.variables(SESSION).await?;
        assert!(open(&kept["task_tool_bindings"][binding(CALL)]), "{kept}");

        assert!(seat.pass_runs(FILE).await?, "the next pass runs the hook");
        // The shell entry of this call stays until its separate receipt arrives.
        let after = seat.variables(SESSION).await?;
        assert!(
            !open(&after["task_tool_bindings"][binding(CALL)]),
            "{after}"
        );
        Ok(())
    })
}

/// RED: an archived result leaves its background call open. The call is found by its own id or by
/// the alias that its binding recorded. A file changed meanwhile, and nobody is credited with it.
#[test]
fn an_archived_result_closes_its_shell_call_without_credit() -> Result<()> {
    for (hook, stored) in [
        (
            own_result as fn(&Seat) -> Value,
            background_call as fn(&str) -> Value,
        ),
        (polled_result, background_call),
        (own_result, call_without_receipt),
    ] {
        with_inbox(async |seat| {
            let before = stored(&seat.root);
            seat.store(SESSION, &before).await?;
            seat.new_turn(SESSION).await?;
            fs::write(Path::new(&seat.root).join(CHANGED), "changed")?;
            seat.queue(FILE, &hook(seat))?;
            seat.drain().await?;
            assert_eq!(seat.archived()?, 1);
            assert!(!seat.ran(FILE).await?, "an archived hook does not run");
            let after = seat.variables(SESSION).await?;
            assert_closed(&after, CALL, &seat.root);
            assert!(!credited(&after), "{after}");
            assert_eq!(
                uncalled(&after),
                uncalled(&before),
                "no other state changes"
            );
            Ok(())
        })?;
    }
    Ok(())
}

/// RED: an archived edit result releases the call's entry in every checkout it named. Another
/// call's entry stays.
#[test]
fn an_archived_result_releases_its_edit_in_each_checkout() -> Result<()> {
    with_inbox(async |seat| {
        let other = seat.other_root().await?;
        let own = [
            format!("edit:{CALL}:{}", seat.root),
            format!("edit:{CALL}:{other}"),
        ];
        let foreign = format!("edit:exec-2:{other}");
        let mut stored = json!({
            "task_tool_bindings": {binding(CALL): {
                "tool_name": "apply_patch", "source": "codex", "pending": true,
                "background": false, "started_at": STARTED, "task_id": TASK,
                "checkout_tasks": {&seat.root: TASK, &other: null}, "aliases": [],
            }},
            "worktree_shell_calls": {},
        });
        for (key, root) in [(&own[0], &seat.root), (&own[1], &other), (&foreign, &other)] {
            stored["worktree_shell_calls"][key] = json!({"root": root, "started_at": STARTED});
        }
        seat.store(SESSION, &stored).await?;
        seat.new_turn(SESSION).await?;
        let mut hook = seat.envelope("apply_patch", CALL, json!({"output": "done"}));
        hook["input_data"]["tool_input"] = json!({"command": "*** Begin Patch\n*** End Patch"});
        seat.queue(FILE, &hook)?;
        seat.drain().await?;
        assert_eq!(seat.archived()?, 1);
        let after = seat.variables(SESSION).await?;
        assert!(
            !open(&after["task_tool_bindings"][binding(CALL)]),
            "{after}"
        );
        for key in &own {
            assert!(after["worktree_shell_calls"][key].is_null(), "{after}");
        }
        assert_eq!(
            after["worktree_shell_calls"][&foreign], stored["worktree_shell_calls"][&foreign],
            "another call's entry stays"
        );
        Ok(())
    })
}

/// RED: the open entry counts as a call in flight for a peer until the archived result closes it.
#[test]
fn a_peer_is_free_once_the_archived_result_closed_the_call() -> Result<()> {
    with_inbox(async |seat| {
        seat.store(SESSION, &background_call(&seat.root)).await?;
        assert!(
            seat.blocks_peer().await?,
            "the open call is in the peer's way"
        );
        seat.new_turn(SESSION).await?;
        seat.queue(FILE, &polled_result(seat))?;
        seat.drain().await?;
        assert!(!seat.blocks_peer().await?);
        Ok(())
    })
}

/// Control: an archived hook that ends no call of its session, or not surely this one, changes
/// nothing.
#[test]
fn an_archived_hook_that_ends_no_known_call_changes_nothing() -> Result<()> {
    for case in [
        "still running",
        "no call id",
        "two calls with the alias",
        "unknown call",
        "id reused by a newer call",
        "alias reused by a newer call",
        "session of another machine",
    ] {
        with_inbox(async |seat| {
            let mut before = background_call(&seat.root);
            let mut hook = polled_result(seat);
            let call = &mut before["task_tool_bindings"][binding(CALL)];
            match case {
                "still running" => {
                    hook["input_data"]["tool_response"] = json!({"session_id": 7, "output": ""});
                }
                "no call id" => {
                    call["anonymous"] = json!(true);
                    call["selection_count"] = json!(0);
                    call["aliases"] = json!([]);
                    hook = own_result(seat);
                    let input = hook["input_data"].as_object_mut().context("hook input")?;
                    input.remove("tool_use_id");
                }
                "two calls with the alias" => {
                    let twin = call.clone();
                    before["task_tool_bindings"][binding("exec-2")] = twin;
                }
                "unknown call" => hook["input_data"]["tool_input"]["session_id"] = json!(8),
                "id reused by a newer call" => {
                    call["started_at"] = json!(AFTER_QUEUED);
                    hook = own_result(seat);
                }
                "session of another machine" => {
                    seat.move_to_another_machine(SESSION).await?;
                    hook = own_result(seat);
                }
                _ => call["started_at"] = json!(AFTER_QUEUED),
            }
            seat.store(SESSION, &before).await?;
            seat.new_turn(SESSION).await?;
            seat.queue(FILE, &hook)?;
            seat.drain().await?;
            assert_eq!(seat.archived()?, 1, "{case}");
            assert_eq!(seat.variables(SESSION).await?, before, "{case}");
            Ok(())
        })?;
    }
    Ok(())
}

/// RED for the close: a peer's call with the same source and id, in its own checkout, stays.
#[test]
fn an_archived_result_leaves_the_same_id_of_another_session() -> Result<()> {
    with_inbox(async |seat| {
        let other = seat.other_root().await?;
        let peer = background_call(&other);
        seat.store(SESSION, &background_call(&seat.root)).await?;
        seat.store(PEER, &peer).await?;
        seat.new_turn(SESSION).await?;
        seat.queue(FILE, &own_result(seat))?;
        seat.drain().await?;
        assert_eq!(seat.variables(PEER).await?, peer);
        assert_closed(&seat.variables(SESSION).await?, CALL, &seat.root);
        Ok(())
    })
}

/// RED: a hook without a usable event time, or a stored call without a readable start, proves no
/// order. It closes nothing, is archived, and logs the fixed reason alone.
#[test]
fn an_archived_result_without_a_provable_order_closes_nothing_and_says_so() -> Result<()> {
    for (case, reason) in [
        ("malformed event time", "event_time"),
        ("no event time", "event_time"),
        ("unreadable start", "stored_call"),
    ] {
        with_inbox(async |seat| {
            let (logs, _guard) = seat.logs()?;
            let mut before = background_call(&seat.root);
            let mut hook = own_result(seat);
            match case {
                "malformed event time" => hook["enqueued_at"] = json!("synthetic-time"),
                "no event time" => {
                    let envelope = hook.as_object_mut().context("an envelope")?;
                    envelope.remove("enqueued_at");
                }
                _ => {
                    before["task_tool_bindings"][binding(CALL)]["started_at"] =
                        json!("synthetic-start");
                }
            }
            seat.store(SESSION, &before).await?;
            seat.new_turn(SESSION).await?;
            seat.queue(FILE, &hook)?;
            seat.drain().await?;
            assert_eq!(seat.archived()?, 1, "{case}");
            assert_eq!(seat.variables(SESSION).await?, before, "{case}");
            let lines = logged(&logs, "archived hook closes no call")?;
            assert_eq!(lines.len(), 1, "{case}: {lines:?}");
            assert_private(&lines[0], seat);
            assert!(lines[0].contains("event_type=\"after_tool\""), "{lines:?}");
            assert!(
                lines[0].contains(&format!("reason=\"{reason}\"")),
                "{lines:?}"
            );
            Ok(())
        })?;
    }
    Ok(())
}

/// RED for the unreadable command: no later try reads it either, so the hook is archived whole and
/// its call stays open, where the selection fence still names it.
#[test]
fn an_archived_result_of_an_unparsable_command_is_archived_and_leaves_its_call_open() -> Result<()>
{
    for (command, part) in [
        ("f() ( echo a$$'..\\..'\\\n ); f > out", "echo a"),
        ("cat <(( )", "cat <"),
    ] {
        with_inbox(async |seat| {
            let (logs, _guard) = seat.logs()?;
            let before = background_call(&seat.root);
            let mut hook = own_result(seat);
            hook["input_data"]["tool_input"] = json!({"cmd": command});
            seat.store(SESSION, &before).await?;
            seat.new_turn(SESSION).await?;
            seat.queue(FILE, &hook)?;
            seat.drain().await?;
            assert!(!seat.queued(FILE), "{command}: no longer retried");
            assert!(!seat.ran(FILE).await?, "an archived hook does not run");
            assert_eq!(seat.archived_hooks()?, [hook], "the file keeps the hook");

            let after = seat.variables(SESSION).await?;
            assert_eq!(after, before, "{command}");
            // What the selection fence names a call by.
            let call = &after["task_tool_bindings"][binding(CALL)];
            assert!(open(call), "{call}");
            assert_eq!(call["fences_switch"], json!(true));
            assert_eq!(call["task_id"], json!(TASK));

            let lines = logged(&logs, "archived hook closes no call")?;
            assert_eq!(lines.len(), 1, "{lines:?}");
            for field in [
                "event_type=\"after_tool\"".to_owned(),
                "reason=\"envelope\"".to_owned(),
                "class=\"parse\"".to_owned(),
                format!("session_id={SESSION}"),
            ] {
                assert!(lines[0].contains(&field), "{field} in {lines:?}");
            }
            let log = fs::read_to_string(&logs)?;
            for private in [part, seat.root.as_str()] {
                assert!(!log.contains(private), "{private} in {log}");
            }
            Ok(())
        })?;
    }
    Ok(())
}

/// A command whose checkout cannot be read now may be readable later, so its hook stays queued.
#[test]
fn an_archived_result_whose_checkout_read_fails_stays_queued_until_it_reads() -> Result<()> {
    with_inbox(async |seat| {
        let (logs, _guard) = seat.logs()?;
        let before = background_call(&seat.root);
        let looping = seat.home.join("looping");
        std::os::unix::fs::symlink(&looping, &looping)?;
        let mut hook = own_result(seat);
        hook["input_data"]["tool_input"] =
            json!({"cmd": format!("git -C {} merge x", looping.display())});
        seat.store(SESSION, &before).await?;
        seat.new_turn(SESSION).await?;
        seat.queue(FILE, &hook)?;
        seat.drain().await?;
        assert!(seat.queued(FILE), "a failed read is tried again");
        assert_eq!(seat.archived()?, 0);
        assert_eq!(seat.variables(SESSION).await?, before);
        let lines = logged(&logs, "archived hook could not close its call")?;
        // The restart barrier tries the file again until its budget ends, with one line per try.
        assert!(!lines.is_empty(), "a failed read is logged");
        for line in &lines {
            assert_private(line, seat);
            assert!(!line.contains("looping"), "{line}");
        }

        fs::remove_file(&looping)?;
        seat.drain().await?;
        assert!(
            !seat.queued(FILE),
            "the same hook is archived once it reads"
        );
        assert_eq!(seat.archived_hooks()?, [hook]);
        assert_closed(&seat.variables(SESSION).await?, CALL, &seat.root);
        Ok(())
    })
}

/// RED for the close: a stop between two steps, or between the close and the move, leaves the file
/// queued. The next pass closes what is left and changes nothing twice.
#[test]
fn a_repeated_close_finishes_the_rest_and_changes_nothing_twice() -> Result<()> {
    with_inbox(async |seat| {
        let mut partly = background_call(&seat.root);
        partly["worktree_shell_calls"] = json!({});
        seat.store(SESSION, &partly).await?;
        seat.new_turn(SESSION).await?;
        seat.queue(FILE, &own_result(seat))?;
        seat.drain().await?;
        let closed = seat.variables(SESSION).await?;
        assert_closed(&closed, CALL, &seat.root);

        seat.queue(FILE, &own_result(seat))?;
        seat.drain().await?;
        assert!(!seat.queued(FILE));
        assert_eq!(seat.variables(SESSION).await?, closed);
        Ok(())
    })
}

/// RED: the lease is taken over while the close waits for the session's row. The write in flight
/// may finish, every later one is refused: the call stays open and the hook waits for the
/// successor.
#[test]
fn a_close_whose_lease_is_superseded_keeps_the_hook_queued() -> Result<()> {
    with_inbox(async |seat| {
        seat.store(SESSION, &background_call(&seat.root)).await?;
        seat.new_turn(SESSION).await?;
        seat.queue(FILE, &own_result(seat))?;
        let held = seat.pool.get().await?;
        held.batch_execute(&format!(
            "BEGIN; SELECT 1 FROM session_variables WHERE session_id = '{SESSION}' FOR UPDATE"
        ))
        .await?;
        let drained = std::cell::Cell::new(false);
        let (_, superseded) = tokio::join!(
            async {
                // The pass itself may refuse as well.
                let _ = seat.drain().await;
                drained.set(true);
            },
            async {
                let waited = blocks_another(&held, &drained).await?;
                held.batch_execute(&format!(
                    "UPDATE deployment_runtime SET fencing_epoch = 2
                     WHERE deployment_token = '{DEPLOYMENT}'; COMMIT"
                ))
                .await?;
                anyhow::Ok(waited)
            }
        );
        let waited = superseded?;
        drop(held);
        assert!(seat.queued(FILE), "the hook waits for the successor");
        assert_eq!(seat.archived()?, 0);
        let after = seat.variables(SESSION).await?;
        assert!(open(&after["task_tool_bindings"][binding(CALL)]), "{after}");
        assert!(
            waited,
            "the close waited on the row when the lease was lost"
        );
        Ok(())
    })
}

/// The last write of a close has its own fence. Only the task binding is left of the call, so no
/// earlier write can refuse. The successor takes the gate between the edit release and the last
/// write, which then waits at the gate and is refused: the call stays open and the hook queued.
#[test]
fn the_last_write_of_a_close_is_refused_once_the_lease_is_superseded() -> Result<()> {
    with_inbox(async |seat| {
        let mut variables = background_call(&seat.root);
        variables
            .as_object_mut()
            .context("the stored variables")?
            .retain(|key, _| key == "task_tool_bindings");
        seat.store(SESSION, &variables).await?;
        seat.new_turn(SESSION).await?;
        seat.queue(FILE, &own_result(seat))?;
        // The release locks the session's row even when the call holds no edit. The close's first
        // read only shares that row, so it passes this lock and the release is the first to wait.
        let held = seat.pool.get().await?;
        held.batch_execute(&format!(
            "BEGIN; SELECT 1 FROM sessions WHERE id = '{SESSION}' FOR SHARE"
        ))
        .await?;
        // The pool lends two connections, one to the test and one to the close.
        let mut config: tokio_postgres::Config = database_url_for_tests()?.parse()?;
        let name: String = held
            .query_one("SELECT current_database()", &[])
            .await?
            .try_get(0)?;
        let (successor, connection) = config.dbname(&name).connect(NoTls).await?;
        tokio::spawn(async move {
            let _ = connection.await;
        });
        let gate = WriteFence::new(DEPLOYMENT, 1).key();
        let drained = std::cell::Cell::new(false);
        let (_, superseded) = tokio::join!(
            async {
                // The pass itself may refuse as well.
                let _ = seat.drain().await;
                drained.set(true);
            },
            async {
                let released = blocks_another(&held, &drained).await?;
                // The gate waits for the release, which waits for the row.
                let take = format!("BEGIN; SELECT pg_advisory_xact_lock({gate})");
                let (taken, let_go) = tokio::join!(successor.batch_execute(&take), async {
                    let queued = blocks_successor(&held, &drained, gate).await?;
                    held.batch_execute("COMMIT").await?;
                    anyhow::Ok(queued)
                });
                taken?;
                let queued = let_go?;
                let last = blocks_another(&successor, &drained).await?;
                successor
                    .batch_execute(&format!(
                        "UPDATE deployment_runtime SET fencing_epoch = 2
                         WHERE deployment_token = '{DEPLOYMENT}'; COMMIT"
                    ))
                    .await?;
                anyhow::Ok((released, queued, last))
            }
        );
        let waited = superseded?;
        drop(held);
        assert!(seat.queued(FILE), "the hook waits for the successor");
        assert_eq!(seat.archived()?, 0);
        let after = seat.variables(SESSION).await?;
        assert!(open(&after["task_tool_bindings"][binding(CALL)]), "{after}");
        assert_eq!(
            waited,
            (true, true, true),
            "the release waited, the successor queued behind it, the last write waited at the gate"
        );
        Ok(())
    })
}

/// Waits until `client` keeps another connection waiting. False once the pass ended without one.
async fn blocks_another(
    client: &tokio_postgres::Client,
    drained: &std::cell::Cell<bool>,
) -> Result<bool> {
    while !drained.get() {
        let waited = client
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE NOT granted
                   AND pg_backend_pid() = ANY(pg_blocking_pids(pid)))",
                &[],
            )
            .await?
            .try_get(0)?;
        if waited {
            return Ok(true);
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    Ok(false)
}

/// Waits until a successor queues for the exclusive `gate`. False once the pass ended first.
async fn blocks_successor(
    client: &tokio_postgres::Client,
    drained: &std::cell::Cell<bool>,
    gate: i64,
) -> Result<bool> {
    while !drained.get() {
        let queued = client
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE NOT granted
                   AND locktype = 'advisory' AND mode = 'ExclusiveLock'
                   AND database = (SELECT oid FROM pg_database WHERE datname = current_database())
                   AND ((classid::bigint << 32) | objid::bigint) = $1)",
                &[&gate],
            )
            .await?
            .try_get(0)?;
        if queued {
            return Ok(true);
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    Ok(false)
}

/// RED: a close that fails keeps its hook queued and logs each failed try from the first on. The
/// next file is still handled in the same pass, and a later pass closes the call.
#[test]
fn a_failed_close_is_logged_and_holds_up_no_other_file() -> Result<()> {
    with_inbox(async |seat| {
        let (logs, _guard) = seat.logs()?;
        let other = seat.other_root().await?;
        seat.store(SESSION, &background_call(&seat.root)).await?;
        seat.store(PEER, &background_call(&other)).await?;
        seat.new_turn(SESSION).await?;
        seat.new_turn(PEER).await?;
        seat.queue(FILE, &own_result(seat))?;
        let mut later = own_result(seat);
        later["headers"]["X-Gobby-Session-Id"] = json!(PEER);
        later["input_data"]["session_id"] = json!(conversation(PEER));
        later["input_data"]["cwd"] = json!(other);
        seat.queue(LATER_FILE, &later)?;

        let held = seat.pool.get().await?;
        held.batch_execute(&format!(
            "BEGIN; SELECT 1 FROM session_variables WHERE session_id = '{SESSION}' FOR UPDATE"
        ))
        .await?;
        let drained = seat.drain().await;
        // The restart barrier spends the same budget as the failed close and returns first. Its
        // pass goes on and reaches the next file while the row is still held.
        let handled = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while seat.queued(LATER_FILE) {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await;
        held.batch_execute("ROLLBACK").await?;
        drop(held);
        drained?;
        assert!(seat.queued(FILE), "the failed close is tried again");
        assert!(handled.is_ok(), "the next file is handled");
        assert_closed(&seat.variables(PEER).await?, CALL, &other);
        let lines = logged(&logs, "archived hook could not close its call")?;
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_private(&lines[0], seat);
        assert!(lines[0].contains("event_type=\"after_tool\""), "{lines:?}");
        assert!(lines[0].contains("age_s="), "{lines:?}");

        seat.drain().await?;
        assert!(!seat.queued(FILE));
        assert_closed(&seat.variables(SESSION).await?, CALL, &seat.root);
        Ok(())
    })
}

/// A hub with two sessions of one project, and its hook inbox.
struct Seat {
    pool: Arc<Pool>,
    fixture: PeriodicInboxFixture,
    home: PathBuf,
    /// The project checkout, a Git repository.
    root: String,
}

fn with_inbox(test: impl AsyncFnOnce(&Seat) -> Result<()>) -> Result<()> {
    let mut runtime = tokio::runtime::Builder::new_current_thread();
    with_hook_database_on(&mut runtime, async |pool| {
        let dir = tempfile::tempdir()?;
        let home = dir.path().canonicalize()?;
        let fixture = PeriodicInboxFixture::new(&home, Arc::clone(&pool)).await?;
        let hub = fixture.hub;
        pool.get()
            .await?
            .batch_execute(&format!(
                "INSERT INTO users (id, email, name, password_hash)
                 VALUES ('{OWNER}', 'archived-calls@example.test', 'Fixture', 'unused');
                 INSERT INTO machines (id, hostname, owner_user_id)
                 VALUES ('{hub}', 'test', '{OWNER}');
                 INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'archived-calls');
                 INSERT INTO sessions (id, external_id, machine_id, source, project_id, status,
                        seq_num, session_type)
                 VALUES ('{SESSION}', '{}', '{hub}', 'codex', '{PROJECT}', 'active', 1, 'terminal'),
                        ('{PEER}', '{}', '{hub}', 'codex', '{PROJECT}', 'active', 2, 'terminal')",
                conversation(SESSION),
                conversation(PEER),
            ))
            .await?;
        let root = repository(&home.join("checkout"))?;
        pool.get()
            .await?
            .batch_execute(&format!(
                "INSERT INTO project_checkouts (machine_id, project_id, root_path)
                 VALUES ('{hub}', '{PROJECT}', '{root}')"
            ))
            .await?;
        let seat = Seat {
            pool,
            fixture,
            home,
            root,
        };
        let tested = test(&seat).await;
        seat.fixture.shutdown().await;
        tested
    })
}

/// A Git repository in the project.
fn repository(path: &Path) -> Result<String> {
    fs::create_dir_all(path.join(".gobby"))?;
    fs::write(
        path.join(".gobby/project.json"),
        json!({"id": PROJECT, "name": "archived-calls"}).to_string(),
    )?;
    let made = std::process::Command::new("git")
        .args(["init", "--quiet"])
        .current_dir(path)
        .status()?;
    ensure!(made.success(), "git init");
    Ok(path.to_str().context("a UTF-8 checkout")?.to_owned())
}

impl Seat {
    /// A worktree of the project, beside its own checkout.
    async fn other_root(&self) -> Result<String> {
        let root = repository(&self.home.join("other"))?;
        let hub = self.fixture.hub;
        self.pool
            .get()
            .await?
            .batch_execute(&format!(
                "INSERT INTO worktrees
                     (id, project_id, machine_id, branch_name, worktree_path, status)
                 VALUES (gen_random_uuid(), '{PROJECT}', '{hub}', 'other', '{root}', 'active')"
            ))
            .await?;
        Ok(root)
    }

    async fn store(&self, session: Uuid, variables: &Value) -> Result<()> {
        self.pool
            .get()
            .await?
            .execute(
                "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2)",
                &[&session, variables],
            )
            .await?;
        Ok(())
    }

    async fn variables(&self, session: Uuid) -> Result<Value> {
        let row = self
            .pool
            .get()
            .await?
            .query_one(
                "SELECT variables FROM session_variables WHERE session_id = $1",
                &[&session],
            )
            .await?;
        Ok(row.try_get(0)?)
    }

    async fn move_to_another_machine(&self, session: Uuid) -> Result<()> {
        self.pool
            .get()
            .await?
            .batch_execute(&format!(
                "INSERT INTO machines (id, hostname, owner_user_id)
                 VALUES ('{OTHER_MACHINE}', 'other', '{OWNER}');
                 UPDATE sessions SET machine_id = '{OTHER_MACHINE}' WHERE id = '{session}'"
            ))
            .await?;
        Ok(())
    }

    /// Starts a turn after [`QUEUED`], so that a hook queued then is archived.
    async fn new_turn(&self, session: Uuid) -> Result<()> {
        self.pool
            .get()
            .await?
            .batch_execute(&format!(
                "INSERT INTO attention_states (entry_id, session_id, attention_id, payload)
                 VALUES ('session:{session}', '{session}', 'session:{session}',
                     '{{\"turn_lifecycle\": {{\"started_at\": \"{NEW_TURN}\"}}}}'::jsonb)
                 ON CONFLICT (entry_id) DO UPDATE SET payload = EXCLUDED.payload"
            ))
            .await?;
        Ok(())
    }

    /// The queued result of `tool` in this checkout, with the call id `id`.
    fn envelope(&self, tool: &str, id: &str, response: Value) -> Value {
        json!({
            "schema_version": 1,
            "enqueued_at": QUEUED,
            "critical": false,
            "response_capability": "hook-response.v1",
            "hook_type": "PostToolUse",
            "source": "codex",
            "input_data": {
                "session_id": conversation(SESSION),
                "cwd": &self.root,
                "machine_id": self.fixture.hub,
                "hook_event_name": "PostToolUse",
                "tool_name": tool,
                "tool_input": {},
                "tool_use_id": id,
                "tool_response": response,
            },
            "headers": {
                "X-Gobby-Project-Id": PROJECT,
                "X-Gobby-Session-Id": SESSION,
            },
        })
    }

    fn queue(&self, file: &str, envelope: &Value) -> Result<()> {
        Ok(fs::write(self.path(file), serde_json::to_vec(envelope)?)?)
    }

    fn path(&self, file: &str) -> PathBuf {
        self.fixture.inbox.join(format!("{file}.json"))
    }

    fn queued(&self, file: &str) -> bool {
        self.path(file).exists()
    }

    async fn ran(&self, file: &str) -> Result<bool> {
        Ok(Ledger::new(self.fixture.inbox.clone())
            .is_processed(file)
            .await?)
    }

    /// How many hooks were moved out of the inbox.
    fn archived(&self) -> Result<usize> {
        let Ok(entries) = fs::read_dir(self.fixture.inbox.join("quarantine")) else {
            return Ok(0);
        };
        let names = entries
            .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
            .collect::<Result<Vec<_>>>()?;
        Ok(names
            .iter()
            .filter(|name| name.ends_with(".meta.json"))
            .count())
    }

    /// The hooks that were moved out of the inbox, as their files hold them.
    fn archived_hooks(&self) -> Result<Vec<Value>> {
        let mut hooks = Vec::new();
        for entry in fs::read_dir(self.fixture.inbox.join("quarantine"))? {
            let path = entry?.path();
            if !path.to_string_lossy().ends_with(".meta.json") {
                hooks.push(serde_json::from_slice(&fs::read(path)?)?);
            }
        }
        Ok(hooks)
    }

    async fn drain(&self) -> Result<()> {
        self.fixture
            .recovery()?
            .step
            .run(
                &self.fixture.family,
                StepInput {
                    spawn: SpawnKind::Respawn,
                    restart_horizon_ms: HORIZON,
                    drain: None,
                    outcome: None,
                    barrier: None,
                    barrier_complete: None,
                },
            )
            .await
            .map_err(|error| anyhow::anyhow!("inbox recovery failed: {error:?}"))?;
        Ok(())
    }

    /// Whether one pass over the inbox runs the hook. The restart barrier can return before its
    /// pass ends.
    async fn pass_runs(&self, file: &str) -> Result<bool> {
        self.drain().await?;
        let ran = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !self.ran(file).await? {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            anyhow::Ok(())
        })
        .await;
        match ran {
            Ok(ran) => ran.map(|()| true),
            Err(_) => Ok(false),
        }
    }

    /// Whether [`SESSION`] has a call in flight in the checkout that a call of [`PEER`] meets.
    async fn blocks_peer(&self) -> Result<bool> {
        let scope = HookMutationScope {
            machine_id: self.fixture.hub,
            project_id: PROJECT.parse()?,
        };
        let now = time::OffsetDateTime::now_utc().unix_timestamp() as f64;
        self.pool
            .transaction::<_, anyhow::Error, _>(None, async |tx| {
                let peers = shell_receipts::overlaps(tx, scope, PEER, &self.root, now).await?;
                Ok(peers.contains_key(&SESSION))
            })
            .await
    }

    /// Collects what this thread logs while the guard lives; the drain runs on it.
    fn logs(&self) -> Result<(PathBuf, tracing::subscriber::DefaultGuard)> {
        let path = self.home.join("drain.log");
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(Mutex::new(fs::File::create_new(&path)?))
            .finish();
        Ok((path, tracing::subscriber::set_default(subscriber)))
    }
}

/// The logged warnings that contain `text`.
fn logged(logs: &Path, text: &str) -> Result<Vec<String>> {
    Ok(fs::read_to_string(logs)?
        .lines()
        .filter(|line| line.contains("WARN") && line.contains(text))
        .map(str::to_owned)
        .collect())
}

/// The line names no session, call, path or stored value.
fn assert_private(line: &str, seat: &Seat) {
    let (own, peer) = (SESSION.to_string(), PEER.to_string());
    for private in [&own, &peer, CALL, &seat.root, "synthetic", "conversation"] {
        assert!(!line.contains(private), "{private} in {line}");
    }
}

fn conversation(session: Uuid) -> String {
    format!("conversation-{session}")
}

fn binding(call: &str) -> String {
    format!("codex:{call}")
}

/// The final result under the call's own id.
fn own_result(seat: &Seat) -> Value {
    let mut hook = seat.envelope(
        "exec_command",
        CALL,
        json!({"exit_code": 0, "output": "done"}),
    );
    hook["input_data"]["tool_input"] = json!({"cmd": "synthetic"});
    hook
}

/// The final result of the same call, read by a later poll with an id of its own.
fn polled_result(seat: &Seat) -> Value {
    let mut hook = seat.envelope(
        "write_stdin",
        POLL,
        json!({"exit_code": 0, "output": "done"}),
    );
    hook["input_data"]["tool_input"] = json!({"session_id": 7, "chars": ""});
    hook
}

/// A session with one open background call in `root`, everything stored for it, and state that is
/// not the call's: an overlap recorded with a peer.
fn background_call(root: &str) -> Value {
    json!({
        "task_tool_bindings": {binding(CALL): {
            "tool_name": "exec_command", "source": "codex", "pending": true, "background": true,
            "fences_switch": true, "anonymous": false, "started_at": STARTED, "task_id": TASK,
            "checkout_tasks": {root: TASK}, "aliases": ["codex:session:7"],
        }},
        "worktree_shell_calls": {CALL: {
            "root": root, "started_at": STARTED, "task_started_at": STARTED, "attributable": true,
            "overlapped": false, "dirty": {}, "registration": "27453000-0000-4000-8000-0000000000d1",
            "pending_receipt": true,
        }},
        "claimed_shell_snapshots": {CALL: {"checkout_root": root, "owned": {}}},
        "git_operation_ownership": {root: {"call_id": CALL, "pending": true}},
        "worktree_shell_overlaps": {root: ["peer.txt"]},
    })
}

/// The same call, whose shell entry waits for no separate receipt: its own result settles it.
fn call_without_receipt(root: &str) -> Value {
    let mut variables = background_call(root);
    variables["worktree_shell_calls"][CALL]["pending_receipt"] = json!(false);
    variables
}

/// Whether the session is credited with [`CHANGED`]. Every credit is listed here, with or without
/// a task.
fn credited(variables: &Value) -> bool {
    variables["session_edited_files"]
        .as_array()
        .is_some_and(|files| files.contains(&json!(CHANGED)))
}

/// A stored call that still waits for its result.
fn open(call: &Value) -> bool {
    call["pending"] == json!(true) || call["background"] == json!(true)
}

/// Nothing stored for `call` waits any more.
#[track_caller]
fn assert_closed(variables: &Value, call: &str, root: &str) {
    assert!(
        !open(&variables["task_tool_bindings"][binding(call)]),
        "{variables}"
    );
    assert!(
        variables["worktree_shell_calls"][call].is_null(),
        "{variables}"
    );
    assert!(
        variables["claimed_shell_snapshots"][call].is_null(),
        "{variables}"
    );
    assert!(
        !open(&variables["git_operation_ownership"][root]),
        "{variables}"
    );
}

/// The stored state without what belongs to calls.
fn uncalled(variables: &Value) -> Value {
    let mut rest = variables.clone();
    if let Some(rest) = rest.as_object_mut() {
        rest.retain(|key, value| !CALL_KEYS.contains(&key.as_str()) && !value.is_null());
    }
    rest
}
