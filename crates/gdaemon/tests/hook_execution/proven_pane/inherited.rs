//! A CLI may inherit the pane variables of another seat, as a background session does. Its hooks
//! then name a pane it does not sit in. Such a pane is neither stored nor kept, and an
//! unreadable proof changes nothing.

use gobby_sessions::compact_continuation::{CompactSeat, resolve_compact_seat};
use gobby_sessions::guarded_expiry::expire_if_paused_terminal_exited;
use gobby_sessions::hook_rows::HookMutationScope;

use super::super::NODE_PROJECT;
use super::*;

const PANE_REF: &str = "0:10:1:0";

fn block_on<T>(future: impl Future<Output = T>) -> Result<T> {
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(future))
}

/// What a hook of `cli` reports when its environment names the pane.
fn reported(cli: Cli) -> Value {
    let mut context = cli.context();
    context["gobby_pane_ref"] = json!(PANE_REF);
    context["term_program"] = json!("fixture-terminal");
    context
}

/// A live hook whose body reports the environment of `cli`.
fn reporting_hook(hub: &Hub, cli: Cli) -> Delivery {
    let mut input = hub_tool_call(&hub.project_dir);
    input["terminal_context"] = reported(cli);
    let mut delivery = Delivery::claude("pre-tool-use", EpochScope::Local, input)
        .header(SESSION)
        .peer(Some(cli.peer()));
    delivery.agent = Some(claims(SESSION, HUB));
    delivery
}

fn execute(hub: &Hub, statement: &str) -> Result<()> {
    connect_readwrite_without_grant(hub.database.url())?.batch_execute(statement)?;
    Ok(())
}

/// The other reported keys are still merged; the two pane keys are absent.
fn assert_no_pane_stored(hub: &Hub) -> Result<()> {
    let context = stored(hub)?.1;
    assert_eq!(context["term_program"], json!("fixture-terminal"), "merged");
    assert_eq!(context.get("gobby_terminal_id"), None, "the refused pane");
    assert_eq!(context.get("gobby_pane_ref"), None, "its reference");
    Ok(())
}

/// The session's own row before any hook: its CLI, and no pane.
fn unnamed(cli: Cli) -> Value {
    json!({"parent_pid": cli.pid, "parent_create_time": cli.birth})
}

/// Row 1. The inherited pane is never stored, on the first hook or a later one, and its holder
/// keeps it.
#[test]
fn an_inherited_pane_is_never_stored() -> Result<()> {
    let (shell, background) = (Shell::spawn(true)?, Shell::spawn(true)?);
    let hub = pane_hub(
        "claude",
        "active",
        &unnamed(background.cli),
        &shell,
        Some(OTHER_SESSION),
    )?;
    for _ in 0..2 {
        deliver(&hub, &reporting_hook(&hub, background.cli))?;
        assert_no_pane_stored(&hub)?;
        assert_pane(&hub, "active", Some(OTHER_SESSION))?;
    }
    Ok(())
}

/// Rows 1 and 5. The inherited pane belongs to another project, and an earlier hook stored it.
#[test]
fn a_stored_pane_of_another_project_is_removed() -> Result<()> {
    let (shell, background) = (Shell::spawn(true)?, Shell::spawn(true)?);
    let hub = pane_hub("claude", "active", &reported(background.cli), &shell, None)?;
    execute(
        &hub,
        &format!("UPDATE terminals SET project_id = '{NODE_PROJECT}' WHERE id = '{PANE}'"),
    )?;

    deliver(&hub, &reporting_hook(&hub, background.cli))?;

    assert_no_pane_stored(&hub)?;
    assert_pane(&hub, "active", None)
}

/// Row 5. A row that names another pane by now keeps it.
#[test]
fn a_refused_pane_leaves_another_stored_pane_alone() -> Result<()> {
    const NEWER: &str = "73737373-2222-4333-8444-555555555555";
    let (shell, background) = (Shell::spawn(true)?, Shell::spawn(true)?);
    let mut own = unnamed(background.cli);
    own["gobby_terminal_id"] = json!(NEWER);
    own["gobby_pane_ref"] = json!("0:3:0:0");
    let hub = pane_hub("claude", "active", &own, &shell, None)?;
    live_pane(&hub, NEWER, &background, Some(SESSION))?;

    deliver(&hub, &reporting_hook(&hub, background.cli))?;

    let context = stored(&hub)?.1;
    assert_eq!(context["gobby_terminal_id"], json!(NEWER));
    assert_eq!(context["gobby_pane_ref"], json!("0:3:0:0"));
    assert_pane(&hub, "active", None)
}

/// Row 6. A CLI without a readable tty, or a shell whose stamp names another process, proves
/// nothing: a stored pane stays and an unstored one is not added.
#[test]
fn an_unreadable_proof_changes_neither_key() -> Result<()> {
    for (case, with_tty, stamp_shift) in [("no tty", false, 0.0), ("stamp mismatch", true, 3600.0)]
    {
        for already_stored in [true, false] {
            let mut shell = Shell::spawn(true)?;
            shell.stamp -= stamp_shift;
            let caller = Shell::spawn(with_tty)?;
            let own = if already_stored {
                reported(caller.cli)
            } else {
                unnamed(caller.cli)
            };
            let hub = pane_hub("claude", "active", &own, &shell, None)?;

            deliver(&hub, &reporting_hook(&hub, caller.cli))?;

            let context = stored(&hub)?.1;
            let expected = already_stored.then(|| json!(PANE));
            assert_eq!(
                context.get("gobby_terminal_id"),
                expected.as_ref(),
                "{case}, stored before: {already_stored}"
            );
            let expected = already_stored.then(|| json!(PANE_REF));
            assert_eq!(context.get("gobby_pane_ref"), expected.as_ref(), "{case}");
            assert_eq!(context["term_program"], json!("fixture-terminal"), "{case}");
            assert_pane(&hub, "active", None)?;
        }
    }
    Ok(())
}

/// Row 9. Once the refused pane is gone from the row, its holder no longer decides whether this
/// session may compact.
#[test]
fn a_refused_pane_no_longer_blocks_compaction() -> Result<()> {
    let (shell, background) = (Shell::spawn(true)?, Shell::spawn(true)?);
    let own = reported(background.cli);
    let hub = pane_hub("claude", "active", &own, &shell, Some(OTHER_SESSION))?;

    deliver(&hub, &reporting_hook(&hub, background.cli))?;

    let scope = HookMutationScope {
        machine_id: uuid(HUB)?,
        project_id: uuid(PROJECT)?,
    };
    let seat = block_on(resolve_compact_seat(
        &hub.pool,
        scope,
        uuid(SESSION)?,
        ("claude", EXTERNAL),
        None,
    ))?
    .map_err(|error| anyhow!("the seat could not be read: {error:?}"))?;
    assert!(matches!(seat, CompactSeat::Bound), "another seat's pane");
    Ok(())
}

/// Row 10. The exit of the refused pane does not expire the session that inherited its name.
#[test]
fn the_exit_of_a_refused_pane_spares_the_session() -> Result<()> {
    let (shell, background) = (Shell::spawn(true)?, Shell::spawn(true)?);
    let own = reported(background.cli);
    let hub = pane_hub("claude", "active", &own, &shell, None)?;
    deliver(&hub, &reporting_hook(&hub, background.cli))?;
    execute(
        &hub,
        &format!(
            "UPDATE sessions SET status = 'paused' WHERE id = '{SESSION}';
             UPDATE terminals SET state = 'exited', locator = NULL, locator_key = NULL
             WHERE id = '{PANE}'"
        ),
    )?;
    let observed = connect_readwrite_without_grant(hub.database.url())?
        .query_one(
            "SELECT updated_at FROM sessions WHERE id = $1::text::uuid",
            &[&SESSION],
        )?
        .get(0);
    let sink: StatusSink = Arc::new(|_| {});

    let expired = block_on(expire_if_paused_terminal_exited(
        &hub.pool,
        uuid(SESSION)?,
        uuid(PANE)?,
        uuid(HUB)?,
        observed,
        Some("fixture-epoch"),
        &sink,
    ))?
    .map_err(|error| anyhow!("the expiry failed: {error:?}"))?;

    assert!(expired.is_none(), "expired by another seat's pane");
    assert_pane(&hub, "paused", None)
}

/// Row 7 (PASS at RED). A CLI that sits in the pane it names stores and binds it.
#[test]
fn a_cli_in_its_own_pane_stores_and_binds_it() -> Result<()> {
    let shell = Shell::spawn(true)?;
    let hub = pane_hub("claude", "active", &unnamed(shell.cli), &shell, None)?;

    deliver(&hub, &reporting_hook(&hub, shell.cli))?;

    let context = stored(&hub)?.1;
    assert_eq!(context["gobby_terminal_id"], json!(PANE));
    assert_eq!(context["gobby_pane_ref"], json!(PANE_REF));
    assert_pane(&hub, "active", Some(SESSION))
}

/// Row 8. A seat whose first proof was unreadable gets its pane from a later hook.
#[test]
fn a_later_hook_binds_after_an_unreadable_proof() -> Result<()> {
    let shell = Shell::spawn(true)?;
    let hub = pane_hub("claude", "expired", &unnamed(shell.cli), &shell, None)?;
    let shift = |sign: char| {
        format!(
            "UPDATE terminals SET process = jsonb_set(process, '{{start_time}}',
                 to_jsonb((process ->> 'start_time')::float8 {sign} 3600)) WHERE id = '{PANE}'"
        )
    };
    execute(&hub, &shift('-'))?;
    deliver(&hub, &reporting_hook(&hub, shell.cli))?;
    assert_eq!(stored(&hub)?.1.get("gobby_terminal_id"), None, "unproven");
    assert_pane(&hub, "active", None)?;

    execute(&hub, &shift('+'))?;
    deliver(&hub, &reporting_hook(&hub, shell.cli))?;

    assert_eq!(stored(&hub)?.1["gobby_terminal_id"], json!(PANE));
    assert_pane(&hub, "active", Some(SESSION))
}

/// Row 6. A hook without an attested peer, as a replayed one, proves nothing: a stored pane stays
/// and an unstored one is not added.
#[test]
fn a_hook_without_a_peer_changes_neither_key() -> Result<()> {
    let shell = Shell::spawn(true)?;
    for already_stored in [true, false] {
        let own = if already_stored {
            reported(shell.cli)
        } else {
            unnamed(shell.cli)
        };
        let hub = pane_hub("claude", "active", &own, &shell, None)?;

        deliver(&hub, &reporting_hook(&hub, shell.cli).peer(None))?;

        let context = stored(&hub)?.1;
        let case = format!("stored before: {already_stored}");
        let expected = already_stored.then(|| json!(PANE));
        assert_eq!(
            context.get("gobby_terminal_id"),
            expected.as_ref(),
            "{case}"
        );
        let expected = already_stored.then(|| json!(PANE_REF));
        assert_eq!(context.get("gobby_pane_ref"), expected.as_ref(), "{case}");
        assert_eq!(context["term_program"], json!("fixture-terminal"), "{case}");
        assert_pane(&hub, "active", None)?;
    }
    Ok(())
}

/// Row 7 (PASS at RED). `CLAUDE_JOB_DIR` is inherited like the pane variables, so it says nothing
/// about the CLI that carries it: an ordinary CLI in its own pane keeps the pane.
#[test]
fn an_inherited_job_directory_costs_a_cli_no_pane() -> Result<()> {
    let mut command = Command::new("/bin/sh");
    command
        .args([
            "-c",
            "/bin/sleep 120 & echo $!; /bin/sleep 120 & echo $!; wait",
        ])
        .env("CLAUDE_JOB_DIR", "/nonexistent/jobs/fixture");
    let shell = Shell::launch(command, true)?;
    let hub = pane_hub("claude", "active", &unnamed(shell.cli), &shell, None)?;

    for _ in 0..2 {
        deliver(&hub, &reporting_hook(&hub, shell.cli))?;

        let context = stored(&hub)?.1;
        assert_eq!(context["gobby_terminal_id"], json!(PANE));
        assert_eq!(context["gobby_pane_ref"], json!(PANE_REF));
        assert_pane(&hub, "active", Some(SESSION))?;
    }
    Ok(())
}

/// Row 7. The daemon proved this Codex seat's pane. Its hooks come from the shared worker, which
/// reports the pane variables it inherited; they do not replace the proven pane. The row records
/// no birth, so the thread's seat is unproven and the claim leaves the worker's variables in.
#[test]
fn a_shared_worker_leaves_a_proven_codex_pane_alone() -> Result<()> {
    const INHERITED: &str = "74747474-2222-4333-8444-555555555555";
    let (seat, worker) = (Shell::spawn(true)?, Shell::spawn(true)?);
    let mut own = reported(seat.cli);
    own.as_object_mut()
        .context("the reported context")?
        .remove("parent_create_time");
    let hub = pane_hub("codex", "active", &own, &seat, Some(SESSION))?;
    live_pane(&hub, INHERITED, &worker, None)?;
    connect_readwrite_without_grant(hub.database.url())?.execute(
        "INSERT INTO codex_thread_hosts (machine_id, external_id, host_pid, host_create_time)
         VALUES ($1, $2, $3, $4)",
        &[
            &HUB,
            &EXTERNAL,
            &i32::try_from(worker.cli.pid)?,
            &worker.cli.birth,
        ],
    )?;
    let mut input = hub_tool_call(&hub.project_dir);
    input["terminal_context"] = json!({
        "gobby_terminal_id": INHERITED,
        "gobby_pane_ref": "0:3:0:0",
        "term_program": "worker-terminal",
    });
    let claimant = PeerClaimant::SharedHost {
        parent_pid: worker.cli.pid,
        start: worker.cli.start(),
    };
    let delivery = Delivery::claude("PreToolUse", EpochScope::Local, input)
        .source("codex")
        .header(SESSION)
        .hub_key()
        .peer(Some(VerifiedSocketPeer::new(
            HOOK_PID,
            worker.cli.start(),
            Some(claimant),
        )));

    deliver(&hub, &delivery)?;

    let context = stored(&hub)?.1;
    assert_eq!(context["term_program"], json!("worker-terminal"), "merged");
    assert_eq!(context["gobby_terminal_id"], json!(PANE));
    assert_eq!(context["gobby_pane_ref"], json!(PANE_REF));
    assert_pane(&hub, "active", Some(SESSION))
}
