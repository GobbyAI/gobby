//! A replayed result whose file credit fails (#27453).
//!
//! The call is completed, its stored entry stays with the time the daemon completed it, and the
//! hook stays queued. Replays credit the files until ten minutes after that time.

use super::*;

/// A file that changes only after the call was completed.
const LATE: &str = "late.txt";
/// The checkout's own untracked file. The stored first scan does not list it, so the call is
/// credited with it as well.
const PROJECT_FILE: &str = ".gobby/project.json";
const NEXT_CALL: &str = "exec-2";
const NEXT_TASK: &str = "27453000-0000-4000-8000-0000000000c2";
const UNCREDITED: &str = "Shell writes stay uncredited";
/// What the two steps of a credit write: the session's files, then the claimed task's hashes.
const RECORDED: &str = "session_edited_files";
const ADOPTED: &str = "task_edited_checkout_hashes";
const REFUSED: &str = "RAISE EXCEPTION 'credit refused'";

/// Runs `action` in the database whenever a write changes the stored `key`.
async fn on_write(seat: &Seat, key: &str, action: &str) -> Result<()> {
    seat.pool
        .get()
        .await?
        .batch_execute(&format!(
            "RESET ROLE;
             CREATE FUNCTION credit_fault() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN {action}; RETURN NEW; END $$;
             CREATE TRIGGER credit_fault BEFORE UPDATE ON session_variables FOR EACH ROW
             WHEN (NEW.variables -> '{key}' IS DISTINCT FROM OLD.variables -> '{key}')
             EXECUTE FUNCTION credit_fault();
             SET ROLE gobby_daemon_runtime"
        ))
        .await?;
    Ok(())
}

async fn credit_works(seat: &Seat) -> Result<()> {
    seat.pool
        .get()
        .await?
        .batch_execute(
            "RESET ROLE;
             DROP TRIGGER credit_fault ON session_variables;
             SET ROLE gobby_daemon_runtime",
        )
        .await?;
    Ok(())
}

fn now() -> f64 {
    chrono::Utc::now().timestamp_millis() as f64 / 1000.0
}

fn write(seat: &Seat, file: &str, text: &str) -> Result<()> {
    Ok(fs::write(Path::new(&seat.root).join(file), text)?)
}

/// The call after its completion: only the credit of its files is still owed.
fn completed_call(root: &str, completed_at: Value) -> Value {
    let mut variables = call_without_receipt(root);
    let call = &mut variables["task_tool_bindings"][binding(CALL)];
    call["pending"] = json!(false);
    call["background"] = json!(false);
    variables["worktree_shell_calls"][CALL]["completed_at"] = completed_at;
    variables
}

/// One pass over the inbox, to its end. The restart barrier can leave its last pass running, and
/// that one would still work on what a test changes next.
async fn whole_pass(seat: &Seat) -> Result<()> {
    let door = seat.fixture.served.door.as_ref().context("a hook door")?;
    door.inbox_drain()
        .context("an inbox drain")?
        .drain_once(HORIZON)
        .await
        .map_err(|error| anyhow::anyhow!("the pass failed: {error:?}"))?;
    Ok(())
}

/// Whether `done` holds after a whole pass. On a busy machine a pass can be cut at its time limit,
/// so there are up to three. A run that needed more than one says so.
async fn passes_until(seat: &Seat, done: impl AsyncFn() -> Result<bool>) -> Result<bool> {
    for pass in 1..=3 {
        whole_pass(seat).await?;
        let done = done().await?;
        if pass > 1 {
            println!("PASSES needed more than one: pass {pass}, done {done}");
        }
        if done {
            return Ok(true);
        }
        assert!(seat.queued(FILE), "an unsettled hook stays queued");
    }
    Ok(false)
}

async fn settles(seat: &Seat) -> Result<bool> {
    passes_until(seat, async || seat.ran(FILE).await).await
}

/// A pass whose credit fails: the call is closed, and its hook and its entry stay.
async fn failed_pass(seat: &Seat) -> Result<Value> {
    let closed = passes_until(seat, async || {
        let variables = seat.variables(SESSION).await?;
        Ok(!open(&variables["task_tool_bindings"][binding(CALL)]))
    })
    .await?;
    assert!(closed, "a pass closes the call");
    assert!(seat.queued(FILE), "the hook waits for its credit");
    assert!(!seat.ran(FILE).await?);
    let failed = seat.variables(SESSION).await?;
    assert!(
        !open(&failed["task_tool_bindings"][binding(CALL)]),
        "{failed}"
    );
    Ok(failed)
}

/// A call that changed [`CHANGED`] and whose first credit was refused.
async fn refused_credit(seat: &Seat) -> Result<Value> {
    seat.store(SESSION, &call_without_receipt(&seat.root))
        .await?;
    write(seat, CHANGED, "changed")?;
    on_write(seat, RECORDED, REFUSED).await?;
    seat.queue(FILE, &own_result(seat))?;
    let failed = failed_pass(seat).await?;
    assert!(!credited(&failed), "{failed}");
    Ok(failed)
}

/// RED: the failed credit is swallowed, the hook counts as run and the file is never credited.
/// The call started long ago, so only its completion time can keep the entry.
#[test]
fn a_failed_credit_is_tried_again_and_applied_once() -> Result<()> {
    with_inbox(async |seat| {
        let before = now();
        let first = refused_credit(seat).await?;
        let completed = first["worktree_shell_calls"][CALL]["completed_at"].clone();
        assert!(
            completed
                .as_f64()
                .is_some_and(|at| at >= before && at <= now()),
            "{first}"
        );

        let second = failed_pass(seat).await?;
        assert_eq!(
            second["worktree_shell_calls"][CALL]["completed_at"], completed,
            "a later try keeps the first completion time"
        );

        write(seat, LATE, "late")?;
        credit_works(seat).await?;
        assert!(settles(seat).await?, "the next pass credits the file");
        let after = seat.variables(SESSION).await?;
        assert_eq!(after[RECORDED], json!([PROJECT_FILE, CHANGED]), "{after}");
        assert!(after["worktree_shell_calls"][CALL].is_null(), "{after}");
        Ok(())
    })
}

/// RED: the hook is not tried again. A file that was changed or deleted after the completion is
/// not credited, because the call cannot be shown to have left it like that. One line says so,
/// whether or not the call also has a snapshot entry.
#[test]
fn a_retried_credit_leaves_a_file_that_changed_after_the_completion() -> Result<()> {
    for (deleted, snapshot) in [(false, true), (true, true), (false, false)] {
        with_inbox(async |seat| {
            let failed = refused_credit(seat).await?;
            assert!(
                failed["claimed_shell_snapshots"][CALL].is_object(),
                "{failed}"
            );
            if !snapshot {
                seat.pool
                    .get()
                    .await?
                    .execute(
                        "UPDATE session_variables
                         SET variables = variables - 'claimed_shell_snapshots'
                         WHERE session_id = $1",
                        &[&SESSION],
                    )
                    .await?;
            }
            if deleted {
                // Git still lists the staged file once it is gone.
                let staged = std::process::Command::new("git")
                    .args(["add", CHANGED])
                    .current_dir(&seat.root)
                    .status()?;
                ensure!(staged.success(), "git add");
                fs::remove_file(Path::new(&seat.root).join(CHANGED))?;
            } else {
                write(seat, CHANGED, "changed again")?;
            }
            credit_works(seat).await?;
            let (logs, _guard) = seat.logs()?;
            assert!(settles(seat).await?, "the next pass settles the call");
            let after = seat.variables(SESSION).await?;
            let case = format!("deleted {deleted}, snapshot {snapshot}");
            assert!(!credited(&after), "{case}: {after}");
            let lines = logged(&logs, UNCREDITED)?;
            assert_eq!(lines.len(), 1, "{case}: {lines:?}");
            Ok(())
        })?;
    }
    Ok(())
}

/// RED: the hook is not tried again. A file that another live session took meanwhile stays theirs.
#[test]
fn a_retried_credit_leaves_a_file_another_session_took() -> Result<()> {
    with_inbox(async |seat| {
        refused_credit(seat).await?;
        let taken = json!({
            "session_dirty_files": [CHANGED],
            "session_dirty_file_checkouts": {&seat.root: [CHANGED]},
        });
        seat.store(PEER, &taken).await?;
        credit_works(seat).await?;
        assert!(settles(seat).await?, "the next pass settles the call");
        let after = seat.variables(SESSION).await?;
        assert!(!credited(&after), "{after}");
        assert!(after["worktree_shell_calls"][CALL].is_null(), "{after}");
        assert_eq!(seat.variables(PEER).await?, taken);
        Ok(())
    })
}

/// The session claims another task between the call and the retry. The retry credits the task that
/// was selected when the call started, or no task once that claim is gone, and never the new one.
#[test]
fn a_retried_credit_never_goes_to_a_task_claimed_meanwhile() -> Result<()> {
    for still_claimed in [true, false] {
        with_inbox(async |seat| {
            seat.pool
                .get()
                .await?
                .batch_execute(&format!(
                    "INSERT INTO tasks (id, project_id, seq_num, title, claimed_by_session_id)
                     VALUES ('{TASK}', '{PROJECT}', 1, 'Fixture', '{SESSION}'),
                            ('{NEXT_TASK}', '{PROJECT}', 2, 'Next', NULL)"
                ))
                .await?;
            refused_credit(seat).await?;

            let mut claims = json!({NEXT_TASK: "#2"});
            if still_claimed {
                claims[TASK] = json!("#1");
            }
            let claimed = json!({
                "claimed_tasks": claims,
                "active_task_id": NEXT_TASK,
                "task_selection_history": [
                    {"task_id": NEXT_TASK, "epoch": chrono::Utc::now().to_rfc3339()},
                ],
            });
            let client = seat.pool.get().await?;
            client
                .execute(
                    "UPDATE tasks SET claimed_by_session_id =
                         CASE WHEN id::text = $2 OR $3 THEN $1::uuid END
                     WHERE id::text = ANY(ARRAY[$2, $4])",
                    &[&SESSION, &NEXT_TASK, &still_claimed, &TASK],
                )
                .await?;
            credit_works(seat).await?;
            client
                .execute(
                    "UPDATE session_variables SET variables = variables || $2
                     WHERE session_id = $1",
                    &[&SESSION, &claimed],
                )
                .await?;
            drop(client);

            assert!(settles(seat).await?, "the next pass credits the file");
            let after = seat.variables(SESSION).await?;
            assert!(credited(&after), "{after}");
            let files = &after["task_edited_files"];
            assert!(files[NEXT_TASK].is_null(), "{after}");
            assert_eq!(
                files[TASK] == json!([PROJECT_FILE, CHANGED]),
                still_claimed,
                "claimed {still_claimed}: {after}"
            );
            Ok(())
        })?;
    }
    Ok(())
}

/// A newer turn archives the hook that waits for its credit. Nothing tries again after that, so the
/// entry ends with it, and one line says that the files stay uncredited.
#[test]
fn an_owed_credit_ends_with_its_archived_hook_and_says_so() -> Result<()> {
    with_inbox(async |seat| {
        refused_credit(seat).await?;
        credit_works(seat).await?;
        let (logs, _guard) = seat.logs()?;
        seat.new_turn(SESSION).await?;
        passes_until(seat, async || Ok(seat.archived()? > 0)).await?;

        assert_eq!(seat.archived()?, 1);
        assert!(!seat.ran(FILE).await?);
        let after = seat.variables(SESSION).await?;
        assert!(!credited(&after), "{after}");
        assert!(after["worktree_shell_calls"][CALL].is_null(), "{after}");
        assert!(after["claimed_shell_snapshots"][CALL].is_null(), "{after}");
        let lines = logged(&logs, UNCREDITED)?;
        assert_eq!(lines.len(), 1, "{lines:?}");
        for named in [CALL, &seat.root, &SESSION.to_string()] {
            assert!(lines[0].contains(named), "{named} not in {}", lines[0]);
        }
        assert!(!lines[0].contains("synthetic"), "{}", lines[0]);
        Ok(())
    })
}

/// The project no longer has the checkout when the retry runs. The call's entries end with the retry,
/// and one line says that the files stay uncredited.
#[test]
fn an_owed_credit_ends_with_its_checkout_and_says_so() -> Result<()> {
    with_inbox(async |seat| {
        refused_credit(seat).await?;
        credit_works(seat).await?;
        seat.pool
            .get()
            .await?
            .batch_execute("DELETE FROM project_checkouts")
            .await?;
        let (logs, _guard) = seat.logs()?;

        assert!(settles(seat).await?, "the retry settles the hook");
        let after = seat.variables(SESSION).await?;
        assert!(!credited(&after), "{after}");
        assert!(after["worktree_shell_calls"][CALL].is_null(), "{after}");
        assert!(after["claimed_shell_snapshots"][CALL].is_null(), "{after}");
        assert_eq!(logged(&logs, UNCREDITED)?.len(), 1);
        Ok(())
    })
}

/// RED: nothing reads the completion time. The file changed while the call ran, so only the time
/// decides. Without a usable one, or ten minutes after it, the hook is settled, the file stays
/// uncredited and one line names the call, its checkout and its session. The call started days ago, which counts for nothing.
#[test]
fn a_credit_is_retried_only_with_a_current_completion_time() -> Result<()> {
    type CompletedAt = fn() -> Value;
    let cases: [(&str, CompletedAt); 5] = [
        ("590 s ago", || json!(now() - 590.0)),
        ("601 s ago", || json!(now() - 601.0)),
        ("in the future", || json!(now() + 3_600.0)),
        ("unreadable", || json!("unreadable")),
        ("missing", || Value::Null),
    ];
    let mut seen = Vec::new();
    for (case, completed_at) in cases {
        with_inbox(async |seat| {
            let (logs, _guard) = seat.logs()?;
            write(seat, CHANGED, "changed")?;
            // Both files of the call are older than every completion.
            for file in [CHANGED, PROJECT_FILE] {
                fs::File::options()
                    .write(true)
                    .open(Path::new(&seat.root).join(file))?
                    .set_modified(SystemTime::now() - std::time::Duration::from_secs(700))?;
            }
            seat.queue(FILE, &own_result(seat))?;
            seat.store(SESSION, &completed_call(&seat.root, completed_at()))
                .await?;

            let settled = settles(seat).await?;
            let credit = credited(&seat.variables(SESSION).await?);
            let lines = logged(&logs, UNCREDITED)?;
            let session = SESSION.to_string();
            for line in &lines {
                for named in [CALL, &seat.root, &session] {
                    assert!(line.contains(named), "{named} not in {line}");
                }
                assert!(!line.contains("synthetic"), "the command is in {line}");
            }
            seen.push((case, settled, credit, lines.len()));
            Ok(())
        })?;
    }
    assert_eq!(
        seen,
        cases.map(|(case, _)| {
            let current = case == "590 s ago";
            (case, true, current, usize::from(!current))
        }),
        "settled, credited, warnings"
    );
    Ok(())
}

/// Waits until another connection tries a checkout lock. False once the pass ended without a try.
async fn tries_a_checkout(
    client: &tokio_postgres::Client,
    drained: &std::cell::Cell<bool>,
) -> Result<bool> {
    while !drained.get() {
        client
            .batch_execute("SELECT pg_stat_clear_snapshot()")
            .await?;
        let tried = client
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                     WHERE datname = current_database() AND pid <> pg_backend_pid()
                       AND query LIKE '%pg_try_advisory_xact_lock%')",
                &[],
            )
            .await?
            .try_get(0)?;
        if tried {
            return Ok(true);
        }
    }
    Ok(false)
}

/// RED: the hook is not tried again. The lease is taken over while the retry waits for the
/// checkout, which is freed only after the successor's gate: the retry writes no credit, and the
/// entry and the hook stay for the successor.
#[test]
fn a_retried_credit_writes_nothing_once_its_lease_is_superseded() -> Result<()> {
    with_inbox(async |seat| {
        let failed = refused_credit(seat).await?;
        credit_works(seat).await?;
        // Taken out of the pool, whose two connections the pass needs. Only the login role sees
        // another connection's query text.
        let held = deadpool_postgres::Object::take(seat.pool.get().await?);
        let checkout = format!(
            "hashtextextended('hook-shell:{}:{PROJECT}:{}', 0)",
            seat.fixture.hub, seat.root
        );
        held.batch_execute(&format!("RESET ROLE; SELECT pg_advisory_lock({checkout})"))
            .await?;
        let gate = WriteFence::new(DEPLOYMENT, 1).key();
        let drained = std::cell::Cell::new(false);
        let (_, superseded) = tokio::join!(
            async {
                // The pass itself may refuse as well.
                let _ = whole_pass(seat).await;
                drained.set(true);
            },
            async {
                let tried = tries_a_checkout(&held, &drained).await?;
                held.batch_execute(&format!(
                    "UPDATE deployment_runtime SET fencing_epoch = 2
                     WHERE deployment_token = '{DEPLOYMENT}'"
                ))
                .await?;
                // The successor's gate waits for a try that was admitted under the old epoch.
                held.batch_execute(&format!("SELECT pg_advisory_xact_lock({gate})"))
                    .await?;
                held.batch_execute(&format!("SELECT pg_advisory_unlock({checkout})"))
                    .await?;
                anyhow::Ok(tried)
            }
        );
        let tried = superseded?;
        drop(held);
        assert!(seat.queued(FILE), "the hook waits for the successor");
        assert!(!seat.ran(FILE).await?);
        let after = seat.variables(SESSION).await?;
        assert!(!credited(&after), "{after}");
        assert_eq!(
            after["worktree_shell_calls"][CALL],
            failed["worktree_shell_calls"][CALL]
        );
        assert!(tried, "the retry waited for the checkout");
        Ok(())
    })
}

/// How many messages were sent and how many task links and claims exist.
async fn sent_and_claimed(seat: &Seat) -> Result<(i64, i64, i64)> {
    let row = seat
        .pool
        .get()
        .await?
        .query_one(
            "SELECT (SELECT count(*) FROM inter_session_messages),
                    (SELECT count(*) FROM session_tasks),
                    (SELECT count(*) FROM tasks WHERE claimed_by_session_id IS NOT NULL)",
            &[],
        )
        .await?;
    Ok((row.try_get(0)?, row.try_get(1)?, row.try_get(2)?))
}

/// What happens between a refused adoption and its retry.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Meanwhile {
    Nothing,
    TenMinutes,
    AnotherChange,
}

/// RED: a refused adoption is swallowed. The shell entry is settled by then, so the completion time
/// has to stay with the snapshot of the claimed files.
#[test]
fn a_refused_adoption_is_tried_again_until_its_time_ends() -> Result<()> {
    for meanwhile in [
        Meanwhile::Nothing,
        Meanwhile::TenMinutes,
        Meanwhile::AnotherChange,
    ] {
        with_inbox(async |seat| {
            seat.pool
                .get()
                .await?
                .batch_execute(&format!(
                    "INSERT INTO tasks (id, project_id, seq_num, title, claimed_by_session_id)
                     VALUES ('{TASK}', '{PROJECT}', 1, 'Fixture', '{SESSION}')"
                ))
                .await?;
            let mut stored = call_without_receipt(&seat.root);
            stored["claimed_shell_snapshots"][CALL]["owned"] =
                json!({CHANGED: {"task_id": TASK, "digest": "before"}});
            seat.store(SESSION, &stored).await?;
            write(seat, CHANGED, "changed")?;
            on_write(seat, ADOPTED, REFUSED).await?;
            seat.queue(FILE, &own_result(seat))?;
            let failed = failed_pass(seat).await?;
            assert!(
                failed["claimed_shell_snapshots"][CALL]["completed_at"].is_f64(),
                "{failed}"
            );
            let sent = sent_and_claimed(seat).await?;

            credit_works(seat).await?;
            match meanwhile {
                Meanwhile::Nothing => {}
                Meanwhile::TenMinutes => {
                    seat.pool
                        .get()
                        .await?
                        .execute(
                            "UPDATE session_variables SET variables = jsonb_set(variables,
                                 ARRAY['claimed_shell_snapshots', $2, 'completed_at'], $3)
                             WHERE session_id = $1",
                            &[&SESSION, &CALL, &json!(now() - 601.0)],
                        )
                        .await?;
                }
                Meanwhile::AnotherChange => write(seat, CHANGED, "changed again")?,
            }
            assert!(settles(seat).await?, "{meanwhile:?}: settled");
            let after = seat.variables(SESSION).await?;
            assert_eq!(
                after[ADOPTED][TASK][&seat.root][CHANGED].is_string(),
                meanwhile == Meanwhile::Nothing,
                "{meanwhile:?}: {after}"
            );
            assert!(after["claimed_shell_snapshots"][CALL].is_null(), "{after}");
            assert_eq!(
                sent_and_claimed(seat).await?,
                sent,
                "a repeated pass sends and claims nothing"
            );
            Ok(())
        })?;
    }
    Ok(())
}

/// A claimed file that cannot be read costs the call's other files nothing: a changed one is still
/// adopted, and one line says that something is not. A deleted one is adopted by the first try only,
/// because a missing file cannot show a retry that it is as the call left it.
#[test]
fn an_unreadable_claimed_file_costs_no_other_file_its_adoption() -> Result<()> {
    const GONE: &str = "gone.txt";
    const FOLDER: &str = "folder";
    for refused_first in [false, true] {
        with_inbox(async |seat| {
            seat.pool
                .get()
                .await?
                .batch_execute(&format!(
                    "INSERT INTO tasks (id, project_id, seq_num, title, claimed_by_session_id)
                     VALUES ('{TASK}', '{PROJECT}', 1, 'Fixture', '{SESSION}')"
                ))
                .await?;
            let mut stored = call_without_receipt(&seat.root);
            let owned = json!({"task_id": TASK, "digest": "before"});
            stored["claimed_shell_snapshots"][CALL]["owned"] =
                json!({CHANGED: owned, GONE: owned, FOLDER: owned});
            seat.store(SESSION, &stored).await?;
            write(seat, CHANGED, "changed")?;
            fs::create_dir(Path::new(&seat.root).join(FOLDER))?;
            seat.queue(FILE, &own_result(seat))?;
            let (logs, _guard) = seat.logs()?;

            if refused_first {
                on_write(seat, ADOPTED, REFUSED).await?;
                failed_pass(seat).await?;
                credit_works(seat).await?;
            } else {
                whole_pass(seat).await?;
            }
            let first_try = seat.ran(FILE).await?;
            assert!(first_try || settles(seat).await?);

            let after = seat.variables(SESSION).await?;
            let adopted = &after[ADOPTED][TASK][&seat.root];
            assert!(adopted[CHANGED].is_string(), "{after}");
            assert!(adopted.get(FOLDER).is_none(), "{after}");
            let gone = adopted.get(GONE);
            if first_try {
                assert_eq!(gone, Some(&Value::Null), "{after}");
            } else if refused_first {
                assert_eq!(gone, None, "{after}");
            } else {
                // The busy machine cut the first pass, before or after its adoption.
                assert!(gone.is_none_or(Value::is_null), "{after}");
            }
            assert_eq!(logged(&logs, UNCREDITED)?.len(), 1);
            Ok(())
        })?;
    }
    Ok(())
}

/// A credit that hangs ends with an error at its own limit. A replay that is cut instead would
/// hold up every later hook of the session for the whole pass.
#[test]
fn a_hanging_credit_holds_up_no_later_hook_of_its_session() -> Result<()> {
    with_inbox(async |seat| {
        seat.store(SESSION, &call_without_receipt(&seat.root))
            .await?;
        write(seat, CHANGED, "changed")?;
        on_write(seat, RECORDED, "PERFORM pg_sleep(30)").await?;
        seat.queue(FILE, &own_result(seat))?;
        let mut next = own_result(seat);
        next["input_data"]["tool_use_id"] = json!(NEXT_CALL);
        seat.queue(LATER_FILE, &next)?;

        whole_pass(seat).await?;
        assert!(
            seat.ran(LATER_FILE).await?,
            "the same pass runs the session's next hook"
        );
        assert!(seat.queued(FILE), "the hook waits for its credit");
        let after = seat.variables(SESSION).await?;
        assert!(
            !open(&after["task_tool_bindings"][binding(CALL)]),
            "{after}"
        );
        assert!(!credited(&after), "{after}");
        Ok(())
    })
}
