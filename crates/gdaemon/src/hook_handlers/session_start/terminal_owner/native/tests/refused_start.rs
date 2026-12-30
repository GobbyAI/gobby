//! What a start that binds nothing leaves of the pane's binding. The CLIs and shells are real
//! processes on pseudo-terminals of their own.

use super::reported_pane::{reported, run_in_pane};
use super::*;
use crate::hook_handlers::session_start::terminal_owner::{TerminalBindAttempt, TerminalOwner};

const OTHER: Uuid = Uuid::from_u128(9);
const EPOCH: &str = "fixture-epoch";

/// One start of `cli`, with the context its row then holds.
async fn start(
    store: &NativeTerminalStore,
    row: &StartRow,
    cli: LocalCliProof,
) -> anyhow::Result<TerminalBindOutcome> {
    let current = reported(&cli);
    set_context(store, &Value::Object(current.clone())).await?;
    TerminalOwner::new(store.clone(), Some(cli))
        .bind(row, Some(&current), TerminalBindAttempt::Initial)
        .await
        .map_err(|error| anyhow::anyhow!("the start failed: {error:?}"))
}

/// The host commits the pane.
async fn go_live(store: &NativeTerminalStore) -> anyhow::Result<()> {
    let live = store
        .pool
        .transaction(None, async |tx| -> anyhow::Result<bool> {
            Ok(repository::promote_live_in(tx, TERMINAL, "slot", "native:slot", EPOCH).await?)
        })
        .await?;
    anyhow::ensure!(live, "the pane did not become live");
    Ok(())
}

/// An expiry fences the pane, whose shell and CLI keep running.
async fn fence(store: &NativeTerminalStore) -> anyhow::Result<()> {
    let fenced = store
        .pool
        .transaction(None, async |tx| -> anyhow::Result<bool> {
            let pane = repository::get_for_update(tx, TERMINAL)
                .await?
                .ok_or_else(|| anyhow::anyhow!("the pane has no row"))?;
            Ok(session_binding::fence_expiry(tx, &pane, SESSION).await?)
        })
        .await?;
    anyhow::ensure!(fenced, "the pane was not fenced");
    Ok(())
}

/// A refused start on an orphaned pane releases the binding only when the kernel disproves it.
/// Expiry finds a kept pane, so it does not signal the recorded CLI on its own.
#[test]
fn a_start_on_an_orphaned_pane_releases_only_a_disproved_binding() -> anyhow::Result<()> {
    #[derive(Clone, Copy, Debug)]
    enum Pane {
        Own,
        ShellUnreadable,
        AnotherTerminal,
        ShellPidReused,
    }
    let mut seen = Vec::new();
    let mut expected = Vec::new();
    for (pane, kept) in [
        (Pane::Own, true),
        (Pane::ShellUnreadable, true),
        (Pane::AnotherTerminal, false),
        (Pane::ShellPidReused, false),
    ] {
        with_binding(State::Pending, None, false, async |store, row, _| {
            let (shell, inner) = (PaneCli::spawn()?, PaneCli::spawn()?);
            run_in_pane(&store, &shell, 0.0).await?;
            let bound = start(&store, &row, shell.proof()?).await?;
            anyhow::ensure!(bound == TerminalBindOutcome::Bound, "{pane:?}: {bound:?}");
            go_live(&store).await?;
            fence(&store).await?;

            let mut cli = shell.proof()?;
            match pane {
                Pane::Own => {}
                Pane::ShellUnreadable => {
                    let client = store.pool.get().await?;
                    client
                        .execute(
                            "UPDATE terminals SET process = process - 'pgid' WHERE id = $1",
                            &[&TERMINAL],
                        )
                        .await?;
                }
                Pane::AnotherTerminal => cli = inner.proof()?,
                Pane::ShellPidReused => run_in_pane(&store, &shell, -3600.0).await?,
            }
            let outcome = start(&store, &row, cli).await?;

            let (holder, context) = binding_snapshot(&store).await?;
            let tracked = store
                .pool
                .transaction(None, async |tx| -> anyhow::Result<Option<Uuid>> {
                    Ok(session_binding::orphaned_for_session(tx, SESSION).await?)
                })
                .await?;
            seen.push((
                format!("{pane:?}"),
                outcome,
                holder,
                context.get("gobby_terminal_id").is_some(),
                context.get("gobby_pane_ref").is_some(),
                tracked,
            ));
            expected.push((
                format!("{pane:?}"),
                TerminalBindOutcome::NoCandidate,
                kept.then_some(SESSION),
                kept,
                kept,
                kept.then_some(TERMINAL),
            ));
            Ok(())
        })?;
    }
    assert_eq!(
        seen, expected,
        "case, outcome, holder, pane id kept, pane ref kept, pane found by expiry"
    );
    Ok(())
}

/// A CLI below another CLI inherits the pane's id and sits on a terminal of its own. It gets no
/// live pane, so nothing is typed for it, and like every other refused start it leaves the
/// binding of another session alone.
#[test]
fn a_refused_start_neither_takes_a_live_pane_nor_detaches_its_holder() -> anyhow::Result<()> {
    #[derive(Clone, Copy, Debug)]
    enum Start {
        Nested,
        OnThePane,
        ReusedCliPid,
        ReusedShellPid,
    }
    let mut seen = Vec::new();
    let mut expected = Vec::new();
    for (case, before, outcome, after) in [
        (Start::Nested, None, TerminalBindOutcome::NoCandidate, None),
        (
            Start::Nested,
            Some(SESSION),
            TerminalBindOutcome::NoCandidate,
            None,
        ),
        (
            Start::Nested,
            Some(OTHER),
            TerminalBindOutcome::NoCandidate,
            Some(OTHER),
        ),
        (
            Start::OnThePane,
            Some(OTHER),
            TerminalBindOutcome::HeldByAnother,
            Some(OTHER),
        ),
        (
            Start::ReusedCliPid,
            Some(OTHER),
            TerminalBindOutcome::NoCandidate,
            Some(OTHER),
        ),
        (
            Start::ReusedShellPid,
            Some(OTHER),
            TerminalBindOutcome::NoCandidate,
            Some(OTHER),
        ),
    ] {
        with_binding(State::Pending, None, false, async |store, row, _| {
            let (shell, inner) = (PaneCli::spawn()?, PaneCli::spawn()?);
            let shift = if matches!(case, Start::ReusedShellPid) {
                -3600.0
            } else {
                0.0
            };
            run_in_pane(&store, &shell, shift).await?;
            go_live(&store).await?;
            let client = store.pool.get().await?;
            // The other session's recorded CLI is this test process, which runs.
            client
                .execute(
                    "INSERT INTO sessions (id, external_id, machine_id, source, project_id,
                                           seq_num, status, session_type, terminal_context)
                     VALUES ($1, 'other', $2, 'claude', $3, 10, 'active', 'terminal', $4)",
                    &[&OTHER, &MACHINE, &PROJECT, &stored_context()],
                )
                .await?;
            client
                .execute(
                    "UPDATE terminals SET session_id = $2 WHERE id = $1",
                    &[&TERMINAL, &before],
                )
                .await?;
            drop(client);

            let mut cli = if matches!(case, Start::Nested) {
                inner.proof()?
            } else {
                shell.proof()?
            };
            if matches!(case, Start::ReusedCliPid) {
                cli.birth.created_at -= 3600.0;
            }
            let answered = start(&store, &row, cli).await?;

            let (holder, _) = binding_snapshot(&store).await?;
            let typed_into = store
                .pool
                .transaction(None, async |tx| -> anyhow::Result<Option<Uuid>> {
                    Ok(session_binding::live_for_session(tx, SESSION).await?)
                })
                .await?;
            let name = format!("{case:?}, held by {before:?}");
            seen.push((name.clone(), answered, holder, typed_into));
            expected.push((name, outcome, after, None));
            Ok(())
        })?;
    }
    assert_eq!(seen, expected, "case, outcome, holder, pane typed into");
    Ok(())
}
