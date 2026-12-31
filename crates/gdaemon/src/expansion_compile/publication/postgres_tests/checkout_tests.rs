use std::fs;
#[cfg(unix)]
use std::os::unix::fs::symlink;
#[cfg(unix)]
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use gobby_plans::expansion_runs::{ExpansionRun, ExpansionStatus};
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::sync::watch;
use uuid::Uuid;

use super::{Fixture, MACHINE, ORIGINAL, OWNER, PLAN_PATH, PROJECT, RUN, TASK};
use crate::expansion_compile::{
    CheckoutBusy, CompileChecks,
    contract::{Source, read_source},
    inputs::parent_task,
    publication::{Recovery, read_run, recover_registered},
    store_compile,
};

const SESSION: Uuid = Uuid::from_u128(0x79212);
const FIRST: Uuid = Uuid::from_u128(0x79213);
const SECOND: Uuid = Uuid::from_u128(0x79214);
const OTHER_PROJECT: Uuid = Uuid::from_u128(0x79215);
const OTHER_MACHINE: Uuid = Uuid::from_u128(0x79216);

struct Checkouts {
    fixture: Fixture,
    primary: tempfile::TempDir,
    second: tempfile::TempDir,
}

impl Checkouts {
    async fn new() -> Result<Self> {
        let fixture = Fixture::new("running").await?;
        let primary = tempfile::tempdir()?;
        let second = tempfile::tempdir()?;
        for dir in [primary.path(), second.path()] {
            fs::create_dir_all(dir.join(".gobby/plans"))?;
            fs::write(
                dir.join(".gobby/project.json"),
                json!({"id": PROJECT}).to_string(),
            )?;
            fs::write(dir.join(PLAN_PATH), ORIGINAL)?;
        }
        let first_root = fixture.root.path().canonicalize()?;
        let primary_root = primary.path().canonicalize()?;
        let second_root = second.path().canonicalize()?;
        let (primary_path, first_path, second_path) = (
            primary_root.to_str().context("test path is UTF-8")?,
            first_root.to_str().context("test path is UTF-8")?,
            second_root.to_str().context("test path is UTF-8")?,
        );
        let client = fixture.pool.get().await?;
        client.execute(
            "UPDATE project_checkouts SET root_path = $3 WHERE machine_id = $1 AND project_id = $2",
            &[&MACHINE, &PROJECT, &primary_path],
        ).await?;
        client
            .execute(
                "INSERT INTO worktrees (id, machine_id, project_id, worktree_path)
             VALUES ($1, $3, $4, $5), ($2, $3, $4, $6)",
                &[
                    &FIRST,
                    &SECOND,
                    &MACHINE,
                    &PROJECT,
                    &first_path,
                    &second_path,
                ],
            )
            .await?;
        client.execute(
            "INSERT INTO sessions (id, external_id, source, machine_id, project_id, workspace_path)
             VALUES ($1, 'fixture-checkout', 'codex', $2, $3, $4)",
            &[&SESSION, &MACHINE, &PROJECT, &second_path],
        ).await?;
        let checkout = json!({
            "kind": "worktree",
            "id": FIRST,
            "root_digest": format!("{:x}", Sha256::digest(first_root.as_os_str().as_encoded_bytes())),
        });
        client
            .execute(
                "UPDATE expansion_runs SET triggering_session_id = $2,
                checkpoints_json = jsonb_set(checkpoints_json, '{compile_prepare,checkout}', $3)
             WHERE id = $1",
                &[&RUN, &SESSION, &checkout],
            )
            .await?;
        drop(client);
        Ok(Self {
            fixture,
            primary,
            second,
        })
    }

    async fn recover(&self) -> Result<Recovery> {
        let pool = &self.fixture.pool;
        recover_registered(
            pool,
            MACHINE,
            pool.capture_fence(),
            read_run(pool, RUN).await?,
            None,
            gobby_core::config::plan_file_limit::effective(None),
        )
        .await
    }

    async fn unprepared_source(&self) -> Result<(ExpansionRun, Source)> {
        let pool = &self.fixture.pool;
        let root = self.fixture.root.path().canonicalize()?;
        let client = pool.get().await?;
        client
            .execute(
                "UPDATE sessions SET workspace_path = $2 WHERE id = $1",
                &[&SESSION, &root.to_str().context("test path is UTF-8")?],
            )
            .await?;
        client
            .execute(
                "UPDATE expansion_runs SET checkpoints_json = '{}'::jsonb WHERE id = $1",
                &[&RUN],
            )
            .await?;
        drop(client);
        let run = read_run(pool, RUN).await?;
        let parent = parent_task(pool, PROJECT, TASK).await?;
        let source = read_source(
            pool,
            MACHINE,
            &run,
            &parent,
            gobby_core::config::plan_file_limit::effective(None),
        )
        .await?;
        Ok((run, source))
    }

    async fn assert_refused(&self) -> Result<()> {
        let error = self
            .recover()
            .await
            .err()
            .context("unavailable prepared checkout must refuse")?;
        assert!(error.to_string().contains("prepared checkout"));
        let run = read_run(&self.fixture.pool, RUN).await?;
        assert!(
            run.checkpoints
                .as_ref()
                .and_then(|value| value.get("compile_prepare"))
                .is_some()
        );
        assert_eq!(
            fs::read_to_string(self.second.path().join(PLAN_PATH))?,
            ORIGINAL
        );
        assert_eq!(
            fs::read_to_string(self.primary.path().join(PLAN_PATH))?,
            ORIGINAL
        );
        assert_eq!(
            self.fixture.registry_hash().await?,
            self.fixture.prepared.original_hash
        );
        Ok(())
    }
}

#[tokio::test]
async fn moved_session_recovers_only_in_pinned_worktree() -> Result<()> {
    let checkouts = Checkouts::new().await?;
    assert!(matches!(checkouts.recover().await?, Recovery::Recovered(_)));
    assert_eq!(
        fs::read_to_string(checkouts.fixture.plan_path())?,
        checkouts.fixture.prepared.candidate
    );
    assert_eq!(
        fs::read_to_string(checkouts.second.path().join(PLAN_PATH))?,
        ORIGINAL
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn rewire_uses_the_compile_checkout_after_the_session_moves() -> Result<()> {
    use std::sync::Arc;

    use gobby_core::bootstrap::RouteBackend;
    use gobby_core::family::{ConfigEpoch, Extensions, config_channel};
    use gobby_core::mcp::{ToolCaller, ToolContext, ToolRegistry};
    use gobby_tasks::closure::ClosureEvaluatorPort;
    use gobby_tasks::mcp::{compose, expansion_candidate_fragments};

    let mut checkouts = Checkouts::new().await?;
    let path = "docs/example.md";
    let first = checkouts.fixture.root.path();
    fs::create_dir(first.join("docs"))?;
    fs::write(first.join(path), b"synthetic selected checkout")?;
    fs::create_dir(checkouts.primary.path().join("docs"))?;
    symlink(
        checkouts.primary.path().join("docs"),
        checkouts.second.path().join("docs"),
    )?;

    checkouts.fixture.prepared.compiled_spec = json!({
        "version": 1, "contract_plan": true, "plan_id": "task-1-synthetic",
        "phases": [{"id": "phase-1", "title": "Docs", "summary": "Fixture", "task_ids": ["1.1"]}],
        "tasks": [{
            "id": "1.1", "phase_id": "phase-1", "title": "Write docs", "category": "docs",
            "validation": "Docs exist.", "affected_files": [path]
        }],
        "dependencies": [],
    });
    let (run, source) = checkouts.unprepared_source().await?;
    let fixture = &checkouts.fixture;
    let (_sender, cancelled) = watch::channel(false);
    let checks = CompileChecks {
        spec: fixture.prepared.compiled_spec.clone(),
        validation: fixture.prepared.compile_validation.clone(),
        qa: fixture.prepared.expansion_qa.clone(),
    };
    store_compile(
        &fixture.pool,
        &run,
        fixture.pool.capture_fence(),
        &cancelled,
        Some(&source),
        &checks,
        Some(&fixture.prepared),
    )
    .await?;
    drop(source);
    assert!(matches!(checkouts.recover().await?, Recovery::Recovered(_)));

    let applied = gobby_tasks::expansion::apply_run(&fixture.pool, RUN, Some(SESSION)).await?;
    assert_eq!(
        applied.checkpoints.context("applied checkpoints")?["compile_checkout"],
        json!({"kind": "worktree", "id": FIRST, "machine_id": MACHINE}),
    );
    let child: Uuid = applied.task_id_map.context("applied tasks")?["1.1"]
        .as_str()
        .context("applied documentation task")?
        .parse()?;
    let pool = Arc::new(checkouts.fixture.pool);
    let client = pool.get().await?;
    let moved = checkouts.second.path().canonicalize()?;
    client
        .execute(
            "UPDATE sessions SET workspace_path = $2 WHERE id = $1",
            &[&SESSION, &moved.to_str().context("second checkout path")?],
        )
        .await?;
    let removed = client
        .execute(
            "DELETE FROM task_affected_files WHERE task_id = $1",
            &[&child],
        )
        .await?;
    assert_eq!(removed, 1);
    drop(client);

    let mut extensions = Extensions::new();
    crate::closure_evaluator::install(&mut extensions, RouteBackend::Native);
    let evaluator = extensions
        .get::<ClosureEvaluatorPort>()
        .context("closure port")?;
    let registry = ToolRegistry::new(compose(expansion_candidate_fragments(
        Arc::clone(&pool),
        Arc::clone(&evaluator.0),
        config_channel(ConfigEpoch::unpublished()).1,
    )))?;
    let context = ToolContext {
        session_id: Some(SESSION.to_string()),
        project_id: Some(PROJECT.to_string()),
        machine_id: Some(MACHINE.to_string()),
        caller: Some(ToolCaller::Session {
            session_id: SESSION.to_string(),
            project_id: PROJECT.to_string(),
            user_id: Some(OWNER.to_string()),
        }),
        ..Default::default()
    };
    let reply = registry
        .call(
            "gobby-tasks-ops",
            "wire_affected_files_from_run",
            context,
            json!({"run_id": RUN}),
        )
        .await?;
    assert_eq!(reply["wired"], 1, "{reply}");
    let client = pool.get().await?;
    let recorded: String = client
        .query_one(
            "SELECT file_path FROM task_affected_files WHERE task_id = $1",
            &[&child],
        )
        .await?
        .get(0);
    assert_eq!(recorded, path);
    Ok(())
}

#[tokio::test]
async fn contended_checkout_leaves_prepare_intact_until_recovery_is_retried() -> Result<()> {
    let checkouts = Checkouts::new().await?;
    let fixture = &checkouts.fixture;
    let before = read_run(&fixture.pool, RUN).await?;
    let mut client = fixture.pool.get().await?;
    let writer = client.transaction().await?;
    writer
        .query_one(
            "SELECT id FROM worktrees WHERE id = $1 FOR UPDATE",
            &[&FIRST],
        )
        .await?;

    let error = tokio::time::timeout(Duration::from_secs(2), checkouts.recover())
        .await
        .context("recovery must release its run lock without waiting for the checkout writer")?
        .err()
        .context("a busy registered checkout must return a retryable refusal")?;
    assert!(error.is::<CheckoutBusy>());
    assert_eq!(
        error.to_string(),
        "prepared checkout registration is busy; retry expansion"
    );
    writer
        .query_one(
            "SELECT id FROM expansion_runs WHERE id = $1 FOR UPDATE NOWAIT",
            &[&RUN],
        )
        .await?;
    let retained = read_run(&fixture.pool, RUN).await?;
    assert_eq!(retained.status, ExpansionStatus::Running);
    assert_eq!(retained.checkpoints, before.checkpoints);
    assert_eq!(retained.compiled_spec, before.compiled_spec);
    assert_eq!(fs::read_to_string(fixture.plan_path())?, ORIGINAL);
    assert_eq!(
        fixture.registry_hash().await?,
        fixture.prepared.original_hash
    );
    writer.rollback().await?;

    assert!(matches!(checkouts.recover().await?, Recovery::Recovered(_)));
    assert_eq!(
        fs::read_to_string(fixture.plan_path())?,
        fixture.prepared.candidate
    );
    assert_eq!(
        fs::read_to_string(checkouts.second.path().join(PLAN_PATH))?,
        ORIGINAL
    );
    Ok(())
}

#[tokio::test]
async fn unregistered_worktree_cannot_recover_through_the_moved_session() -> Result<()> {
    let checkouts = Checkouts::new().await?;
    checkouts
        .fixture
        .pool
        .get()
        .await?
        .execute("DELETE FROM worktrees WHERE id = $1", &[&FIRST])
        .await?;
    checkouts.assert_refused().await?;
    assert_eq!(fs::read_to_string(checkouts.fixture.plan_path())?, ORIGINAL);
    Ok(())
}

#[tokio::test]
async fn worktree_with_same_id_and_new_root_cannot_recover() -> Result<()> {
    let checkouts = Checkouts::new().await?;
    let rebound = tempfile::tempdir()?;
    let root = rebound.path().canonicalize()?;
    fs::create_dir_all(root.join(".gobby/plans"))?;
    fs::write(
        root.join(".gobby/project.json"),
        json!({"id": PROJECT}).to_string(),
    )?;
    fs::write(root.join(PLAN_PATH), ORIGINAL)?;
    checkouts
        .fixture
        .pool
        .get()
        .await?
        .execute(
            "UPDATE worktrees SET worktree_path = $2 WHERE id = $1",
            &[&FIRST, &root.to_str().context("test path is UTF-8")?],
        )
        .await?;
    checkouts.assert_refused().await?;
    assert_eq!(fs::read_to_string(root.join(PLAN_PATH))?, ORIGINAL);
    Ok(())
}

#[tokio::test]
async fn worktree_of_a_foreign_project_cannot_recover() -> Result<()> {
    let checkouts = Checkouts::new().await?;
    let client = checkouts.fixture.pool.get().await?;
    client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1, 'Foreign')",
            &[&OTHER_PROJECT],
        )
        .await?;
    client
        .execute(
            "UPDATE worktrees SET project_id = $2 WHERE id = $1",
            &[&FIRST, &OTHER_PROJECT],
        )
        .await?;
    drop(client);
    checkouts.assert_refused().await?;
    assert_eq!(fs::read_to_string(checkouts.fixture.plan_path())?, ORIGINAL);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn link_at_the_registered_root_cannot_recover() -> Result<()> {
    let checkouts = Checkouts::new().await?;
    let replacement = tempfile::tempdir()?;
    let root = checkouts.fixture.root.path();
    let moved_root = replacement.path().join(Path::new("formerly-registered"));
    fs::rename(root, &moved_root)?;
    symlink(&moved_root, root)?;
    let refused = checkouts.assert_refused().await;
    fs::remove_file(root)?;
    refused?;
    assert_eq!(fs::read_to_string(moved_root.join(PLAN_PATH))?, ORIGINAL);
    Ok(())
}

#[tokio::test]
async fn prepared_checkout_without_a_binding_cannot_recover() -> Result<()> {
    let checkouts = Checkouts::new().await?;
    checkouts.fixture.pool.get().await?.execute(
        "UPDATE expansion_runs SET checkpoints_json = checkpoints_json #- '{compile_prepare,checkout}'
         WHERE id = $1",
        &[&RUN],
    ).await?;
    checkouts.assert_refused().await?;
    assert_eq!(fs::read_to_string(checkouts.fixture.plan_path())?, ORIGINAL);
    Ok(())
}

#[tokio::test]
async fn changed_primary_root_cannot_recover() -> Result<()> {
    let checkouts = Checkouts::new().await?;
    let primary = checkouts.primary.path().canonicalize()?;
    let rebound = checkouts.fixture.root.path().canonicalize()?;
    let client = checkouts.fixture.pool.get().await?;
    let binding = json!({
        "kind": "primary",
        "root_digest": format!("{:x}", Sha256::digest(primary.as_os_str().as_encoded_bytes())),
    });
    client.execute(
        "UPDATE expansion_runs SET checkpoints_json = jsonb_set(checkpoints_json, '{compile_prepare,checkout}', $2)
         WHERE id = $1",
        &[&RUN, &binding],
    ).await?;
    client
        .execute(
            "UPDATE project_checkouts SET root_path = $3 WHERE machine_id = $1 AND project_id = $2",
            &[
                &MACHINE,
                &PROJECT,
                &rebound.to_str().context("test path is UTF-8")?,
            ],
        )
        .await?;
    drop(client);
    checkouts.assert_refused().await?;
    assert_eq!(fs::read_to_string(rebound.join(PLAN_PATH))?, ORIGINAL);
    Ok(())
}

#[tokio::test]
async fn bound_worktree_on_another_machine_cannot_recover() -> Result<()> {
    let checkouts = Checkouts::new().await?;
    let client = checkouts.fixture.pool.get().await?;
    client
        .execute(
            "INSERT INTO machines (id, owner_user_id) VALUES ($1, $2)",
            &[&OTHER_MACHINE, &OWNER],
        )
        .await?;
    client
        .execute(
            "UPDATE worktrees SET machine_id = $2 WHERE id = $1",
            &[&FIRST, &OTHER_MACHINE],
        )
        .await?;
    drop(client);
    checkouts.assert_refused().await?;
    assert_eq!(fs::read_to_string(checkouts.fixture.plan_path())?, ORIGINAL);
    Ok(())
}

#[tokio::test]
async fn real_prepare_commits_the_checkout_binding_with_the_candidate() -> Result<()> {
    let checkouts = Checkouts::new().await?;
    let fixture = &checkouts.fixture;
    let pool = &fixture.pool;
    let root = fixture.root.path().canonicalize()?;
    let (run, source) = checkouts.unprepared_source().await?;
    let (_sender, cancelled) = watch::channel(false);
    let checks = CompileChecks {
        spec: fixture.prepared.compiled_spec.clone(),
        validation: fixture.prepared.compile_validation.clone(),
        qa: fixture.prepared.expansion_qa.clone(),
    };
    store_compile(
        pool,
        &run,
        pool.capture_fence(),
        &cancelled,
        Some(&source),
        &checks,
        Some(&fixture.prepared),
    )
    .await?;
    let committed = read_run(pool, RUN).await?;
    let checkpoints = committed.checkpoints.context("prepare must commit")?;
    assert_eq!(committed.status, ExpansionStatus::Running);
    assert_eq!(
        checkpoints["compile_prepare"]["candidate"],
        fixture.prepared.candidate
    );
    assert_eq!(
        checkpoints["compile_prepare"]["checkout"],
        json!({
            "kind": "worktree",
            "id": FIRST,
            "root_digest": format!("{:x}", Sha256::digest(root.as_os_str().as_encoded_bytes())),
        })
    );
    assert_eq!(fs::read_to_string(fixture.plan_path())?, ORIGINAL);
    Ok(())
}

#[tokio::test]
async fn cancellation_while_prepare_waits_for_checkout_keeps_the_run_unprepared() -> Result<()> {
    let checkouts = Checkouts::new().await?;
    let fixture = &checkouts.fixture;
    let pool = &fixture.pool;
    let (run, source) = checkouts.unprepared_source().await?;
    let checks = CompileChecks {
        spec: fixture.prepared.compiled_spec.clone(),
        validation: fixture.prepared.compile_validation.clone(),
        qa: fixture.prepared.expansion_qa.clone(),
    };
    let (_sender, cancelled) = watch::channel(false);
    let mut client = pool.get().await?;
    let writer = client.transaction().await?;
    writer
        .query_one(
            "SELECT id FROM worktrees WHERE id = $1 FOR UPDATE",
            &[&FIRST],
        )
        .await?;
    let holder: i32 = writer
        .query_one("SELECT pg_backend_pid()", &[])
        .await?
        .get(0);
    let observer = pool.get().await?;
    let cancel_when_waiting = async move {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let row = observer
                    .query_one(
                        "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE NOT granted
                         AND locktype IN ('transactionid', 'tuple')
                         AND $1 = ANY(pg_blocking_pids(pid)))",
                        &[&holder],
                    )
                    .await?;
                if row.get::<_, bool>(0) {
                    return Ok::<_, tokio_postgres::Error>(());
                }
            }
        })
        .await
        .context("prepare must wait outside the run lock")??;
        writer
            .query_one(
                "SELECT id FROM expansion_runs WHERE id = $1 FOR UPDATE NOWAIT",
                &[&RUN],
            )
            .await
            .context("the checkout wait must leave the run available for cancellation")?;
        writer
            .execute(
                "UPDATE expansion_runs SET status = 'cancelled' WHERE id = $1",
                &[&RUN],
            )
            .await?;
        writer.commit().await?;
        Ok::<_, anyhow::Error>(())
    };
    let (stored, cancellation) = tokio::join!(
        store_compile(
            pool,
            &run,
            pool.capture_fence(),
            &cancelled,
            Some(&source),
            &checks,
            Some(&fixture.prepared),
        ),
        cancel_when_waiting,
    );
    cancellation?;
    assert_eq!(stored?.status, ExpansionStatus::Cancelled);
    let stored = read_run(pool, RUN).await?;
    assert_eq!(stored.checkpoints, run.checkpoints);
    assert!(stored.compiled_spec.is_none());
    assert_eq!(fs::read_to_string(fixture.plan_path())?, ORIGINAL);
    assert_eq!(
        fixture.registry_hash().await?,
        fixture.prepared.original_hash
    );
    Ok(())
}
