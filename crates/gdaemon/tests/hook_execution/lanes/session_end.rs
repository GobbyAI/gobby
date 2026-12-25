//! SessionEnd effects through the composed native door.

use super::super::{
    Delivery, EXTERNAL, HUB, Hub, PROJECT, Parts, Recorder, SESSION, allow, binding, run,
};
use anyhow::{Result, anyhow};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use serde_json::json;

const TERMINAL: &str = "64a6bd10-7110-4c21-942f-0619bfeaaa30";
const TASK: &str = "64a6bd10-7110-4c21-942f-0619bfeaaa31";

fn end(hub: &Hub, reason: &str) -> Delivery {
    Delivery::claude(
        "session-end",
        EpochScope::Local,
        json!({
            "session_id": EXTERNAL,
            "cwd": hub.project_dir,
            "machine_id": HUB,
            "hook_event_name": "SessionEnd",
            "reason": reason,
        }),
    )
    .header(SESSION)
}

#[test]
fn native_session_end_graceful_operator_exit_releases_the_session() -> Result<()> {
    for reason in ["exit", "logout", "prompt_input_exit"] {
        let hub = Hub::new(Some(HUB))?;
        hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
        let mut db = connect_readwrite_without_grant(hub.database.url())?;
        db.batch_execute(&format!(
            "INSERT INTO terminals
                 (id, backend, ownership, state, spawn_key, machine_id, project_id, session_id,
                  locator, locator_key, host_epoch)
             VALUES ('{TERMINAL}', 'native', 'gobby', 'live', 'session-end-seat',
                     '{HUB}', '{PROJECT}', '{SESSION}', '{{\"host_terminal_id\":\"end-seat\"}}',
                     'end-seat', 'end-epoch');
             INSERT INTO agent_step_instances (id, session_id, agent_name, snapshot_json)
             VALUES (gen_random_uuid(), '{SESSION}', 'end-fixture', '{{}}');
             INSERT INTO tasks (id, project_id, title, seq_num, labels, validation_criteria)
             VALUES ('{TASK}', '{PROJECT}', 'Synthetic planning', 7,
                     '[\"interactive:planning-in-progress:{SESSION}\",\"retained\"]', 'fixture');"
        ))?;

        let pass = Recorder::new(allow);
        let door = binding(&hub, Parts::with(&pass));
        run(&door, &end(&hub, reason))?.map_err(|error| anyhow!("door refused: {error:?}"))?;
        assert!(pass.seen().is_some(), "the {reason} end was admitted");

        let status: String = db
            .query_one(
                &format!("SELECT status FROM sessions WHERE id = '{SESSION}'"),
                &[],
            )?
            .get(0);
        let pane = db.query_one(
            &format!("SELECT state, session_id IS NULL FROM terminals WHERE id = '{TERMINAL}'"),
            &[],
        )?;
        assert_eq!(
            (
                status.as_str(),
                pane.get::<_, String>(0).as_str(),
                pane.get::<_, bool>(1),
            ),
            ("expired", "live", true),
            "an admitted {reason} ends the session and releases its still-running pane"
        );
        let steps: i64 = db
            .query_one(
                &format!("SELECT count(*) FROM agent_step_instances WHERE session_id = '{SESSION}'"),
                &[],
            )?
            .get(0);
        let labels: String = db
            .query_one(
                &format!("SELECT labels::text FROM tasks WHERE id = '{TASK}'"),
                &[],
            )?
            .get(0);
        assert_eq!(steps, 0);
        assert_eq!(labels, "[\"retained\"]");
    }
    Ok(())
}

#[test]
fn native_session_end_compact_holds_the_predecessor() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let pass = Recorder::new(allow);
    let door = binding(&hub, Parts::with(&pass));
    run(&door, &end(&hub, "compact"))?.map_err(|error| anyhow!("door refused: {error:?}"))?;
    assert!(pass.seen().is_some(), "the compact end was admitted");

    let status: String = connect_readwrite_without_grant(hub.database.url())?
        .query_one(
            &format!("SELECT status FROM sessions WHERE id = '{SESSION}'"),
            &[],
        )?
        .get(0);
    assert_eq!(status, "awaiting_handoff");
    Ok(())
}
