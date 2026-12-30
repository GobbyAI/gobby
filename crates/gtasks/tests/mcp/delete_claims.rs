//! `delete_task` releases the deleted tasks' claims (RED 3900).
//!
//! A delete removes each deleted task id from the `claimed_tasks` of every session that lists
//! it, in the delete's transaction, as a claim release does: `task_claimed`, `active_task_id`
//! and `task_has_commits` follow the claims left, and edit attribution is kept. Python's delete
//! leaves the entry, which then refuses the holder's later edits and commits as
//! live-attributed to a task that no longer exists (declared difference, coordinator ruling on
//! order 3900). A refused delete releases nothing, and a session that lists no deleted task
//! gains no variables row.

use super::*;

/// A claimed-task id that names no stored task.
const UNRELATED: &str = "d8100000-0000-4000-8000-000000000001";

/// Store `session`'s claim ledger: `claims`, the selected task, and one edited file per claim.
async fn hold(client: &Client, session: &str, claims: Value, active: &str) -> Result<()> {
    let edited: serde_json::Map<String, Value> = claims
        .as_object()
        .into_iter()
        .flat_map(|claims| claims.keys())
        .map(|task| (task.clone(), json!([format!("{task}.rs")])))
        .collect();
    let variables = json!({
        "claimed_tasks": claims,
        "active_task_id": active,
        "task_claimed": true,
        "task_has_commits": true,
        "task_edited_files": edited,
    });
    client
        .execute(
            "INSERT INTO session_variables (session_id, variables)
             VALUES ($1::text::uuid, $2::text::jsonb)",
            &[&session, &variables.to_string()],
        )
        .await?;
    Ok(())
}

/// `session`'s stored variables, or `None` without a row.
async fn ledger(client: &Client, session: &str) -> Result<Option<Value>> {
    client
        .query_opt(
            "SELECT variables::text FROM session_variables WHERE session_id = $1::text::uuid",
            &[&session],
        )
        .await?
        .map(|row| Ok(serde_json::from_str(&row.get::<_, String>(0))?))
        .transpose()
}

/// The claim keys a release writes, with the kept edit attribution, from a stored ledger.
fn claim_state(ledger: Option<&Value>) -> Value {
    let ledger = ledger.unwrap_or(&Value::Null);
    json!({
        "claimed_tasks": ledger["claimed_tasks"],
        "active_task_id": ledger["active_task_id"],
        "task_claimed": ledger["task_claimed"],
        "task_has_commits": ledger["task_has_commits"],
        "task_edited_files": ledger["task_edited_files"],
    })
}

async fn delete_as(registry: &ToolRegistry, session: &str, arguments: Value) -> Result<Value> {
    Ok(registry
        .call(
            TASKS,
            "delete_task",
            session_context(session, LINK_PROJECT),
            arguments,
        )
        .await?)
}

/// The owner deletes its claimed task: the owner's entry and a stale copy another session
/// still lists both go, the claims left stay selected or not as a release leaves them, and the
/// last release clears `task_claimed` and `task_has_commits`.
#[test]
fn delete_task_releases_every_sessions_claim_on_the_deleted_task() -> Result<()> {
    with_database_url(async |url, client| {
        seed_guarded_links(&client).await?;
        hold(
            &client,
            LINK_OWNER,
            json!({LINK_TASK: "#1", LINK_OTHER_TASK: "#2"}),
            LINK_TASK,
        )
        .await?;
        hold(
            &client,
            LINK_CALLER,
            json!({LINK_TASK: "#1", UNRELATED: "#9"}),
            UNRELATED,
        )
        .await?;
        let registry = delete_registry(&url, &Vacated::new(true))?;

        assert_eq!(
            delete_as(&registry, LINK_OWNER, json!({"task_id": "#1"})).await?,
            json!({"ref": "#1", "deleted_task_id": LINK_TASK})
        );
        assert_eq!(
            claim_state(ledger(&client, LINK_OWNER).await?.as_ref()),
            json!({
                "claimed_tasks": {LINK_OTHER_TASK: "#2"},
                "active_task_id": null,
                "task_claimed": true,
                "task_has_commits": true,
                "task_edited_files": {
                    LINK_TASK: [format!("{LINK_TASK}.rs")],
                    LINK_OTHER_TASK: [format!("{LINK_OTHER_TASK}.rs")],
                },
            })
        );
        assert_eq!(
            claim_state(ledger(&client, LINK_CALLER).await?.as_ref()),
            json!({
                "claimed_tasks": {UNRELATED: "#9"},
                "active_task_id": UNRELATED,
                "task_claimed": true,
                "task_has_commits": true,
                "task_edited_files": {
                    LINK_TASK: [format!("{LINK_TASK}.rs")],
                    UNRELATED: [format!("{UNRELATED}.rs")],
                },
            })
        );

        assert_eq!(
            delete_as(&registry, LINK_OWNER, json!({"task_id": "#2"})).await?,
            json!({"ref": "#2", "deleted_task_id": LINK_OTHER_TASK})
        );
        let owner = claim_state(ledger(&client, LINK_OWNER).await?.as_ref());
        assert_eq!(owner["claimed_tasks"], json!({}));
        assert_eq!(owner["active_task_id"], Value::Null);
        assert_eq!(owner["task_claimed"], json!(false));
        assert_eq!(owner["task_has_commits"], json!(false));
        Ok(())
    })
}

/// A delegated caller deletes the owner's task: the owner's entry goes, and the caller, which
/// lists no deleted task and has no variables row, gains none.
#[test]
fn delete_task_by_a_delegate_releases_the_owners_claim() -> Result<()> {
    with_database_url(async |url, client| {
        seed_guarded_links(&client).await?;
        hold(
            &client,
            LINK_OWNER,
            json!({LINK_TASK: "#1", LINK_OTHER_TASK: "#2"}),
            LINK_OTHER_TASK,
        )
        .await?;
        delegate(&client, LINK_CALLER, LINK_OWNER, "pending", LINK_OTHER_TASK).await?;
        let registry = delete_registry(&url, &Vacated::new(true))?;

        assert_eq!(
            delete_as(&registry, LINK_CALLER, json!({"task_id": "#2"})).await?,
            json!({"ref": "#2", "deleted_task_id": LINK_OTHER_TASK})
        );
        let owner = claim_state(ledger(&client, LINK_OWNER).await?.as_ref());
        assert_eq!(owner["claimed_tasks"], json!({LINK_TASK: "#1"}));
        assert_eq!(owner["active_task_id"], Value::Null);
        assert_eq!(owner["task_claimed"], json!(true));
        assert_eq!(ledger(&client, LINK_CALLER).await?, None);
        Ok(())
    })
}

/// A cascade releases every member it deletes from every session listing it, and leaves a
/// claim on a task it does not reach.
#[test]
fn delete_task_cascade_releases_each_deleted_members_claims() -> Result<()> {
    with_database_url(async |url, client| {
        seed_guarded_links(&client).await?;
        // #3 has a child #4; #6 depends on #3. The owner claims #3 and #6; the caller's ledger
        // still lists #4.
        insert_task(
            &client,
            DELETE_PARENT,
            LINK_PROJECT,
            3,
            None,
            Some(LINK_OWNER),
        )
        .await?;
        insert_task(
            &client,
            DELETE_CHILD,
            LINK_PROJECT,
            4,
            Some(DELETE_PARENT),
            None,
        )
        .await?;
        insert_task(
            &client,
            DELETE_DEPENDENT,
            LINK_PROJECT,
            6,
            None,
            Some(LINK_OWNER),
        )
        .await?;
        client
            .execute(
                "INSERT INTO task_dependencies (task_id, depends_on, dep_type)
                 VALUES ($1::text::uuid, $2::text::uuid, 'blocks')",
                &[&DELETE_DEPENDENT, &DELETE_PARENT],
            )
            .await?;
        hold(
            &client,
            LINK_OWNER,
            json!({DELETE_PARENT: "#3", DELETE_DEPENDENT: "#6", LINK_TASK: "#1"}),
            DELETE_DEPENDENT,
        )
        .await?;
        hold(
            &client,
            LINK_CALLER,
            json!({DELETE_CHILD: "#4"}),
            DELETE_CHILD,
        )
        .await?;
        let registry = delete_registry(&url, &Vacated::new(true))?;

        assert_eq!(
            delete_as(
                &registry,
                LINK_OWNER,
                json!({"task_id": "#3", "cascade": true})
            )
            .await?,
            json!({"ref": "#3", "deleted_task_id": DELETE_PARENT})
        );
        let owner = claim_state(ledger(&client, LINK_OWNER).await?.as_ref());
        assert_eq!(owner["claimed_tasks"], json!({LINK_TASK: "#1"}));
        assert_eq!(owner["active_task_id"], Value::Null);
        assert_eq!(owner["task_claimed"], json!(true));
        assert_eq!(owner["task_has_commits"], json!(true));
        let caller = claim_state(ledger(&client, LINK_CALLER).await?.as_ref());
        assert_eq!(caller["claimed_tasks"], json!({}));
        assert_eq!(caller["active_task_id"], Value::Null);
        assert_eq!(caller["task_claimed"], json!(false));
        assert_eq!(caller["task_has_commits"], json!(false));
        Ok(())
    })
}

/// A caller admitted by its `manage_task_claims` grant deletes another session's task. The grant
/// read holds the caller's variable row, which the caller's own stale claim also makes a holder
/// row: both holders are locked before that read, and both are released with the caller's role
/// kept.
#[test]
fn delete_task_by_a_grant_holder_releases_every_holder() -> Result<()> {
    with_database_url(async |url, client| {
        seed_guarded_links(&client).await?;
        seed_link_claim_grant(&client).await?;
        hold(
            &client,
            LINK_OWNER,
            json!({LINK_TASK: "#1", LINK_OTHER_TASK: "#2"}),
            LINK_TASK,
        )
        .await?;
        client
            .execute(
                "UPDATE session_variables SET variables = variables
                     || jsonb_build_object('claimed_tasks', jsonb_build_object($2::text, '#1'),
                                           'active_task_id', $2::text, 'task_claimed', true)
                 WHERE session_id = $1::text::uuid",
                &[&LINK_CALLER, &LINK_TASK],
            )
            .await?;
        let registry = delete_registry(&url, &Vacated::new(true))?;

        assert_eq!(
            delete_as(&registry, LINK_CALLER, json!({"task_id": "#1"})).await?,
            json!({"ref": "#1", "deleted_task_id": LINK_TASK})
        );
        let owner = claim_state(ledger(&client, LINK_OWNER).await?.as_ref());
        assert_eq!(owner["claimed_tasks"], json!({LINK_OTHER_TASK: "#2"}));
        assert_eq!(owner["active_task_id"], Value::Null);
        let caller = ledger(&client, LINK_CALLER).await?.unwrap_or_default();
        assert_eq!(caller["claimed_tasks"], json!({}));
        assert_eq!(caller["task_claimed"], json!(false));
        assert_eq!(caller["active_task_id"], Value::Null);
        assert_eq!(caller["_agent_type"], json!("claim-link-fixture"));
        Ok(())
    })
}

/// Python takes the project from the task a UUID names, so an operator's call needs none of its
/// own. The claim refusal stays.
#[test]
fn an_operator_without_a_project_deletes_an_unclaimed_task_by_uuid() -> Result<()> {
    with_database_url(async |url, client| {
        seed_guarded_links(&client).await?;
        client
            .execute(
                "UPDATE tasks SET claimed_by_session_id = NULL WHERE id = $1::text::uuid",
                &[&LINK_OTHER_TASK],
            )
            .await?;
        let registry = delete_registry(&url, &Vacated::new(true))?;
        let context = ToolContext {
            machine_id: Some(MACHINE.to_owned()),
            caller: Some(ToolCaller::ApiKey {
                user_id: "operator".to_owned(),
            }),
            ..ToolContext::default()
        };
        let delete = async |task: &str| {
            registry
                .call(
                    TASKS,
                    "delete_task",
                    context.clone(),
                    json!({"task_id": task}),
                )
                .await
        };
        let refused = delete(LINK_TASK).await?;
        assert_eq!(refused["error_code"], "SESSION_REQUIRED", "{refused}");
        assert_eq!(
            delete(LINK_OTHER_TASK).await?,
            json!({"ref": "#2", "deleted_task_id": LINK_OTHER_TASK})
        );
        let left = client
            .query("SELECT id::text FROM tasks", &[])
            .await?
            .iter()
            .map(|row| row.get::<_, String>(0))
            .collect::<Vec<_>>();
        assert_eq!(left, [LINK_TASK]);
        Ok(())
    })
}

/// A delete refused for another session's claim, or for children without `cascade`, releases
/// nothing.
#[test]
fn a_refused_delete_keeps_every_claim() -> Result<()> {
    with_database_url(async |url, client| {
        seed_guarded_links(&client).await?;
        insert_task(
            &client,
            DELETE_CHILD,
            LINK_PROJECT,
            3,
            Some(LINK_TASK),
            None,
        )
        .await?;
        hold(
            &client,
            LINK_OWNER,
            json!({LINK_TASK: "#1", LINK_OTHER_TASK: "#2"}),
            LINK_TASK,
        )
        .await?;
        hold(&client, LINK_CALLER, json!({LINK_TASK: "#1"}), LINK_TASK).await?;
        let registry = delete_registry(&url, &Vacated::new(true))?;
        let owner = ledger(&client, LINK_OWNER).await?;
        let caller = ledger(&client, LINK_CALLER).await?;

        assert_eq!(
            delete_as(&registry, LINK_CALLER, json!({"task_id": "#1"})).await?,
            claim_conflict("delete_task", "#1", LINK_OWNER)
        );
        assert_eq!(
            delete_as(&registry, LINK_OWNER, json!({"task_id": "#1"})).await?["error"],
            json!("has_children")
        );
        assert_eq!(ledger(&client, LINK_OWNER).await?, owner);
        assert_eq!(ledger(&client, LINK_CALLER).await?, caller);
        Ok(())
    })
}
