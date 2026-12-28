//! Resetting expansion output. T = `expansion/test_tasks_expansion_apply.py`.
//!
//! The rows seed the applied output directly, so they do not depend on the native apply.
use super::*;

/// The generated tree of one applied run.
struct Output {
    parent: Uuid,
    phase: Uuid,
    leaf: Uuid,
    leaf_ref: String,
    run: Uuid,
}

/// Marks `created` as the output of a completed run of `parent`.
async fn applied(fx: &Fx, parent: Uuid, created: &[Uuid]) -> Result<Uuid> {
    let run = fx.run(parent, &json!({"phases": [], "tasks": []})).await?;
    fx.exec(
        "UPDATE expansion_runs
            SET status = 'completed', created_task_ids_json = $2, task_id_map_json = '{}'
          WHERE id = $1",
        &[&run, &json!(created)],
    )
    .await?;
    fx.exec(
        "INSERT INTO task_artifacts (task_id, expansion_run_id) VALUES ($1, $2)
         ON CONFLICT (task_id) DO UPDATE SET expansion_run_id = EXCLUDED.expansion_run_id",
        &[&parent, &run],
    )
    .await?;
    Ok(run)
}

async fn output(fx: &Fx) -> Result<Output> {
    let parent = fx.parent().await?;
    let (phase, _) = fx.epic("Phase", Some(parent)).await?;
    let (leaf, leaf_ref) = fx.task_in(PROJECT, "Leaf", Some(phase), "task").await?;
    fx.exec(
        "INSERT INTO task_dependencies (task_id, depends_on, dep_type)
         VALUES ($1, $2, 'blocks'), ($2, $3, 'blocks')",
        &[&parent, &phase, &leaf],
    )
    .await?;
    let run = applied(fx, parent, &[phase, leaf]).await?;
    Ok(Output {
        parent,
        phase,
        leaf,
        leaf_ref,
        run,
    })
}

async fn exists(fx: &Fx, task: Uuid) -> Result<bool> {
    let row = fx
        .client
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM tasks WHERE id = $1)",
            &[&task],
        )
        .await?;
    Ok(row.get(0))
}

/// T:262. Leaves go before their phase (`_reset.py:85-97`).
#[test]
fn reset_deletes_only_the_output_of_the_run() -> Result<()> {
    database(async |fx| {
        let made = output(&fx).await?;
        let (unrelated, _) = fx.epic("Planning child", Some(made.parent)).await?;
        let result = fx.reset(made.parent, Some(made.run)).await?;
        assert_eq!(
            result,
            ResetOutput {
                parent_task_id: made.parent,
                run_id: Some(made.run),
                deleted_task_ids: vec![made.leaf, made.phase],
            }
        );
        assert_eq!(fx.children(made.parent).await?, ["Planning child"]);
        assert!(exists(&fx, unrelated).await?);
        assert!(!exists(&fx, made.leaf).await?);
        assert_eq!(fx.blockers(made.parent).await?, BTreeSet::new());
        assert_eq!(
            fx.artifact(made.parent, "expansion_run_id").await?,
            Value::Null
        );
        let log = fx
            .client
            .query_one(
                "SELECT logs_json -> -1 FROM expansion_runs WHERE id = $1",
                &[&made.run],
            )
            .await?
            .get::<_, Value>(0);
        assert_eq!(log["level"], "info");
        assert_eq!(log["message"], "Reset expansion output");
        assert_eq!(
            log["extra"],
            json!({"deleted_task_ids": [made.leaf, made.phase]})
        );
        Ok(())
    })
}

/// A phase under a declared root goes, and the root stays though nothing else is in it. Python also
/// deletes the root, because `_ancestor_ids_between` (`_reset.py:167`) returns the ancestors of a
/// chain that never meets the parent.
#[test]
fn reset_keeps_a_declared_root() -> Result<()> {
    database(async |fx| {
        let parent = fx.parent().await?;
        let (root, _) = fx.epic("Declared root", None).await?;
        let (phase, _) = fx.epic("Phase", Some(root)).await?;
        let (leaf, _) = fx.task_in(PROJECT, "Leaf", Some(phase), "task").await?;
        let run = applied(&fx, parent, &[phase, leaf]).await?;
        let result = fx.reset(parent, Some(run)).await?;
        assert_eq!(result.deleted_task_ids, [leaf, phase]);
        assert!(exists(&fx, root).await?);
        Ok(())
    })
}

/// `_reset.py:77,99-101`: without a run id the latest run that still has output is reset, and the
/// parent keeps an artifact that names another run.
#[test]
fn reset_finds_the_latest_run_with_output() -> Result<()> {
    database(async |fx| {
        let made = output(&fx).await?;
        let gone = applied(&fx, made.parent, &[Uuid::from_u128(0xdead)]).await?;
        let result = fx.reset(made.parent, None).await?;
        assert_eq!(result.run_id, Some(made.run));
        assert_eq!(result.deleted_task_ids, [made.leaf, made.phase]);
        assert_eq!(
            fx.artifact(made.parent, "expansion_run_id").await?,
            json!(gone)
        );

        let nothing = fx.reset(made.parent, None).await?;
        assert_eq!(nothing.run_id, None);
        assert!(nothing.deleted_task_ids.is_empty());
        assert_eq!(
            fx.artifact(made.parent, "expansion_run_id").await?,
            Value::Null
        );
        Ok(())
    })
}

/// T:358.
#[test]
fn reset_includes_a_phase_the_run_did_not_record() -> Result<()> {
    database(async |fx| {
        let made = output(&fx).await?;
        fx.exec(
            "UPDATE expansion_runs SET created_task_ids_json = $2 WHERE id = $1",
            &[&made.run, &json!([made.leaf])],
        )
        .await?;
        let result = fx.reset(made.parent, Some(made.run)).await?;
        assert_eq!(result.deleted_task_ids, [made.leaf, made.phase]);
        Ok(())
    })
}

/// T:301, failing at the phase epic after its leaf is gone.
#[test]
fn a_failed_deletion_restores_the_others() -> Result<()> {
    database(async |fx| {
        let made = output(&fx).await?;
        fx.client
            .batch_execute(
                "CREATE FUNCTION refuse_epic() RETURNS trigger LANGUAGE plpgsql AS $$
                 BEGIN
                    IF OLD.task_type = 'epic' THEN
                        RAISE EXCEPTION 'injected with % children',
                            (SELECT count(*) FROM tasks WHERE parent_task_id = OLD.id);
                    END IF;
                    RETURN OLD;
                 END $$;
                 CREATE TRIGGER refuse_epic BEFORE DELETE ON tasks
                    FOR EACH ROW EXECUTE FUNCTION refuse_epic();",
            )
            .await?;
        let before = fx.snapshot().await?;
        let error = fx
            .reset(made.parent, Some(made.run))
            .await
            .err()
            .context("reset succeeded")?;
        let WriteError::Transaction(TransactionError::Server(server)) = error else {
            bail!("another failure came first: {error}");
        };
        let message = server.as_db_error().map(|error| error.message().to_owned());
        assert_eq!(message.as_deref(), Some("injected with 0 children"));
        assert_eq!(fx.snapshot().await?, before);
        Ok(())
    })
}

/// T:404 and `_reset.py:180-209`, with every reason at once to pin the text and its order.
#[test]
fn reset_refuses_started_output_as_a_whole() -> Result<()> {
    database(async |fx| {
        let made = output(&fx).await?;
        let (_, child) = fx
            .task_in(PROJECT, "Manual", Some(made.leaf), "task")
            .await?;
        fx.exec(
            "UPDATE tasks SET claimed_by_session_id = $2, commits = jsonb_build_array($3::text),
                              closed_at = now(), closed_reason = 'done', escalated_at = now()
              WHERE id = $1",
            &[&made.leaf, &SESSION, &COMMIT],
        )
        .await?;
        fx.exec(
            "INSERT INTO task_artifacts (task_id, worktree_path, worktree_id)
             VALUES ($1, '/synthetic/worktree', gen_random_uuid())",
            &[&made.leaf],
        )
        .await?;
        let before = fx.snapshot().await?;
        let error = fx
            .reset(made.parent, Some(made.run))
            .await
            .err()
            .context("reset succeeded")?;
        let leaf = &made.leaf_ref;
        assert_eq!(
            error.to_string(),
            format!(
                "Cannot reset expansion output: {leaf} is claimed; {leaf} has linked commits; \
                 {leaf} is closed; {leaf} is escalated; {leaf} has isolation artifacts; \
                 {leaf} has non-expansion child {child}"
            )
        );
        assert_eq!(fx.snapshot().await?, before);
        Ok(())
    })
}

/// `expansion/test_reset_concurrency.py:25`: the checks see what was committed while reset waited.
#[test]
fn a_protection_committed_first_refuses_the_reset() -> Result<()> {
    database(async |fx| {
        for (change, reason) in [
            (
                format!("UPDATE tasks SET claimed_by_session_id = '{SESSION}' WHERE id = $1"),
                "is claimed",
            ),
            (
                "UPDATE tasks SET closed_at = now(), closed_reason = 'done' WHERE id = $1"
                    .to_owned(),
                "is closed",
            ),
            (
                "UPDATE tasks SET escalated_at = now() WHERE id = $1".to_owned(),
                "is escalated",
            ),
            (
                format!("UPDATE tasks SET commits = '[\"{COMMIT}\"]' WHERE id = $1"),
                "has linked commits",
            ),
            (
                "INSERT INTO task_artifacts (task_id, worktree_path, worktree_id)
                 VALUES ($1, '/synthetic/worktree', gen_random_uuid())"
                    .to_owned(),
                "has isolation artifacts",
            ),
        ] {
            let made = output(&fx).await?;
            let holder = fx.connect().await?;
            hold_task(&holder, made.leaf).await?;
            let reset = fx.reset(made.parent, Some(made.run));
            let error = while_waiting(&fx, 1, reset, async || {
                holder.execute(&change, &[&made.leaf]).await?;
                Ok(holder.batch_execute("COMMIT").await?)
            })
            .await?
            .err()
            .with_context(|| format!("reset succeeded: {reason}"))?;
            assert_eq!(
                error.to_string(),
                format!("Cannot reset expansion output: {} {reason}", made.leaf_ref)
            );
            assert!(exists(&fx, made.leaf).await?, "{reason}");
            assert!(exists(&fx, made.phase).await?, "{reason}");
        }
        Ok(())
    })
}

/// `_reset.py:67,119-125`: a missing parent, an unknown run, and a run of another parent, in this
/// project or a foreign one.
#[test]
fn reset_refuses_a_parent_or_run_that_does_not_fit() -> Result<()> {
    database(async |fx| {
        let made = output(&fx).await?;
        let sibling = fx.parent().await?;
        let (foreign, _) = fx.task_in(FOREIGN_PROJECT, "Foreign", None, "epic").await?;
        let unknown = Uuid::from_u128(0xdead);
        let before = fx.snapshot().await?;
        for (parent, run, message) in [
            (unknown, made.run, format!("Task {unknown} not found")),
            (
                made.parent,
                unknown,
                format!("Expansion run {unknown} not found"),
            ),
            (
                sibling,
                made.run,
                format!(
                    "Expansion run {} does not belong to task {sibling}",
                    made.run
                ),
            ),
            (
                foreign,
                made.run,
                format!(
                    "Expansion run {} does not belong to task {foreign}",
                    made.run
                ),
            ),
        ] {
            let error = fx
                .reset(parent, Some(run))
                .await
                .err()
                .context("reset succeeded")?;
            assert_eq!(error.to_string(), message);
            assert_eq!(fx.snapshot().await?, before);
        }
        Ok(())
    })
}

/// Ruling on #27393, point 3.
#[test]
fn reset_refuses_superseded_and_revoked_leases() -> Result<()> {
    database(async |fx| {
        let made = output(&fx).await?;
        refuses_lost_leases(&fx, async || fx.reset(made.parent, Some(made.run)).await).await
    })
}
