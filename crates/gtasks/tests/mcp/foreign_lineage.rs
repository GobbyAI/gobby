//! A task of another project that the caller's own descendant owns.
//!
//! Python admits it through `resolve_lifecycle_task` (src/gobby/tasks/lifecycle_access.py:92-158).
//! The caller's stored project must be the project it calls from, and its stored machine must
//! be this one. The task's project must have a session on this machine. One of the task's
//! closing, claiming, creating or delegating sessions must be on this machine and descend from
//! the caller. Every other foreign task keeps the answer it gets today. The coordinator branch
//! is not ported (operator ruling), and admission never authorizes a claim.

use super::closure::close_effects_registry;
use super::*;

const FOREIGN_PROJECT: &str = "d6000000-0000-4000-8000-000000000001";
const QUIET_PROJECT: &str = "d6000000-0000-4000-8000-000000000002";
const REMOTE_MACHINE: &str = "d6000000-0000-4000-8000-0000000000aa";
/// The caller's child, in the foreign project.
const CHILD: &str = "d6000000-0000-4000-8000-000000000011";
const STRANGER: &str = "d6000000-0000-4000-8000-000000000012";
/// The caller's own parent.
const ANCESTOR: &str = "d6000000-0000-4000-8000-000000000013";
/// The caller's child, on another machine.
const REMOTE_CHILD: &str = "d6000000-0000-4000-8000-000000000014";
/// The caller's child, in the caller's own project.
const LOCAL_CHILD: &str = "d6000000-0000-4000-8000-000000000015";
/// The quiet project's only session, on another machine.
const QUIET_REMOTE: &str = "d6000000-0000-4000-8000-000000000016";
/// Two sessions that are each other's parent.
const CYCLE_A: &str = "d6000000-0000-4000-8000-000000000017";
const CYCLE_B: &str = "d6000000-0000-4000-8000-000000000018";
/// The child's child.
const GRANDCHILD: &str = "d6000000-0000-4000-8000-000000000019";
/// A session of the caller's project stored on another machine.
const REMOTE_CALLER: &str = "d6000000-0000-4000-8000-00000000001a";
/// The remote caller's child, in the foreign project on this machine.
const REMOTE_CALLERS_CHILD: &str = "d6000000-0000-4000-8000-00000000001b";
const CLAIMED_BY_CHILD: &str = "d6000000-0000-4000-8000-000000000021";
const CREATED_BY_CHILD: &str = "d6000000-0000-4000-8000-000000000022";
const CLAIMED_BY_STRANGER: &str = "d6000000-0000-4000-8000-000000000023";
const CLAIMED_BY_ANCESTOR: &str = "d6000000-0000-4000-8000-000000000024";
const CLAIMED_BY_CALLER: &str = "d6000000-0000-4000-8000-000000000025";
const CLAIMED_BY_REMOTE_CHILD: &str = "d6000000-0000-4000-8000-000000000026";
const QUIET_TASK: &str = "d6000000-0000-4000-8000-000000000027";
const CLAIMED_IN_CYCLE: &str = "d6000000-0000-4000-8000-000000000028";
const CLAIMED_BY_GRANDCHILD: &str = "d6000000-0000-4000-8000-000000000029";
const DELEGATED_BY_CHILD: &str = "d6000000-0000-4000-8000-00000000002a";
const OWNED_BY_REMOTE_CALLER: &str = "d6000000-0000-4000-8000-00000000002b";

/// The tasks the caller's descendants own, each named by its id and by its `project#N` ref.
const ADMITTED: [(&str, &str); 4] = [
    (CLAIMED_BY_CHILD, "lineage-foreign#1"),
    (CREATED_BY_CHILD, "lineage-foreign#2"),
    (CLAIMED_BY_GRANDCHILD, "lineage-foreign#8"),
    (DELEGATED_BY_CHILD, "lineage-foreign#9"),
];

/// The foreign tasks no descendant of the caller admits, each with its `project#N` ref.
const REFUSED: [(&str, &str); 6] = [
    (CLAIMED_BY_STRANGER, "lineage-foreign#3"),
    (CLAIMED_BY_ANCESTOR, "lineage-foreign#4"),
    (CLAIMED_BY_CALLER, "lineage-foreign#5"),
    (CLAIMED_BY_REMOTE_CHILD, "lineage-foreign#6"),
    (QUIET_TASK, "lineage-quiet#1"),
    (CLAIMED_IN_CYCLE, "lineage-foreign#7"),
];

const EVIDENCE_SESSION: &str = "task evidence requires an authenticated project session";

/// Seed the lineage on top of the guarded-link fixture, whose caller is `LINK_CALLER`.
async fn seed_lineage(client: &Client) -> Result<()> {
    client
        .batch_execute(&format!(
            "INSERT INTO projects (id, name) VALUES
                ('{FOREIGN_PROJECT}', 'lineage-foreign'), ('{QUIET_PROJECT}', 'lineage-quiet');
             INSERT INTO machines (id, hostname, owner_user_id)
                SELECT '{REMOTE_MACHINE}'::uuid, 'remote', owner_user_id FROM machines
                WHERE id = '{MACHINE}';
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, status,
                                   seq_num, parent_session_id)
                VALUES
                ('{ANCESTOR}', '{ANCESTOR}', '{MACHINE}', 'codex', '{FOREIGN_PROJECT}', 'active',
                 1, NULL),
                ('{CHILD}', '{CHILD}', '{MACHINE}', 'codex', '{FOREIGN_PROJECT}', 'active', 2,
                 '{LINK_CALLER}'),
                ('{STRANGER}', '{STRANGER}', '{MACHINE}', 'codex', '{FOREIGN_PROJECT}', 'active',
                 3, NULL),
                ('{REMOTE_CHILD}', '{REMOTE_CHILD}', '{REMOTE_MACHINE}', 'codex',
                 '{FOREIGN_PROJECT}', 'active', 4, '{LINK_CALLER}'),
                ('{LOCAL_CHILD}', '{LOCAL_CHILD}', '{MACHINE}', 'codex', '{LINK_PROJECT}',
                 'active', 3, '{LINK_CALLER}'),
                ('{QUIET_REMOTE}', '{QUIET_REMOTE}', '{REMOTE_MACHINE}', 'codex',
                 '{QUIET_PROJECT}', 'active', 1, NULL),
                ('{CYCLE_A}', '{CYCLE_A}', '{MACHINE}', 'codex', '{FOREIGN_PROJECT}', 'active',
                 5, NULL),
                ('{CYCLE_B}', '{CYCLE_B}', '{MACHINE}', 'codex', '{FOREIGN_PROJECT}', 'active',
                 6, '{CYCLE_A}'),
                ('{GRANDCHILD}', '{GRANDCHILD}', '{MACHINE}', 'codex', '{FOREIGN_PROJECT}',
                 'active', 7, '{CHILD}'),
                ('{REMOTE_CALLER}', '{REMOTE_CALLER}', '{REMOTE_MACHINE}', 'codex',
                 '{LINK_PROJECT}', 'active', 4, NULL),
                ('{REMOTE_CALLERS_CHILD}', '{REMOTE_CALLERS_CHILD}', '{MACHINE}', 'codex',
                 '{FOREIGN_PROJECT}', 'active', 8, '{REMOTE_CALLER}');
             UPDATE sessions SET parent_session_id = '{CYCLE_B}' WHERE id = '{CYCLE_A}';
             UPDATE sessions SET parent_session_id = '{ANCESTOR}' WHERE id = '{LINK_CALLER}';
             INSERT INTO tasks (id, project_id, title, seq_num, claimed_by_session_id,
                                created_in_session_id, delegated_by_session_id)
                VALUES
                ('{CLAIMED_BY_CHILD}', '{FOREIGN_PROJECT}', 'claimed by child', 1, '{CHILD}',
                 NULL, NULL),
                ('{CREATED_BY_CHILD}', '{FOREIGN_PROJECT}', 'created by child', 2, NULL,
                 '{CHILD}', NULL),
                ('{CLAIMED_BY_STRANGER}', '{FOREIGN_PROJECT}', 'stranger', 3, '{STRANGER}',
                 NULL, NULL),
                ('{CLAIMED_BY_ANCESTOR}', '{FOREIGN_PROJECT}', 'ancestor', 4, '{ANCESTOR}',
                 NULL, NULL),
                ('{CLAIMED_BY_CALLER}', '{FOREIGN_PROJECT}', 'caller', 5, '{LINK_CALLER}', NULL,
                 NULL),
                ('{CLAIMED_BY_REMOTE_CHILD}', '{FOREIGN_PROJECT}', 'remote child', 6,
                 '{REMOTE_CHILD}', NULL, NULL),
                ('{QUIET_TASK}', '{QUIET_PROJECT}', 'quiet', 1, '{LOCAL_CHILD}', NULL, NULL),
                ('{CLAIMED_IN_CYCLE}', '{FOREIGN_PROJECT}', 'cycle', 7, '{CYCLE_A}', NULL, NULL),
                ('{CLAIMED_BY_GRANDCHILD}', '{FOREIGN_PROJECT}', 'grandchild', 8,
                 '{GRANDCHILD}', NULL, NULL),
                ('{DELEGATED_BY_CHILD}', '{FOREIGN_PROJECT}', 'delegated by child', 9, NULL,
                 NULL, '{CHILD}'),
                ('{OWNED_BY_REMOTE_CALLER}', '{FOREIGN_PROJECT}', 'remote caller', 10,
                 '{REMOTE_CALLERS_CHILD}', NULL, NULL);"
        ))
        .await?;
    Ok(())
}

/// Call `tool` as `session`, whose verified claims name `project`, on this machine.
async fn call(
    registry: &ToolRegistry,
    tool: &str,
    session: &str,
    project: &str,
    args: Value,
) -> Result<Value> {
    let context = ToolContext {
        session_id: Some(session.into()),
        project_id: Some(project.into()),
        machine_id: Some(MACHINE.into()),
        caller: Some(ToolCaller::Session {
            session_id: session.into(),
            project_id: project.into(),
            user_id: None,
        }),
        ..Default::default()
    };
    Ok(registry.call(TASKS, tool, context, args).await?)
}

async fn is_closed(client: &Client, task: &str) -> Result<bool> {
    Ok(client
        .query_one(
            "SELECT closed_at IS NOT NULL FROM tasks WHERE id = $1::text::uuid",
            &[&task],
        )
        .await?
        .get(0))
}

#[test]
fn list_attestations_admits_a_task_its_descendant_owns() -> Result<()> {
    with_database_url(async |url, client| {
        seed_guarded_links(&client).await?;
        seed_link_claim_grant(&client).await?;
        seed_lineage(&client).await?;
        let registry = registry(vec![attestation_fragment(pool(&url)?)])?;
        let list = async |session: &str, project: &str, task: &str| {
            call(
                &registry,
                "list_attestations",
                session,
                project,
                json!({"task_id": task}),
            )
            .await
        };
        let not_found = json!({"error": "task_not_found"});
        for (id, reference) in REFUSED {
            for task in [id, reference] {
                assert_eq!(
                    list(LINK_CALLER, LINK_PROJECT, task).await?,
                    not_found,
                    "{task}"
                );
            }
        }
        // A caller stored on another machine (Python's condition (a)).
        for task in [OWNED_BY_REMOTE_CALLER, "lineage-foreign#10"] {
            assert_eq!(
                list(REMOTE_CALLER, LINK_PROJECT, task).await?,
                not_found,
                "{task}"
            );
        }
        // Claims that name a project other than the caller's stored one.
        assert_eq!(
            list(LINK_CALLER, QUIET_PROJECT, CLAIMED_BY_CHILD).await?,
            json!({"error": EVIDENCE_SESSION})
        );
        for (id, reference) in ADMITTED {
            for task in [id, reference] {
                assert_eq!(
                    list(LINK_CALLER, LINK_PROJECT, task).await?,
                    json!({"attestations": []}),
                    "{task}"
                );
            }
        }
        Ok(())
    })
}

#[test]
fn record_attestation_judges_its_author_on_a_task_its_descendant_owns() -> Result<()> {
    with_database_url(async |url, client| {
        let registry = close_effects_registry(&client, &url).await?;
        seed_lineage(&client).await?;
        let attest = async |session: &str, project: &str, task: &str| {
            call(
                &registry,
                "record_attestation",
                session,
                project,
                json!({"task_id": task, "kind": "fixture-proof", "result": "verified",
                       "summary": "Foreign proof"}),
            )
            .await
        };
        let not_found = json!({"error": "task_not_found"});
        for (id, reference) in REFUSED {
            for task in [id, reference] {
                assert_eq!(
                    attest(LINK_CALLER, LINK_PROJECT, task).await?,
                    not_found,
                    "{task}"
                );
            }
        }
        for task in [OWNED_BY_REMOTE_CALLER, "lineage-foreign#10"] {
            assert_eq!(
                attest(REMOTE_CALLER, LINK_PROJECT, task).await?,
                not_found,
                "{task}"
            );
        }
        assert_eq!(
            attest(LINK_CALLER, QUIET_PROJECT, CLAIMED_BY_CHILD).await?,
            json!({"error": EVIDENCE_SESSION})
        );
        // Admitted, the task reaches Python's author check, which requires an author of the
        // task's own project (src/gobby/tasks/attestations.py:235-239).
        for (id, reference) in ADMITTED {
            for task in [id, reference] {
                assert_eq!(
                    attest(LINK_CALLER, LINK_PROJECT, task).await?,
                    json!({"error": "attestation author must be a registered session in this project"}),
                    "{task}"
                );
            }
        }
        let records: i64 = client
            .query_one(
                "SELECT count(*) FROM task_comments WHERE author_type = 'task_attestation'",
                &[],
            )
            .await?
            .get(0);
        assert_eq!(records, 0);
        Ok(())
    })
}

#[test]
fn close_task_admits_a_task_its_descendant_owns() -> Result<()> {
    with_database_url(async |url, client| {
        let registry = close_effects_registry(&client, &url).await?;
        seed_lineage(&client).await?;
        let close = async |session: &str, project: &str, args: Value| {
            call(&registry, "close_task", session, project, args).await
        };
        let refused = REFUSED
            .map(|(id, reference)| (LINK_CALLER, id, reference))
            .into_iter()
            .chain([(REMOTE_CALLER, OWNED_BY_REMOTE_CALLER, "lineage-foreign#10")]);
        for (session, id, reference) in refused {
            let project = LINK_PROJECT;
            let by_id = close(session, project, json!({"task_id": id})).await?;
            assert_eq!(by_id["error"], "invalid_session", "{id}: {by_id}");
            let by_reference = close(session, project, json!({"task_id": reference})).await?;
            assert_eq!(
                by_reference["error"], "task_not_found",
                "{reference}: {by_reference}"
            );
            assert!(!is_closed(&client, id).await?, "{id}");
        }
        // Claims that name a project other than the caller's stored one.
        let spoofed = close(
            LINK_CALLER,
            QUIET_PROJECT,
            json!({"task_id": CLAIMED_BY_CHILD}),
        )
        .await?;
        assert_eq!(spoofed["error"], "invalid_session", "{spoofed}");
        assert!(!is_closed(&client, CLAIMED_BY_CHILD).await?);
        for (id, reference) in ADMITTED {
            for task in [id, reference] {
                let preview = close(
                    LINK_CALLER,
                    LINK_PROJECT,
                    json!({"task_id": task, "preview": true}),
                )
                .await?;
                assert_eq!(preview["task_id"], id, "{task}: {preview}");
                assert_eq!(preview["can_close"], true, "{task}: {preview}");
            }
            assert!(!is_closed(&client, id).await?, "{id}");
        }
        let closed = close(
            LINK_CALLER,
            LINK_PROJECT,
            json!({"task_id": "lineage-foreign#2"}),
        )
        .await?;
        assert_eq!(closed["closed"], true, "{closed}");
        assert!(is_closed(&client, CREATED_BY_CHILD).await?);
        Ok(())
    })
}

/// Admission resolves a task for its lifecycle; it never authorizes a claim
/// (lifecycle_access.py:100-104).
#[test]
fn claim_task_refuses_a_task_its_descendant_owns() -> Result<()> {
    with_database_url(async |url, client| {
        seed_guarded_links(&client).await?;
        seed_link_claim_grant(&client).await?;
        seed_lineage(&client).await?;
        let registry = registry(gobby_tasks::mcp::claim_candidate_fragments(
            pool(&url)?,
            MACHINE.parse()?,
            None,
            None,
            None,
        ))?;
        let claim = async |task: &str| {
            call(
                &registry,
                "claim_task",
                LINK_CALLER,
                LINK_PROJECT,
                json!({"task_id": task}),
            )
            .await
        };
        // The id resolves in any project; the claim's own project check refuses it.
        assert_eq!(
            claim(CREATED_BY_CHILD).await?,
            json!({
                "error": "Cannot claim a task from a different project",
                "task_project": FOREIGN_PROJECT,
                "session_project": LINK_PROJECT,
            })
        );
        // A `project#N` ref resolves only in the caller's project.
        let scoped = claim("lineage-foreign#2").await?;
        assert_eq!(scoped["success"], json!(false), "{scoped}");
        assert_eq!(scoped["error_code"], json!("TASK_NOT_FOUND"), "{scoped}");
        let claimant: Option<String> = client
            .query_one(
                "SELECT claimed_by_session_id::text FROM tasks WHERE id = $1::text::uuid",
                &[&CREATED_BY_CHILD],
            )
            .await?
            .get(0);
        assert_eq!(claimant, None);
        Ok(())
    })
}
