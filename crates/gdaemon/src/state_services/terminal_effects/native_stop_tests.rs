//! The live connection's stop while this daemon owns the terminal host.

use std::path::Path;

use anyhow::{Context, Result};
use gobby_terminals::ws::TerminalEffects;

use super::*;
use crate::lifecycle::worker_ops::tests::Rig;
use crate::terminal_tools::tests::native_host::{
    Host, SLOT, dead_group, owner_gate, record_group, terminal_state,
};
use crate::terminal_tools::tests::{CALLER, TERMINAL, with_bound_terminal};

/// Owner effects beside a worker that would report every stop as done.
fn owner_effects(pool: &Arc<Pool>, home: &Path) -> Result<(TerminalWsEffects<FakeWorker>, Rig)> {
    let script = rig([Answer::Reply(json!({"killed": true, "error": null}))]);
    let ops = WorkerOps::new(watch::channel(Some(script.ops.clone())).1);
    let effects = TerminalWsEffects {
        pool: Arc::clone(pool),
        host: None,
        ops: Some(Arc::new(ops)),
        native_gate: Some(owner_gate(Arc::clone(pool), home)?),
    };
    Ok((effects, script))
}

async fn bound_row(effects: &TerminalWsEffects<FakeWorker>) -> Result<Terminal> {
    effects
        .terminal(TERMINAL.parse()?)
        .await
        .ok()
        .flatten()
        .context("the bound terminal row")
}

#[test]
fn an_owner_stop_settles_the_row_through_its_own_host() -> Result<()> {
    with_bound_terminal(|pool, _| async move {
        let home = tempfile::tempdir_in("/tmp")?;
        let pgid = dead_group()?;
        record_group(&pool, pgid).await?;
        let host = Host::start(home.path(), pgid)?;
        let (effects, script) = owner_effects(&pool, home.path())?;
        let row = bound_row(&effects).await?;
        assert_eq!(effects.kill(&row).await, Ok(true));
        assert_eq!(terminal_state(&pool).await?, "exited");
        assert_eq!(
            *host.effects.lock().expect("host effect record"),
            [json!({"kill": SLOT})]
        );
        assert!(script.worker.frames().is_empty());
        Ok(())
    })
}

#[test]
fn an_unproven_owner_stop_is_an_error_and_leaves_the_row_live() -> Result<()> {
    with_bound_terminal(|pool, _| async move {
        let home = tempfile::tempdir_in("/tmp")?;
        record_group(&pool, dead_group()?).await?;
        let (effects, script) = owner_effects(&pool, home.path())?;
        let row = bound_row(&effects).await?;
        let stopped = effects.kill(&row).await;
        assert!(stopped.is_err(), "{stopped:?}");
        assert_eq!(terminal_state(&pool).await?, "live");
        assert!(script.worker.frames().is_empty());
        Ok(())
    })
}

/// A close kills the row it checked. Whatever that row became since has to refuse the kill.
#[test]
fn a_stop_of_a_row_that_changed_since_it_was_read_reaches_no_host() -> Result<()> {
    with_bound_terminal(|pool, _| async move {
        let home = tempfile::tempdir_in("/tmp")?;
        let pgid = dead_group()?;
        record_group(&pool, pgid).await?;
        let host = Host::start(home.path(), pgid)?;
        let (effects, _script) = owner_effects(&pool, home.path())?;
        let other = "26000000-0000-4000-8000-0000000000f1";
        let client = pool.get().await?;
        client
            .batch_execute(&format!(
                "INSERT INTO projects (id, name) VALUES ('{other}', 'Other fixture');"
            ))
            .await?;
        let kept: String = client
            .query_one(
                "SELECT to_jsonb(t)::text FROM terminals t WHERE id = $1::text::uuid",
                &[&TERMINAL],
            )
            .await?
            .get(0);
        let row = bound_row(&effects).await?;
        for change in [
            format!("project_id = '{other}'"),
            format!("session_id = '{CALLER}'"),
            "attempt_generation = attempt_generation + 1".to_owned(),
            "attempt_started_at = attempt_started_at + interval '1 second'".to_owned(),
            "host_epoch = 'another-host-epoch'".to_owned(),
            "process = jsonb_set(process, '{pgid}', '999999')".to_owned(),
        ] {
            client
                .batch_execute(&format!(
                    "UPDATE terminals SET {change} WHERE id = '{TERMINAL}';"
                ))
                .await?;
            let stopped = effects.kill(&row).await;
            assert!(stopped.is_err(), "{change}: {stopped:?}");
            assert_eq!(terminal_state(&pool).await?, "live", "{change}");
            assert!(
                host.effects.lock().expect("host effect record").is_empty(),
                "{change}"
            );
            client
                .execute(
                    "UPDATE terminals t SET project_id = k.project_id, session_id = k.session_id,
                       attempt_generation = k.attempt_generation,
                       attempt_started_at = k.attempt_started_at, host_epoch = k.host_epoch,
                       process = k.process
                     FROM jsonb_populate_record(NULL::terminals, $1::text::jsonb) k
                     WHERE t.id = k.id",
                    &[&kept],
                )
                .await?;
        }
        // Each change alone was the reason: the restored row stops.
        assert_eq!(effects.kill(&row).await, Ok(true));
        assert_eq!(terminal_state(&pool).await?, "exited");
        Ok(())
    })
}
