//! #27453: a shell settlement that uses up its cutoff must not leave the call open.

use super::*;
use crate::hook_handlers::after_tool::after_tool;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Settlement {
    Finishes,
    /// Another transaction keeps the checkout's shell lock until the handler returns, so the
    /// scan runs into its cutoff.
    ScanCut,
    /// The cutoff has passed before the job tree is read.
    JobTreeCut,
    /// The delivery's owner no longer matches its session.
    Refused,
}

/// Runs the after-tool handler of [`SHELL_CALL`].
fn settled_call(settlement: Settlement) -> anyhow::Result<()> {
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
        if settlement == Settlement::ScanCut {
            ShellWait::Checkout.hold(&holder, &root).await?;
        }
        let mut event = tool_event(
            HookEventType::AfterTool,
            json!({"tool_name": "Bash", "tool_input": {"command": "synthetic"}}),
        );
        event
            .metadata
            .insert("_platform_session_id".into(), json!(SESSION.to_string()));
        let binding = WakeBinding {
            external_id: if settlement == Settlement::Refused {
                "another-conversation"
            } else {
                EXTERNAL
            },
            ..owner()
        };
        let spare = Duration::from_secs(30);
        let cutoff = Instant::now()
            + match settlement {
                Settlement::Finishes | Settlement::Refused => spare,
                Settlement::ScanCut => SHELL_TEST_CUTOFF,
                Settlement::JobTreeCut => Duration::ZERO,
            };
        let deadline = cutoff + spare;
        let turns = RecordedTurns::default();
        let outcome = with_tools_at(
            pool,
            &turns,
            Some(binding),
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
            settlement != Settlement::Finishes,
            "only a finished settlement drops its receipt: {after}"
        );
        let cut = matches!(settlement, Settlement::ScanCut | Settlement::JobTreeCut);
        // A cut settlement needs no clock: its lock is held until the handler returned, or its
        // cutoff had passed at the start. The last try may end just before the cutoff.
        assert!(cut || now < cutoff, "the settlement's cutoff");
        assert_eq!(
            after["worktree_shell_calls"][SHELL_CALL]["completed_at"].is_f64(),
            cut,
            "a completed call that still owes its credit keeps its completion time: {after}"
        );
        assert_eq!(
            (
                outcome.is_err(),
                &after["task_tool_bindings"][&key]["pending"]
            ),
            (
                settlement != Settlement::Finishes,
                &json!(settlement == Settlement::Refused)
            ),
            "a cut credit fails the hook, and only a refused owner leaves the call open: {outcome:?}"
        );
        Ok(())
    })
}

#[test]
fn a_shell_call_whose_scan_finishes_is_completed() -> anyhow::Result<()> {
    settled_call(Settlement::Finishes)
}

#[test]
fn a_shell_call_whose_scan_is_cut_is_still_completed() -> anyhow::Result<()> {
    settled_call(Settlement::ScanCut)
}

#[test]
fn a_shell_call_whose_job_tree_is_cut_is_still_completed() -> anyhow::Result<()> {
    settled_call(Settlement::JobTreeCut)
}

#[test]
fn a_refused_owner_completes_no_shell_call() -> anyhow::Result<()> {
    settled_call(Settlement::Refused)
}
