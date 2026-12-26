//! A replayed result whose file credit fails (#27453).
//!
//! The call is completed, its shell entry stays with the time it finished, and the hook stays
//! queued. Replays credit the files until ten minutes after that time.

use super::*;

/// A file that changes only after the call finished.
const LATE: &str = "late.txt";
const NEXT_CALL: &str = "exec-2";
const UNCREDITED: &str = "Shell writes stay uncredited";

/// Runs `action` in the database whenever a session is credited with a file.
async fn on_credit(seat: &Seat, action: &str) -> Result<()> {
    seat.pool
        .get()
        .await?
        .batch_execute(&format!(
            "CREATE FUNCTION credit_fault() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN {action}; RETURN NEW; END $$;
             CREATE TRIGGER credit_fault BEFORE UPDATE ON session_variables FOR EACH ROW
             WHEN (NEW.variables -> 'session_edited_files'
                   IS DISTINCT FROM OLD.variables -> 'session_edited_files')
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

/// The call after its completion: only the credit of its files is still owed.
fn finished_call(root: &str, finished_at: Value) -> Value {
    let mut variables = call_without_receipt(root);
    let call = &mut variables["task_tool_bindings"][binding(CALL)];
    call["pending"] = json!(false);
    call["background"] = json!(false);
    variables["worktree_shell_calls"][CALL]["finished_at"] = finished_at;
    variables
}

/// RED: the failed credit is swallowed, the hook counts as run and the file is never credited.
#[test]
fn a_failed_credit_is_tried_again_and_applied_once() -> Result<()> {
    with_inbox(async |seat| {
        seat.store(SESSION, &call_without_receipt(&seat.root))
            .await?;
        fs::write(Path::new(&seat.root).join(CHANGED), "changed")?;
        on_credit(seat, "RAISE EXCEPTION 'credit refused'").await?;
        seat.queue(FILE, &own_result(seat))?;

        let before = now();
        seat.drain().await?;
        assert!(seat.queued(FILE), "the hook waits for its credit");
        assert!(!seat.ran(FILE).await?);
        let failed = seat.variables(SESSION).await?;
        assert!(
            !open(&failed["task_tool_bindings"][binding(CALL)]),
            "{failed}"
        );
        assert!(!credited(&failed), "{failed}");
        let finished = &failed["worktree_shell_calls"][CALL]["finished_at"];
        assert!(
            finished
                .as_f64()
                .is_some_and(|at| at >= before && at <= now()),
            "{failed}"
        );

        fs::write(Path::new(&seat.root).join(LATE), "late")?;
        credit_works(seat).await?;
        assert!(
            seat.pass_runs(FILE).await?,
            "the next pass credits the file"
        );
        let after = seat.variables(SESSION).await?;
        assert_eq!(after["session_edited_files"], json!([CHANGED]), "{after}");
        assert!(after["worktree_shell_calls"][CALL].is_null(), "{after}");
        Ok(())
    })
}

/// RED: the hook is not tried again. A file that another live session took meanwhile stays theirs.
#[test]
fn a_retried_credit_leaves_a_file_another_session_took() -> Result<()> {
    with_inbox(async |seat| {
        seat.store(SESSION, &call_without_receipt(&seat.root))
            .await?;
        fs::write(Path::new(&seat.root).join(CHANGED), "changed")?;
        on_credit(seat, "RAISE EXCEPTION 'credit refused'").await?;
        seat.queue(FILE, &own_result(seat))?;
        seat.drain().await?;
        assert!(seat.queued(FILE), "the hook waits for its credit");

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

/// RED: nothing reads the finish time. Without a usable one, or ten minutes after it, the hook is
/// settled, the files stay uncredited and one line says so.
#[test]
fn a_credit_is_not_retried_without_a_current_finish_time() -> Result<()> {
    for finished_at in [
        json!(now() - 601.0),
        json!(now() + 3_600.0),
        json!("unreadable"),
        Value::Null,
    ] {
        with_inbox(async |seat| {
            let (logs, _guard) = seat.logs()?;
            seat.store(SESSION, &finished_call(&seat.root, finished_at.clone()))
                .await?;
            fs::write(Path::new(&seat.root).join(CHANGED), "changed")?;
            seat.queue(FILE, &own_result(seat))?;

            assert!(seat.pass_runs(FILE).await?, "{finished_at}: settled");
            let after = seat.variables(SESSION).await?;
            assert!(!credited(&after), "{finished_at}: {after}");
            let lines = logged(&logs, UNCREDITED)?;
            assert_eq!(lines.len(), 1, "{finished_at}: {lines:?}");
            assert!(!lines[0].contains("synthetic"), "{lines:?}");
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
        fs::write(Path::new(&seat.root).join(CHANGED), "changed")?;
        on_credit(seat, "PERFORM pg_sleep(30)").await?;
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
