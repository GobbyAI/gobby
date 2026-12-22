//! `capture_output` decides caller scope in its handler, before the pane or transcript read.
//!
//! The caller is the verified `CALLER` session in `PROJECT`. A target is in scope when it is
//! the caller, shares its project, or is an ancestor or descendant of it.

use super::*;

const UNKNOWN_SESSION: &str = "26000000-0000-4000-8000-00000000000c";

fn snapshot() -> Answer {
    Answer::Reply(
        json!({"_type": "SnapshotResult", "text": "captured", "truncated": false,
        "dropped_bytes": null, "total_bytes": null}),
    )
}

fn captured() -> Value {
    json!({"success": true, "output": "captured", "via": "native", "truncated": false,
        "dropped_bytes": null, "total_bytes": null})
}

fn outside_scope() -> Value {
    json!({"success": false, "error_code": "forbidden",
        "error": format!("Session {TARGET} is outside the caller's project and agent tree")})
}

/// SQL that moves `TARGET`, and the terminal bound to it, into `OTHER_PROJECT`.
fn target_in_other_project() -> String {
    format!(
        "INSERT INTO projects (id, name) VALUES ('{OTHER_PROJECT}', 'Other fixture');
         UPDATE sessions SET project_id = '{OTHER_PROJECT}' WHERE id = '{TARGET}';
         UPDATE terminals SET project_id = '{OTHER_PROJECT}' WHERE session_id = '{TARGET}'"
    )
}

/// Capture `TARGET`'s live pane after `after_auth`, with the caller context changed by `adjust`.
fn capture_live(
    after_auth: &str,
    adjust: impl FnOnce(&mut ToolContext),
) -> Result<Option<ToolResult>> {
    invoke_with(
        "capture_output",
        json!({"session_id": TARGET, "lines": 6}),
        State::LiveTerminal,
        [snapshot()],
        after_auth,
        adjust,
    )
}

/// A caller context with no session, as `caller` would send it.
fn sessionless(caller: Option<ToolCaller>) -> impl FnOnce(&mut ToolContext) {
    move |context| {
        context.caller = caller;
        context.session_id = None;
        context.project_id = None;
    }
}

#[test]
fn capture_output_refuses_a_live_pane_outside_the_callers_scope() -> Result<()> {
    let Some(result) = capture_live(&target_in_other_project(), |_| {})? else {
        return Ok(());
    };
    assert_eq!(result.response, outside_scope());
    assert!(result.ops().is_empty(), "worker ops: {:?}", result.ops());
    Ok(())
}

#[test]
fn capture_output_refuses_a_transcript_outside_the_callers_scope() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let day = dir.path().join(".codex/sessions/2026/12/17");
    std::fs::create_dir_all(&day)?;
    let path = day.join("transcript.jsonl");
    std::fs::write(&path, "private text\n")?;
    let Some(result) = invoke_with(
        "capture_output",
        json!({"session_id": TARGET, "lines": 2}),
        State::Transcript {
            home: dir.path(),
            machine: MACHINE,
            source: "codex",
            path: &path,
        },
        [],
        &target_in_other_project(),
        |_| {},
    )?
    else {
        return Ok(());
    };
    assert_eq!(result.response, outside_scope());
    assert!(result.frames.is_empty());
    Ok(())
}

#[test]
fn capture_output_admits_the_callers_own_session_project_and_agent_tree() -> Result<()> {
    let own = format!(
        "{}; UPDATE terminals SET session_id = '{CALLER}', project_id = '{PROJECT}'
         WHERE id = '{TERMINAL}'",
        target_in_other_project()
    );
    let ancestor = format!(
        "{}; UPDATE sessions SET parent_session_id = '{TARGET}' WHERE id = '{CALLER}'",
        target_in_other_project()
    );
    // A grandchild, so the walk goes past the first parent link.
    let descendant = format!(
        "{}; INSERT INTO sessions (id, external_id, machine_id, source, project_id, status,
               parent_session_id)
             VALUES ('{CHILD}', 'terminal-child', '{MACHINE}', 'codex', '{OTHER_PROJECT}',
               'active', '{CALLER}');
             UPDATE sessions SET parent_session_id = '{CHILD}' WHERE id = '{TARGET}'",
        target_in_other_project()
    );
    let mut outcomes = Vec::new();
    for (case, after_auth, session) in [
        ("own session", own.as_str(), CALLER),
        ("same project", "", TARGET),
        ("ancestor", ancestor.as_str(), TARGET),
        ("descendant", descendant.as_str(), TARGET),
    ] {
        let Some(result) = invoke_with(
            "capture_output",
            json!({"session_id": session, "lines": 6}),
            State::LiveTerminal,
            [snapshot()],
            after_auth,
            |_| {},
        )?
        else {
            return Ok(());
        };
        let ops = result.ops().join(",");
        outcomes.push((case, result.response, ops));
    }
    let expected: Vec<_> = outcomes
        .iter()
        .map(|(case, _, _)| (*case, captured(), "capture_terminal".to_owned()))
        .collect();
    assert_eq!(outcomes, expected);
    Ok(())
}

#[test]
fn capture_output_runs_a_sessionless_operator_in_any_project() -> Result<()> {
    let mut outcomes = Vec::new();
    for caller in [
        ToolCaller::ApiKey {
            user_id: USER.into(),
        },
        ToolCaller::Browser {
            user_id: USER.into(),
        },
        ToolCaller::DaemonOwned {
            launcher: LauncherScope::unbound(),
        },
    ] {
        let case = format!("{caller:?}");
        let Some(result) = capture_live(&target_in_other_project(), sessionless(Some(caller)))?
        else {
            return Ok(());
        };
        let ops = result.ops().join(",");
        outcomes.push((case, result.response, ops));
    }
    let expected: Vec<_> = outcomes
        .iter()
        .map(|(case, _, _)| (case.clone(), captured(), "capture_terminal".to_owned()))
        .collect();
    assert_eq!(outcomes, expected);
    Ok(())
}

#[test]
fn capture_output_refuses_an_unresolvable_caller_session() -> Result<()> {
    let mut outcomes = Vec::new();
    for reference in [UNKNOWN_SESSION, "not-a-session"] {
        let Some(result) = capture_live("", |context| {
            context.session_id = Some(reference.into());
        })?
        else {
            return Ok(());
        };
        outcomes.push((reference, result.response, result.frames.len()));
    }
    let expected: Vec<_> = outcomes
        .iter()
        .map(|(reference, _, _)| {
            let refusal = json!({"success": false, "error_code": "forbidden",
                "error": format!("Caller session {reference} not found")});
            (*reference, refusal, 0)
        })
        .collect();
    assert_eq!(outcomes, expected);
    Ok(())
}

#[test]
fn capture_output_refuses_when_a_scope_read_fails() -> Result<()> {
    let unavailable = json!({"success": false, "error_code": "terminal_service_unavailable",
        "error": "Daemon-tracked terminal service is unavailable"});
    // The caller row cannot be read.
    let caller_read = "ALTER TABLE sessions RENAME TO sessions_unreadable".to_owned();
    // The caller and target rows read, but the ancestry walk for a target in another
    // project fails.
    let ancestry_read = format!(
        "{}; ALTER TABLE sessions RENAME COLUMN parent_session_id TO parent_unreadable",
        target_in_other_project()
    );
    let mut outcomes = Vec::new();
    for (case, after_auth) in [("caller row", caller_read), ("ancestry", ancestry_read)] {
        let Some(result) = capture_live(&after_auth, |_| {})? else {
            return Ok(());
        };
        outcomes.push((case, result.response, result.frames.len()));
    }
    let expected: Vec<_> = outcomes
        .iter()
        .map(|(case, _, _)| (*case, unavailable.clone(), 0))
        .collect();
    assert_eq!(outcomes, expected);
    Ok(())
}

#[test]
fn capture_output_refuses_a_session_caller_without_a_session() -> Result<()> {
    let mut outcomes = Vec::new();
    for (case, caller) in [
        (
            "session bearer",
            Some(ToolCaller::Session {
                session_id: CALLER.into(),
                user_id: Some(USER.into()),
                project_id: PROJECT.into(),
            }),
        ),
        (
            "agent bearer",
            Some(ToolCaller::Agent {
                session_id: CALLER.into(),
                user_id: Some(USER.into()),
                project_id: PROJECT.into(),
                agent_run_id: None,
            }),
        ),
        ("no caller", None),
    ] {
        let Some(result) = capture_live("", sessionless(caller))? else {
            return Ok(());
        };
        let response = &result.response;
        outcomes.push((
            case,
            response["success"].clone(),
            response["error_code"].clone(),
            result.ops().len(),
        ));
    }
    let expected: Vec<_> = outcomes
        .iter()
        .map(|(case, _, _, _)| (*case, json!(false), json!("forbidden"), 0))
        .collect();
    assert_eq!(outcomes, expected);
    Ok(())
}

#[test]
fn capture_output_reports_a_missing_target_for_an_in_scope_caller() -> Result<()> {
    let mut outcomes = Vec::new();
    for target in [UNKNOWN_SESSION, "not-a-session"] {
        let Some(result) = invoke(
            "capture_output",
            json!({"session_id": target, "lines": 6}),
            State::LiveTerminal,
            [snapshot()],
        )?
        else {
            return Ok(());
        };
        outcomes.push((target, result.response, result.frames.len()));
    }
    let expected: Vec<_> = outcomes
        .iter()
        .map(|(target, _, _)| {
            let refusal = json!({"success": false, "error_code": "no_live_pane_or_transcript",
                "error": format!("No live managed terminal for session {target}"),
                "transcript_error": "session_not_found"});
            (*target, refusal, 0)
        })
        .collect();
    assert_eq!(outcomes, expected);
    Ok(())
}
