//! A replayed result whose file credit fails (#27453).
//!
//! The call is completed, its stored entry stays with the time the daemon completed it, and the
//! hook stays queued. Replays credit the files until ten minutes after that time.

use super::*;

/// A file that changes only after the call was completed.
const LATE: &str = "late.txt";
const NEXT_CALL: &str = "exec-2";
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
            "CREATE FUNCTION credit_fault() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN {action}; RETURN NEW; END $$;
             CREATE TRIGGER credit_fault BEFORE UPDATE ON session_variables FOR EACH ROW
             WHEN (NEW.variables -> '{key}' IS DISTINCT FROM OLD.variables -> '{key}')
             EXECUTE FUNCTION credit_fault()"
        ))
        .await?;
    Ok(())
}

async fn credit_works(seat: &Seat) -> Result<()> {
    seat.pool
        .get()
        .await?
        .batch_execute("DROP TRIGGER credit_fault ON session_variables")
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

/// One pass whose credit fails: the call is closed, and its hook and its entry stay.
async fn failed_pass(seat: &Seat) -> Result<Value> {
    seat.drain().await?;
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
        assert!(
            seat.pass_runs(FILE).await?,
            "the next pass credits the file"
        );
        let after = seat.variables(SESSION).await?;
        assert_eq!(after[RECORDED], json!([CHANGED]), "{after}");
        assert!(after["worktree_shell_calls"][CALL].is_null(), "{after}");
        Ok(())
    })
}

/// RED: the hook is not tried again. A file that was changed or deleted after the completion is
/// not credited, because the call cannot be shown to have left it like that.
#[test]
fn a_retried_credit_leaves_a_file_that_changed_after_the_completion() -> Result<()> {
    for deleted in [false, true] {
        with_inbox(async |seat| {
            refused_credit(seat).await?;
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
            assert!(
                seat.pass_runs(FILE).await?,
                "the next pass settles the call"
            );
            let after = seat.variables(SESSION).await?;
            assert!(!credited(&after), "deleted {deleted}: {after}");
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
        assert!(
            seat.pass_runs(FILE).await?,
            "the next pass settles the call"
        );
        let after = seat.variables(SESSION).await?;
        assert!(!credited(&after), "{after}");
        assert!(after["worktree_shell_calls"][CALL].is_null(), "{after}");
        assert_eq!(seat.variables(PEER).await?, taken);
        Ok(())
    })
}

/// RED: nothing reads the completion time. Without a usable one, or ten minutes after it, the hook
/// is settled, the files stay uncredited and one line says so.
#[test]
fn a_credit_is_not_retried_without_a_current_completion_time() -> Result<()> {
    for completed_at in [
        json!(now() - 601.0),
        json!(now() + 3_600.0),
        json!("unreadable"),
        Value::Null,
    ] {
        with_inbox(async |seat| {
            let (logs, _guard) = seat.logs()?;
            seat.store(SESSION, &completed_call(&seat.root, completed_at.clone()))
                .await?;
            write(seat, CHANGED, "changed")?;
            seat.queue(FILE, &own_result(seat))?;

            assert!(seat.pass_runs(FILE).await?, "{completed_at}: settled");
            let after = seat.variables(SESSION).await?;
            assert!(!credited(&after), "{completed_at}: {after}");
            let lines = logged(&logs, UNCREDITED)?;
            assert_eq!(lines.len(), 1, "{completed_at}: {lines:?}");
            assert!(!lines[0].contains("synthetic"), "{lines:?}");
            Ok(())
        })?;
    }
    Ok(())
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
            assert!(seat.pass_runs(FILE).await?, "{meanwhile:?}: settled");
            let after = seat.variables(SESSION).await?;
            assert_eq!(
                after[ADOPTED][TASK][&seat.root][CHANGED].is_string(),
                meanwhile == Meanwhile::Nothing,
                "{meanwhile:?}: {after}"
            );
            assert!(after["claimed_shell_snapshots"][CALL].is_null(), "{after}");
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

        assert!(
            seat.pass_runs(LATER_FILE).await?,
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
