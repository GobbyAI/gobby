//! #27453: a shell scan that uses up its settlement cutoff must not leave the call open.

use super::*;
use crate::hook_handlers::after_tool::after_tool;

/// Runs the after-tool handler of [`SHELL_CALL`]. With `held`, another transaction keeps the
/// checkout's shell lock until the handler returns, so the scan runs into its cutoff.
fn settled_call(held: bool) -> anyhow::Result<()> {
    let (checkout, root) = shell_checkout()?;
    let key = format!("codex:{SHELL_CALL}");
    let seeded = json!({
        "worktree_shell_calls": {SHELL_CALL: {
            "root": &root, "started_at": OffsetDateTime::now_utc().unix_timestamp() as f64,
            "attributable": true, "overlapped": false, "dirty": {}, "registration": Uuid::new_v4()
        }},
        "claimed_shell_snapshots": {SHELL_CALL: {"checkout_root": &root, "owned": {}}},
        "task_tool_bindings": {&key: {"tool_name": "Bash", "pending": true}},
    });
    with_pool(seeded, async |pool| {
        let mut client = pool.get().await?;
        client.execute(
            "INSERT INTO project_checkouts (machine_id, project_id, root_path) VALUES ($1, $2, $3)",
            &[&HUB, &PROJECT, &root],
        ).await?;
        std::fs::write(checkout.path().join("edited.txt"), "original shell edit\n")?;
        let holder = client.build_transaction().start().await?;
        if held {
            ShellWait::Checkout.hold(&holder, &root).await?;
        }
        let mut event = tool_event(
            HookEventType::AfterTool,
            json!({"tool_name": "Bash", "tool_input": {"command": "synthetic"}}),
        );
        event
            .metadata
            .insert("_platform_session_id".into(), json!(SESSION.to_string()));
        let spare = Duration::from_secs(30);
        let cutoff = Instant::now() + if held { SHELL_TEST_CUTOFF } else { spare };
        let deadline = cutoff + spare;
        let turns = RecordedTurns::default();
        let outcome = with_tools_at(
            pool,
            &turns,
            Some(owner()),
            Some(SHELL_CALL),
            (deadline, Some(cutoff)),
            LaneShellLedger,
            async |tools| after_tool(&mut event, tools).await,
        )
        .await;
        let now = Instant::now();
        holder.rollback().await?;
        drop(client);

        assert!(now < deadline, "the delivery itself ran out of time");
        let after = variables(pool).await?;
        assert_eq!(
            after["worktree_shell_calls"][SHELL_CALL].is_object(),
            held,
            "the scan must be cut exactly when its lock is held: {after}"
        );
        assert_eq!(now >= cutoff, held, "the scan's cutoff");
        assert_eq!(
            (
                outcome.is_ok(),
                &after["task_tool_bindings"][&key]["pending"]
            ),
            (true, &json!(false)),
            "the finished call stays open: {outcome:?}"
        );
        Ok(())
    })
}

/// Control, passes on RED.
#[test]
fn a_shell_call_whose_scan_finishes_is_completed() -> anyhow::Result<()> {
    settled_call(false)
}

/// FAIL at RED: the completion starts with the cutoff that the scan has used up, so the hook
/// fails and the call stays open, although the delivery has time left.
#[test]
fn a_shell_call_whose_scan_is_cut_is_still_completed() -> anyhow::Result<()> {
    settled_call(true)
}
