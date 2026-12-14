//! Task-evidence read authority: who may read, and which references resolve (hub-backed;
//! skipped without `DATABASE_URL`, like every gtasks hub test).

use anyhow::{Result, ensure};
use gobby_core::mcp::{LauncherScope, ToolCaller, ToolContext};
use tokio_postgres::Client;

use super::*;
use crate::commits::test_support::{CHILD, FOREIGN, FOREIGN_PROJECT, PROJECT, ROOT, with_database};

const MACHINE: &str = "30000000-0000-4000-8000-000000000011";
const READER: &str = "40000000-0000-4000-8000-000000000011";
const OUTSIDER: &str = "40000000-0000-4000-8000-000000000012";
const UNKNOWN: &str = "40000000-0000-4000-8000-000000000013";
const MISSING_TASK: &str = "20000000-0000-0000-0000-0000000000ff";

async fn seed_sessions(client: &Client) -> Result<()> {
    client
        .batch_execute(&format!(
            "WITH owner AS (
                INSERT INTO users (id, email, name, password_hash)
                VALUES (gen_random_uuid(), 'evidence-scope@example.invalid', 'evidence', 'unused')
                RETURNING id
             )
             INSERT INTO machines (id, owner_user_id) SELECT '{MACHINE}'::uuid, id FROM owner;
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
             VALUES ('{READER}', 'reader', '{MACHINE}', 'claude', '{PROJECT}', 1, 'active'),
                    ('{OUTSIDER}', 'outsider', '{MACHINE}', 'claude', '{FOREIGN_PROJECT}', 1, 'active');"
        ))
        .await?;
    Ok(())
}

fn session(session: &str, project: &str) -> ToolCaller {
    ToolCaller::Session {
        session_id: session.to_owned(),
        user_id: None,
        project_id: project.to_owned(),
    }
}

fn agent(session: &str, project: &str) -> ToolCaller {
    ToolCaller::Agent {
        session_id: session.to_owned(),
        user_id: None,
        project_id: project.to_owned(),
        agent_run_id: None,
    }
}

/// A call dispatched for `session` in `project`, with no machine: the read needs none.
fn dispatched(caller: Option<ToolCaller>, session: &str, project: &str) -> ToolContext {
    ToolContext {
        session_id: Some(session.to_owned()),
        project_id: Some(project.to_owned()),
        caller,
        ..ToolContext::default()
    }
}

async fn resolve(
    client: &Client,
    context: &ToolContext,
    reference: &str,
) -> Result<Result<String, String>> {
    evidence_task(client, context, reference)
        .await
        .map_err(|error| anyhow::anyhow!("{error:?}"))
}

#[test]
fn a_call_without_a_verified_project_session_is_refused_before_lookup() -> Result<()> {
    with_database(async |client| {
        seed_sessions(&client).await?;
        let operator = [
            ToolCaller::ApiKey {
                user_id: "u".into(),
            },
            ToolCaller::Browser {
                user_id: "u".into(),
            },
            ToolCaller::DaemonOwned {
                launcher: LauncherScope::unbound(),
            },
        ];
        let mut refused: Vec<ToolContext> = operator
            .into_iter()
            .map(|caller| dispatched(Some(caller), READER, PROJECT))
            .collect();
        refused.extend([
            dispatched(None, READER, PROJECT),
            // The dispatched session or project is not the one the claims name.
            dispatched(Some(session(READER, PROJECT)), OUTSIDER, PROJECT),
            dispatched(Some(session(READER, PROJECT)), READER, FOREIGN_PROJECT),
            ToolContext {
                session_id: None,
                ..dispatched(Some(session(READER, PROJECT)), READER, PROJECT)
            },
            // No stored session, or one stored in another project.
            dispatched(Some(session(UNKNOWN, PROJECT)), UNKNOWN, PROJECT),
            dispatched(Some(agent(OUTSIDER, PROJECT)), OUTSIDER, PROJECT),
        ]);
        for context in &refused {
            // A resolvable local reference still answers the identity refusal.
            let answer = resolve(&client, context, "#1").await?;
            ensure!(
                answer == Err(EVIDENCE_SESSION.to_owned()),
                "{context:?} answered {answer:?}"
            );
        }
        Ok(())
    })
}

#[test]
fn local_and_own_project_references_resolve_for_sessions_and_agents() -> Result<()> {
    with_database(async |client| {
        seed_sessions(&client).await?;
        let by_id = format!("{PROJECT}#2");
        let found = [
            ("#1", ROOT),
            ("1", ROOT),
            ("1.2", CHILD),
            (ROOT, ROOT),
            ("seed-primary#1", ROOT),
            (by_id.as_str(), CHILD),
        ];
        // A miss inside the caller's project keeps `resolve_task_reference`'s own text.
        let missed = [
            ("#9090", "Task #9090 not found in project"),
            ("9090", "Task 9090 not found in project"),
            ("seed-primary#9090", "Task #9090 not found in project"),
        ];
        for caller in [session(READER, PROJECT), agent(READER, PROJECT)] {
            let context = dispatched(Some(caller), READER, PROJECT);
            for (reference, task) in found {
                let answer = resolve(&client, &context, reference).await?;
                ensure!(
                    answer == Ok(task.to_owned()),
                    "{reference} answered {answer:?}"
                );
            }
            for (reference, text) in missed {
                let answer = resolve(&client, &context, reference).await?;
                ensure!(
                    answer == Err(text.to_owned()),
                    "{reference} answered {answer:?}"
                );
            }
        }
        Ok(())
    })
}

#[test]
fn every_foreign_task_is_refused_alike() -> Result<()> {
    with_database(async |client| {
        seed_sessions(&client).await?;
        let context = dispatched(Some(session(READER, PROJECT)), READER, PROJECT);
        let foreign = [
            FOREIGN.to_owned(),
            MISSING_TASK.to_owned(),
            "seed-other#1".to_owned(),
            format!("{FOREIGN_PROJECT}#1"),
            "seed-other#9090".to_owned(),
            "no-such-project#1".to_owned(),
        ];
        for reference in &foreign {
            let answer = resolve(&client, &context, reference).await?;
            ensure!(
                answer == Err(FOREIGN_TASK.to_owned()),
                "{reference} answered {answer:?}"
            );
        }
        Ok(())
    })
}
