//! The composed rule pass stores the state that only runtime code may write.

use std::sync::{Arc, Mutex};

use anyhow::{Result, anyhow};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_daemon::front_door::hook_runtime::policy::{adapter_execution, rule_pass};
use serde_json::json;

use super::{Frames, context, run, seams, session_variables};
use crate::hook_execution::{Delivery, EXTERNAL, HUB, Hub, PROJECT, SESSION, uuid};

/// A prompt stores itself. The turn end stores the arm time of the session's earliest claim, and
/// the open work that prompt deferred.
#[test]
fn rule_pass_stores_the_prompt_and_found_work_state() -> Result<()> {
    const PROMPT: &str = "Review only, and just file them for later.";
    const LINKED: &str = "99999999-8888-4777-8666-555555555551";
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    connect_readwrite_without_grant(hub.database.url())?.batch_execute(&format!(
        "INSERT INTO session_variables (session_id, variables) VALUES ('{SESSION}', '{{}}');
         INSERT INTO tasks (id, project_id, title, seq_num, closed_reason, closed_at)
         VALUES ('{LINKED}', '{PROJECT}', 'fixture closed work', 20, 'completed', now());
         INSERT INTO session_tasks (session_id, task_id, action, created_at)
         VALUES ('{SESSION}', '{LINKED}', 'claimed', '2026-01-01T00:00:00Z');
         INSERT INTO tasks (id, project_id, title, seq_num, created_in_session_id, created_at,
                            labels)
         VALUES (gen_random_uuid(), '{PROJECT}', 'fixture open work', 21, '{SESSION}',
                 '2026-01-02T00:00:00Z', '[]');"
    ))?;
    let passes = rule_pass(Arc::clone(&hub.pool), uuid(HUB)?, seams(&hub));
    let port = adapter_execution(context(
        &hub,
        &Arc::new(Frames::default()),
        &Arc::new(Mutex::new(Vec::new())),
        passes.hook,
    )?);
    for (hook, extra) in [
        (
            "user-prompt-submit",
            json!({"hook_event_name": "UserPromptSubmit", "prompt": PROMPT}),
        ),
        (
            "stop",
            json!({"hook_event_name": "Stop", "stop_hook_active": false,
                   "last_assistant_message": "The review is complete."}),
        ),
    ] {
        let mut input = json!({
            "session_id": EXTERNAL,
            "cwd": hub.project_dir,
            "machine_id": HUB,
        });
        for (key, value) in extra.as_object().into_iter().flatten() {
            input[key] = value.clone();
        }
        run(
            &port,
            &Delivery::claude(hook, EpochScope::Local, input).header(SESSION),
        )?
        .map_err(|error| anyhow!("the {hook} delivery failed: {error:?}"))?;
    }

    let variables = session_variables(&hub)?;
    assert_eq!(variables.get("_current_user_prompt"), Some(&json!(PROMPT)));
    assert_eq!(
        variables.get("_found_work_gate_armed_at"),
        Some(&json!("2026-01-01T00:00:00+00:00"))
    );
    assert_eq!(
        variables.get("_found_work_deferred_tasks"),
        Some(&json!(["#21"]))
    );
    Ok(())
}
