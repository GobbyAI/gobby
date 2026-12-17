//! A task of another project named by its UUID, on the claim-authority writes (RED 3817).
//!
//! Python's `resolve_task_id_for_mcp` looks a UUID up without project scope
//! (`tasks/_resolution.py:52-56`, storage `get_task` with no project), and `reopen_task`,
//! `escalate_task` and `de_escalate_task` (`_lifecycle_status.py:47-345`) then read no project:
//! the claim authority rule (`_authorization.py:87-129`) is the task's owner, its live
//! delegation, or the caller's own `manage_task_claims` grant. So a caller in one project
//! transitions another project's task as it would its own, refused by that task's `#N` when
//! another session holds it. `#N` and paths still resolve in the caller's project.

use super::*;

const FOREIGN_PROJECT: &str = "d8200000-0000-4000-8000-000000000001";
/// A session of the other project, which holds [`FOREIGN_CLAIMED`].
const FOREIGN_OWNER: &str = "d8200000-0000-4000-8000-000000000002";
/// The other project's `#1`, claimed by [`FOREIGN_OWNER`].
const FOREIGN_CLAIMED: &str = "d8200000-0000-4000-8000-000000000003";
/// The other project's `#2`, open and unclaimed.
const FOREIGN_OPEN: &str = "d8200000-0000-4000-8000-000000000004";
/// The other project's `#3`, closed and unclaimed.
const FOREIGN_CLOSED: &str = "d8200000-0000-4000-8000-000000000005";

/// The guarded-links project, plus another project with its own session and three tasks
/// whose `#N` collide with the caller's own `#1` and `#2`.
async fn seed_foreign(client: &Client) -> Result<()> {
    seed_guarded_links(client).await?;
    client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1::text::uuid, 'foreign-uuids')",
            &[&FOREIGN_PROJECT],
        )
        .await?;
    client
        .execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num)
             VALUES ($1::text::uuid, $1, $2::text::uuid, 'codex', $3::text::uuid, 'active', 1)",
            &[&FOREIGN_OWNER, &MACHINE, &FOREIGN_PROJECT],
        )
        .await?;
    insert_task(
        client,
        FOREIGN_CLAIMED,
        FOREIGN_PROJECT,
        1,
        None,
        Some(FOREIGN_OWNER),
    )
    .await?;
    insert_task(client, FOREIGN_OPEN, FOREIGN_PROJECT, 2, None, None).await?;
    insert_task(client, FOREIGN_CLOSED, FOREIGN_PROJECT, 3, None, None).await?;
    client
        .execute(
            "UPDATE tasks SET closed_at = now(), closed_reason = 'done' WHERE id = $1::text::uuid",
            &[&FOREIGN_CLOSED],
        )
        .await?;
    Ok(())
}

fn claim_registry(url: &str) -> Result<ToolRegistry> {
    Ok(registry(gobby_tasks::mcp::claim_candidate_fragments(
        pool(url)?,
        MACHINE.parse()?,
        None,
        None,
        None,
    ))?)
}

/// `tool` on `task` by [`LINK_CALLER`], a session of the guarded-links project.
async fn as_caller(registry: &ToolRegistry, tool: &str, task: &str) -> Result<Value> {
    Ok(registry
        .call(
            TASKS,
            tool,
            session_context(LINK_CALLER, LINK_PROJECT),
            json!({"task_id": task, "reason": "resolved"}),
        )
        .await?)
}

/// An unclaimed task of another project escalates and de-escalates by its UUID as the
/// caller's own does, and only the caller is linked.
#[test]
fn escalation_tools_transition_another_projects_unclaimed_task_by_uuid() -> Result<()> {
    with_database_url(async |url, client| {
        seed_foreign(&client).await?;
        let registry = claim_registry(&url)?;
        assert_eq!(
            as_caller(&registry, "escalate_task", FOREIGN_OPEN).await?,
            json!({})
        );
        assert_eq!(
            escalation(&client, FOREIGN_OPEN).await?,
            (true, Some("resolved".to_owned()), None)
        );
        assert_eq!(
            as_caller(&registry, "de_escalate_task", FOREIGN_OPEN).await?,
            json!({})
        );
        assert_eq!(
            escalation(&client, FOREIGN_OPEN).await?,
            (false, None, Some("De-escalated: resolved".to_owned()))
        );
        assert_eq!(
            session_task_links(&client).await?,
            [
                link(FOREIGN_OPEN, LINK_CALLER, "de_escalated"),
                link(FOREIGN_OPEN, LINK_CALLER, "escalated"),
            ]
        );
        // The caller's own `#2` is untouched.
        assert_eq!(
            escalation(&client, LINK_OTHER_TASK).await?,
            (false, None, None)
        );
        Ok(())
    })
}

/// Another session's claim on another project's task refuses each transition by that task's
/// own `#N` and writes nothing; the caller's `manage_task_claims` grant, installed in the
/// caller's own project, admits the escalation and drops the claim.
#[test]
fn claim_authority_over_another_projects_task_is_pythons_rule() -> Result<()> {
    with_database_url(async |url, client| {
        seed_foreign(&client).await?;
        let registry = claim_registry(&url)?;
        for tool in ["escalate_task", "de_escalate_task", "reopen_task"] {
            assert_eq!(
                as_caller(&registry, tool, FOREIGN_CLAIMED).await?,
                claim_conflict(tool, "#1", FOREIGN_OWNER),
                "{tool}"
            );
        }
        assert_eq!(
            task_owner(&client, FOREIGN_CLAIMED).await?.as_deref(),
            Some(FOREIGN_OWNER)
        );
        assert_eq!(
            escalation(&client, FOREIGN_CLAIMED).await?,
            (false, None, None)
        );
        assert_eq!(session_task_links(&client).await?, []);

        seed_link_claim_grant(&client).await?;
        assert_eq!(
            as_caller(&registry, "escalate_task", FOREIGN_CLAIMED).await?,
            json!({})
        );
        assert_eq!(task_owner(&client, FOREIGN_CLAIMED).await?, None);
        assert_eq!(
            escalation(&client, FOREIGN_CLAIMED).await?,
            (true, Some("resolved".to_owned()), None)
        );
        assert_eq!(
            session_task_links(&client).await?,
            [link(FOREIGN_CLAIMED, LINK_CALLER, "escalated")]
        );
        Ok(())
    })
}

/// A closed task of another project reopens by its UUID, linked to the caller as Python's
/// best-effort attribution links it. The caller's own `#N` still names the caller's task.
#[test]
fn reopen_task_reopens_another_projects_task_by_uuid() -> Result<()> {
    with_database_url(async |url, client| {
        seed_foreign(&client).await?;
        let registry = claim_registry(&url)?;
        assert_eq!(
            as_caller(&registry, "reopen_task", FOREIGN_CLOSED).await?,
            json!({})
        );
        assert_eq!(
            closed_state(&client, FOREIGN_CLOSED).await?,
            (false, None, None)
        );
        assert_eq!(
            session_task_links(&client).await?,
            [link(FOREIGN_CLOSED, LINK_CALLER, "reopened")]
        );
        // `#3` resolves in the caller's project, which has no `#3`.
        assert_eq!(
            as_caller(&registry, "reopen_task", "#3").await?,
            json!({"error": "Task #3 not found in project"})
        );
        Ok(())
    })
}
