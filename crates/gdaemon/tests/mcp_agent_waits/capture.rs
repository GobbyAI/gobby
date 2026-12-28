//! An output wait whose caller or pane changes while the terminal host reads the pane.

use gobby_core::process_identity::group::System;
use gobby_core::route_family::BoxFut;
use gobby_daemon::run_terminal::{RunHost, RunHostControl, RunTerminals};
use gobby_terminals::control::{ControlError, Inventory, Snapshot};

use super::*;

const EPOCH: &str = "epoch-agent-waits";
const SLOT: &str = "ht-agent-waits";
const PGID: i64 = 4242;
const BORN: i64 = 1_700_000_000;
const PANE: &str = "synthetic-pane-text ready";

/// A host that lists the run's pane and applies `change` to the hub before it answers a
/// snapshot, so the change falls between the admission and the captured text.
struct ChangingHost {
    pool: Arc<Pool>,
    change: String,
}

impl RunHost for ChangingHost {
    fn open(&self) -> BoxFut<'_, Result<Box<dyn RunHostControl>, ControlError>> {
        Box::pin(async {
            Ok(Box::new(Connection {
                pool: Arc::clone(&self.pool),
                change: self.change.clone(),
            }) as Box<dyn RunHostControl>)
        })
    }

    fn pid(&self) -> Option<u32> {
        None
    }
}

struct Connection {
    pool: Arc<Pool>,
    change: String,
}

impl RunHostControl for Connection {
    fn list(&mut self) -> BoxFut<'_, Result<Inventory, ControlError>> {
        Box::pin(async {
            Ok(Inventory {
                epoch: EPOCH.to_owned(),
                seq: 1,
                terminals: vec![json!({
                    "host_terminal_id": SLOT,
                    "terminal_id": TERMINAL,
                    "spawn_key": format!("spawn-{TERMINAL}"),
                    "pgid": PGID,
                    "start_time": BORN,
                    "commit_state": "committed",
                })],
            })
        })
    }

    fn snapshot<'a>(
        &'a mut self,
        _: &'a str,
        mode: &'a str,
        _: usize,
        _: usize,
    ) -> BoxFut<'a, Result<Snapshot, ControlError>> {
        Box::pin(async move {
            self.pool
                .get()
                .await
                .expect("change connection")
                .batch_execute(&self.change)
                .await
                .expect("change the hub during the capture");
            Ok(Snapshot {
                mode: mode.to_owned(),
                text: PANE.to_owned(),
                ..Snapshot::default()
            })
        })
    }

    fn kill_reporting<'a>(
        &'a mut self,
        _: &'a str,
        _: u64,
    ) -> BoxFut<'a, Result<bool, ControlError>> {
        Box::pin(async { Err(ControlError::AckTimeout) })
    }
}

/// The answer to a wait on the running run's pane when `change` lands during its capture.
fn wait_across(change: String) -> anyhow::Result<Value> {
    let mut answer = Value::Null;
    fixture_with(
        |pool, services| {
            services.insert_shared(RunTerminals::new(
                Arc::clone(pool),
                Arc::new(ChangingHost {
                    pool: Arc::clone(pool),
                    change,
                }),
                Arc::new(System),
            ));
        },
        async |pool, registry, _| {
            pool.get()
                .await
                .expect("terminal seed connection")
                .batch_execute(&format!(
                    r#"
INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id, project_id,
                       session_id, agent_run_id, locator, locator_key, host_epoch, process)
VALUES ('{TERMINAL}', 'native', 'gobby', 'live', 'spawn-{TERMINAL}', '{MACHINE}', '{PROJECT}',
        '{SESSION}', '{ACTIVE}', '{{"host_terminal_id": "{SLOT}"}}', 'native:{EPOCH}:{SLOT}',
        '{EPOCH}', '{{"host_terminal_id": "{SLOT}", "pgid": {PGID}, "start_time": {BORN}}}');
UPDATE agent_runs SET terminal_id = '{TERMINAL}' WHERE id = '{ACTIVE}';
"#
                ))
                .await
                .expect("bind a live pane to the running run");
            answer = call(
                &registry,
                "wait_for_output",
                json!({"run_id": ACTIVE, "pattern": "ready", "timeout_seconds": 5}),
            )
            .await;
        },
    )?;
    Ok(answer)
}

#[test]
fn an_unchanged_caller_gets_the_captured_output() -> anyhow::Result<()> {
    assert_eq!(
        wait_across("SELECT 1".to_owned())?,
        json!({"success": true, "matched": true, "excerpt": PANE})
    );
    Ok(())
}

/// RED: the answer carries the pane's text to a caller that may no longer see the run.
#[test]
fn a_caller_that_loses_the_run_during_the_capture_gets_no_output() -> anyhow::Result<()> {
    assert_eq!(
        wait_across(format!(
            "UPDATE machines SET owner_user_id = '{OTHER_USER}' WHERE id = '{MACHINE}'"
        ))?,
        json!({"success": false, "error": "invalid_run", "message": format!("Agent run {ACTIVE} not found")})
    );
    Ok(())
}

/// RED: the answer carries the text of a pane that no longer belongs to the run.
#[test]
fn a_pane_that_leaves_the_run_during_the_capture_gives_no_output() -> anyhow::Result<()> {
    assert_eq!(
        wait_across(format!(
            "UPDATE terminals SET agent_run_id = '{FINISHED}' WHERE id = '{TERMINAL}'"
        ))?,
        json!({"success": true, "matched": false, "reason": "pane_lost", "status": "running"})
    );
    Ok(())
}
