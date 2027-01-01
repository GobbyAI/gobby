use std::fs;
#[cfg(unix)]
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use gobby_core::host_usage::file_identity;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings, TransactionError};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_core::write_fence::WriteFence;
use gobby_plans::document::decode_plan;
use gobby_plans::expansion::{ContractManifest, prepare_contract_manifest};
use gobby_plans::expansion_runs::{ExpansionStatus, cleanup_stale_runs};
use gobby_plans::guarded_files::{FileError, PlanFolder};
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::{Value, json};
use uuid::Uuid;

use super::super::checkout::CheckoutId;
use super::{PreparedCheckpoint, PreparedPlan, finish_prepared_plan};

mod checkout_tests;

const PROJECT: Uuid = Uuid::from_u128(0x79201);
const TASK: Uuid = Uuid::from_u128(0x79202);
const RUN: Uuid = Uuid::from_u128(0x79203);
const PLAN: Uuid = Uuid::from_u128(0x79204);
const OWNER: Uuid = Uuid::from_u128(0x79210);
const MACHINE: Uuid = Uuid::from_u128(0x79211);
const PLAN_ID: &str = "task-1-synthetic";
const PLAN_PATH: &str = ".gobby/plans/task-1-synthetic.md";
const TOKEN: &str = "fixture-compile";
const DELAY_COMPILE_UPDATE: &str =
    "CREATE FUNCTION delay_compiled_update() RETURNS trigger LANGUAGE plpgsql AS $$
     BEGIN PERFORM pg_advisory_xact_lock(27392); RETURN NEW; END $$;
     CREATE TRIGGER delay_compiled_update BEFORE UPDATE ON expansion_runs
     FOR EACH ROW WHEN (NEW.status = 'compiled')
     EXECUTE FUNCTION delay_compiled_update();";
const ORIGINAL: &str = "> **Plan ID:** task-1-synthetic\n\n\
    ## P1 Work\n`kind: framing`\n\n\
    ### 1.1 Write docs [category: docs]\n`kind: deliverable`\n\n\
    Target: `docs/example.md`\n\n**Acceptance:**\n\
    - 1.1.1 — Docs exist. file: `docs/example.md`\n";

struct Fixture {
    root: tempfile::TempDir,
    pool: Pool,
    prepared: PreparedPlan,
    checkpoint: Value,
    database: RunDatabase,
}

impl Fixture {
    async fn new(status: &str) -> Result<Self> {
        let url = database_url_for_tests()?;
        let hub = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
        let database = tokio::task::spawn_blocking(move || {
            let identity = schema_identity();
            start_migrated_run_database(
                &hub,
                identity.runner_protocol_version,
                &identity.root_hash,
                |url| {
                    let mut client = connect_readwrite_without_grant(url)?;
                    SchemaRunner::new(&mut client, "public")?.apply()?;
                    Ok(())
                },
            )
        })
        .await??;
        let root = tempfile::tempdir()?;
        fs::create_dir_all(root.path().join(".gobby/plans"))?;
        fs::write(
            root.path().join(".gobby/project.json"),
            json!({"id": PROJECT}).to_string(),
        )?;
        fs::write(root.path().join(PLAN_PATH), ORIGINAL)?;
        let ContractManifest::Synthesized(candidate) =
            prepare_contract_manifest(Path::new(PLAN_PATH), ORIGINAL.as_bytes(), None)
                .map_err(anyhow::Error::msg)?
        else {
            anyhow::bail!("manifest fixture needs synthesized bytes");
        };
        let prepared = PreparedPlan {
            registry_id: PLAN,
            plan_path: PLAN_PATH.into(),
            original_hash: decode_plan(ORIGINAL.as_bytes())?.source_hash,
            candidate: String::from_utf8(candidate)?,
            compiled_spec: json!({
                "phases": [{"id": "P1"}],
                "tasks": [{"id": "1.1", "title": "Write docs"}],
            }),
            compile_validation: json!({"valid": true, "errors": []}),
            expansion_qa: json!({"check_0": {"passed": true}}),
        };
        let pool = Pool::build(
            database.url(),
            PoolSettings {
                max_size: 4,
                application_name: "gobby-gdaemon-compile-publication-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?;
        let client = pool.get().await?;
        client
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1, 'Fixture')",
                &[&PROJECT],
            )
            .await?;
        client
            .execute(
                "INSERT INTO users (id, email, name, password_hash)
             VALUES ($1, 'fixture@example.test', 'Fixture', 'x')",
                &[&OWNER],
            )
            .await?;
        client
            .execute(
                "INSERT INTO machines (id, owner_user_id) VALUES ($1, $2)",
                &[&MACHINE, &OWNER],
            )
            .await?;
        let registered = root.path().canonicalize()?;
        client.execute(
            "INSERT INTO project_checkouts (machine_id, project_id, root_path) VALUES ($1, $2, $3)",
            &[&MACHINE, &PROJECT, &registered.to_str().context("test path is UTF-8")?],
        ).await?;
        let folder = PlanFolder::open(registered.clone(), &PROJECT.to_string())?;
        let checkpoint = serde_json::to_value(PreparedCheckpoint {
            plan: &prepared,
            checkout: super::CheckoutPin::capture(CheckoutId::Primary, &folder, &registered)?,
        })?;
        drop(folder);
        client
            .execute(
                "INSERT INTO tasks (id, project_id, title, seq_num) VALUES ($1, $2, 'Docs', 1)",
                &[&TASK, &PROJECT],
            )
            .await?;
        client.execute(
            "INSERT INTO plans (id, project_id, plan_id, plan_path, plan_hash, plan_kind, state, root_task_ref)
             VALUES ($1, $2, $3, $4, $5, 'implementation', 'active', '1')",
            &[&PLAN, &PROJECT, &PLAN_ID, &PLAN_PATH, &prepared.original_hash],
        ).await?;
        client.execute(
            "INSERT INTO expansion_runs (id, parent_task_id, project_id, status, input_source, plan_file, checkpoints_json)
             VALUES ($1, $2, $3, $4, 'plan', $5, $6)",
            &[&RUN, &TASK, &PROJECT, &status, &PLAN_PATH, &json!({"compile_prepare": checkpoint})],
        ).await?;
        client.execute(
            "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
             VALUES ($1, 1, 'fixture')",
            &[&TOKEN],
        ).await?;
        drop(client);
        Ok(Self {
            root,
            pool: pool.with_fence(WriteFence::new(TOKEN, 1)),
            prepared,
            checkpoint,
            database,
        })
    }

    fn plan_path(&self) -> std::path::PathBuf {
        self.root.path().join(PLAN_PATH)
    }

    fn plan_identity(&self) -> Result<(u64, u64)> {
        file_identity(&self.plan_path()).context("read published plan file identity")
    }

    async fn registry_hash(&self) -> Result<String> {
        let row = self
            .pool
            .get()
            .await?
            .query_one("SELECT plan_hash FROM plans WHERE id = $1", &[&PLAN])
            .await?;
        Ok(row.try_get(0)?)
    }

    /// The run's log lines without their timestamps.
    async fn logs(&self) -> Result<Vec<Value>> {
        let row = self
            .pool
            .get()
            .await?
            .query_one(
                "SELECT COALESCE(logs_json, '[]'::jsonb) FROM expansion_runs WHERE id = $1",
                &[&RUN],
            )
            .await?;
        let logs: Value = row.try_get(0)?;
        Ok(logs
            .as_array()
            .context("run logs must be a list")?
            .iter()
            .map(|log| json!([log["level"], log["message"], log["extra"]]))
            .collect())
    }

    fn synthesized_line(&self) -> Result<Value> {
        let plan_file = self.root.path().canonicalize()?.join(PLAN_PATH);
        Ok(json!([
            "info",
            "Synthesized missing Plan-Coverage Contract manifest",
            {"plan_file": plan_file, "outcome": "fresh"},
        ]))
    }

    fn published_lines(&self) -> Result<Vec<Value>> {
        let plan_file = self.root.path().canonicalize()?.join(PLAN_PATH);
        Ok(vec![
            self.synthesized_line()?,
            json!([
                "info",
                "Detected Plan-Coverage Contract plan; compiling deterministically",
                {"plan_file": plan_file},
            ]),
            json!(["info", "Expansion compile completed", {"task_count": 1, "phase_count": 1}]),
        ])
    }

    async fn ddl(&self, statements: &'static str) -> Result<()> {
        let url = self.database.url().to_owned();
        tokio::task::spawn_blocking(move || {
            connect_readwrite_without_grant(&url)?.batch_execute(statements)?;
            Ok::<_, anyhow::Error>(())
        })
        .await?
    }

    async fn finish(&self) -> Result<(ExpansionStatus, Option<Value>)> {
        self.finish_run(RUN).await
    }

    async fn finish_run(&self, run_id: Uuid) -> Result<(ExpansionStatus, Option<Value>)> {
        let folder = PlanFolder::open(self.root.path().to_path_buf(), &PROJECT.to_string())?;
        let run = finish_prepared_plan(
            &self.pool,
            MACHINE,
            self.pool.capture_fence(),
            folder,
            run_id,
        )
        .await?;
        Ok((run.status, run.compiled_spec))
    }

    async fn wait_for_candidate(&self) -> Result<()> {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if tokio::fs::read_to_string(self.plan_path()).await? == self.prepared.candidate {
                    return Ok::<_, std::io::Error>(());
                }
            }
        })
        .await
        .context("publication did not reach the guarded rename")??;
        Ok(())
    }
}

#[tokio::test]
async fn competing_prepare_cannot_overwrite_a_prior_publication() -> Result<()> {
    let fixture = Fixture::new("running").await?;
    let competing_run = Uuid::from_u128(0x79205);
    let mut competing = fixture.checkpoint.clone();
    let competing_bytes = fixture
        .prepared
        .candidate
        .replace("Write docs", "Edit docs");
    competing["candidate"] = json!(competing_bytes);
    assert_ne!(competing["candidate"], fixture.prepared.candidate);
    let client = fixture.pool.get().await?;
    client
        .execute(
            "INSERT INTO expansion_runs (id, parent_task_id, project_id, status, input_source, plan_file, checkpoints_json)
             VALUES ($1, $2, $3, 'running', 'plan', $4, $5)",
            &[&competing_run, &TASK, &PROJECT, &PLAN_PATH, &json!({"compile_prepare": competing})],
        )
        .await?;
    assert_eq!(fixture.finish().await?.0, ExpansionStatus::Compiled);
    let accepted_hash = fixture.registry_hash().await?;
    let identity = fixture.plan_identity()?;

    assert!(fixture.finish_run(competing_run).await.is_err());
    assert_eq!(
        fs::read_to_string(fixture.plan_path())?,
        fixture.prepared.candidate
    );
    assert_eq!(fixture.plan_identity()?, identity);
    assert_eq!(fixture.registry_hash().await?, accepted_hash);
    Ok(())
}

#[tokio::test]
async fn superseded_epoch_refuses_without_writing_plan_or_registry() -> Result<()> {
    let fixture = Fixture::new("running").await?;
    let client = fixture.pool.get().await?;
    assert_eq!(
        client
            .execute(
                "UPDATE deployment_runtime SET fencing_epoch = 2 WHERE deployment_token = $1",
                &[&TOKEN],
            )
            .await?,
        1
    );

    let error = fixture
        .finish()
        .await
        .expect_err("the old epoch must refuse");
    assert!(matches!(
        error.downcast_ref::<TransactionError>(),
        Some(TransactionError::Stale(_))
    ));
    assert_eq!(fs::read_to_string(fixture.plan_path())?, ORIGINAL);
    assert_eq!(
        fixture.registry_hash().await?,
        fixture.prepared.original_hash
    );
    Ok(())
}

#[tokio::test]
async fn prepared_running_run_publishes_and_replays_without_rewriting() -> Result<()> {
    let fixture = Fixture::new("running").await?;
    let (status, spec) = fixture.finish().await?;
    assert_eq!(status, ExpansionStatus::Compiled);
    assert_eq!(spec.as_ref(), Some(&fixture.prepared.compiled_spec));
    assert_eq!(
        fs::read_to_string(fixture.plan_path())?,
        fixture.prepared.candidate
    );
    assert_eq!(
        fixture.registry_hash().await?,
        decode_plan(fixture.prepared.candidate.as_bytes())?.source_hash
    );
    assert_eq!(fixture.logs().await?, fixture.published_lines()?);
    let identity = fixture.plan_identity()?;
    assert_eq!(fixture.finish().await?, (status, spec));
    assert_eq!(fixture.plan_identity()?, identity);
    assert_eq!(fixture.logs().await?, fixture.published_lines()?);
    Ok(())
}

#[tokio::test]
async fn ended_run_reconciles_a_file_written_before_lost_commit() -> Result<()> {
    for (name, status) in [
        ("cancelled", ExpansionStatus::Cancelled),
        ("failed", ExpansionStatus::Failed),
    ] {
        let fixture = Fixture::new(name).await?;
        fs::write(fixture.plan_path(), &fixture.prepared.candidate)?;
        for _ in 0..2 {
            assert_eq!(fixture.finish().await?, (status, None));
            assert_eq!(
                fs::read_to_string(fixture.plan_path())?,
                fixture.prepared.candidate
            );
            assert_eq!(
                fixture.registry_hash().await?,
                decode_plan(fixture.prepared.candidate.as_bytes())?.source_hash
            );
            // The file was written, but the run never compiled.
            assert_eq!(fixture.logs().await?, [fixture.synthesized_line()?]);
        }
    }
    Ok(())
}

#[tokio::test]
async fn rejected_commit_recovers_published_bytes_without_renaming_again() -> Result<()> {
    let fixture = Fixture::new("running").await?;
    fixture
        .ddl(
            "CREATE FUNCTION reject_compiled() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN RAISE EXCEPTION 'fixture rejected the compiled commit'; END $$;
             CREATE CONSTRAINT TRIGGER reject_compiled AFTER UPDATE ON expansion_runs
             DEFERRABLE INITIALLY DEFERRED FOR EACH ROW WHEN (NEW.status = 'compiled')
             EXECUTE FUNCTION reject_compiled();",
        )
        .await?;
    assert!(fixture.finish().await.is_err());
    assert_eq!(
        fixture.registry_hash().await?,
        fixture.prepared.original_hash
    );
    assert_eq!(
        fs::read_to_string(fixture.plan_path())?,
        fixture.prepared.candidate
    );
    assert!(fixture.logs().await?.is_empty());
    let identity = fixture.plan_identity()?;
    fixture
        .ddl("DROP TRIGGER reject_compiled ON expansion_runs")
        .await?;
    assert_eq!(fixture.finish().await?.0, ExpansionStatus::Compiled);
    assert_eq!(fixture.plan_identity()?, identity);
    assert_eq!(fixture.logs().await?, fixture.published_lines()?);
    Ok(())
}

#[tokio::test]
async fn aborted_finalize_recovers_a_rename_without_doing_it_again() -> Result<()> {
    let fixture = std::sync::Arc::new(Fixture::new("running").await?);
    fixture.ddl(DELAY_COMPILE_UPDATE).await?;
    let mut client = fixture.pool.get().await?;
    let lock = client.transaction().await?;
    lock.batch_execute("SELECT pg_advisory_xact_lock(27392)")
        .await?;
    let publishing = {
        let fixture = fixture.clone();
        tokio::spawn(async move { fixture.finish().await })
    };
    let renamed = fixture.wait_for_candidate().await;
    publishing.abort();
    let aborted = publishing.await;
    lock.rollback().await?;
    renamed?;
    assert!(aborted.is_err_and(|error| error.is_cancelled()));

    let row = client
        .query_one(
            "SELECT status, checkpoints_json, compiled_spec_json FROM expansion_runs WHERE id = $1",
            &[&RUN],
        )
        .await?;
    assert_eq!(row.get::<_, &str>(0), "running");
    assert!(row.get::<_, Value>(1).get("compile_prepare").is_some());
    assert_eq!(row.get::<_, Option<Value>>(2), None);
    assert_eq!(
        fixture.registry_hash().await?,
        fixture.prepared.original_hash
    );
    assert!(fixture.logs().await?.is_empty());
    let identity = fixture.plan_identity()?;
    assert_eq!(fixture.finish().await?.0, ExpansionStatus::Compiled);
    assert_eq!(fixture.plan_identity()?, identity);
    assert_eq!(fixture.logs().await?, fixture.published_lines()?);
    Ok(())
}

#[tokio::test]
async fn fence_lost_after_rename_leaves_recovery_to_the_successor() -> Result<()> {
    let fixture = Fixture::new("running").await?;
    fixture.ddl(DELAY_COMPILE_UPDATE).await?;
    let mut client = fixture.pool.get().await?;
    let lock = client.transaction().await?;
    lock.batch_execute("SELECT pg_advisory_xact_lock(27392)")
        .await?;
    let revoke = async {
        let renamed = fixture.wait_for_candidate().await;
        fixture.pool.revoke_fence();
        lock.rollback().await?;
        renamed
    };
    let (published, revoked) = tokio::join!(fixture.finish(), revoke);
    revoked?;
    let error = published.expect_err("a revoked capture must not record its publication");
    assert!(matches!(
        error.downcast_ref::<TransactionError>(),
        Some(TransactionError::Stale(_))
    ));
    let row = client
        .query_one(
            "SELECT status, checkpoints_json, compiled_spec_json FROM expansion_runs WHERE id = $1",
            &[&RUN],
        )
        .await?;
    assert_eq!(row.get::<_, &str>(0), "running");
    assert!(row.get::<_, Value>(1).get("compile_prepare").is_some());
    assert_eq!(row.get::<_, Option<Value>>(2), None);
    assert_eq!(
        fixture.registry_hash().await?,
        fixture.prepared.original_hash
    );
    client
        .execute(
            "UPDATE deployment_runtime SET fencing_epoch = 2 WHERE deployment_token = $1",
            &[&TOKEN],
        )
        .await?;
    fixture.pool.rebind_fence(WriteFence::new(TOKEN, 2));
    assert!(fixture.logs().await?.is_empty());
    let identity = fixture.plan_identity()?;
    assert_eq!(fixture.finish().await?.0, ExpansionStatus::Compiled);
    assert_eq!(fixture.plan_identity()?, identity);
    assert_eq!(fixture.logs().await?, fixture.published_lines()?);
    Ok(())
}

#[tokio::test]
async fn checkpoint_cannot_redirect_the_run_to_another_file_or_registry_row() -> Result<()> {
    let fixture = Fixture::new("running").await?;
    let other_path = ".gobby/plans/other.md";
    let other_file = fixture.root.path().join(other_path);
    fs::write(&other_file, ORIGINAL)?;
    let client = fixture.pool.get().await?;
    let other_id = Uuid::from_u128(0x79206);
    client
        .execute(
            "INSERT INTO plans (id, project_id, plan_id, plan_path, plan_hash, plan_kind, state, root_task_ref)
             VALUES ($1, $2, 'task-2-other', $3, $4, 'implementation', 'active', '2')",
            &[&other_id, &PROJECT, &other_path, &fixture.prepared.original_hash],
        )
        .await?;
    for (key, replacement, expected_reason) in [
        (
            "plan_path",
            json!(other_path),
            "compile preparation does not match run plan identity",
        ),
        (
            "registry_id",
            json!(other_id),
            "compile preparation does not match plan registration identity",
        ),
    ] {
        let mut checkpoint = fixture.checkpoint.clone();
        checkpoint[key] = replacement;
        client
            .execute(
                "UPDATE expansion_runs SET checkpoints_json = $1 WHERE id = $2",
                &[&json!({"compile_prepare": checkpoint}), &RUN],
            )
            .await?;
        let error = fixture
            .finish()
            .await
            .expect_err("prepare identity differs");
        assert_eq!(error.to_string(), expected_reason);
        assert_eq!(fs::read_to_string(fixture.plan_path())?, ORIGINAL);
        assert_eq!(fs::read_to_string(&other_file)?, ORIGINAL);
        assert_eq!(
            fixture.registry_hash().await?,
            fixture.prepared.original_hash
        );
    }
    Ok(())
}

#[tokio::test]
async fn prepared_run_refuses_a_guarded_checkout_for_another_project() -> Result<()> {
    let fixture = Fixture::new("running").await?;
    let foreign = tempfile::tempdir()?;
    let foreign_project = Uuid::from_u128(0x79207);
    let foreign_plan = foreign.path().join(PLAN_PATH);
    fs::create_dir_all(foreign.path().join(".gobby/plans"))?;
    fs::write(
        foreign.path().join(".gobby/project.json"),
        json!({"id": foreign_project}).to_string(),
    )?;
    fs::write(&foreign_plan, ORIGINAL)?;
    let folder = PlanFolder::open(foreign.path().to_path_buf(), &foreign_project.to_string())?;
    let error = finish_prepared_plan(
        &fixture.pool,
        MACHINE,
        fixture.pool.capture_fence(),
        folder,
        RUN,
    )
    .await
    .err()
    .context("foreign checkout must refuse")?;
    assert!(matches!(
        error.downcast_ref::<FileError>(),
        Some(FileError::WrongProject)
    ));
    assert_eq!(fs::read_to_string(foreign_plan)?, ORIGINAL);
    assert_eq!(fs::read_to_string(fixture.plan_path())?, ORIGINAL);
    assert_eq!(
        fixture.registry_hash().await?,
        fixture.prepared.original_hash
    );
    Ok(())
}

#[tokio::test]
async fn stale_cleanup_leaves_prepared_run_while_publisher_holds_the_row() -> Result<()> {
    let fixture = Fixture::new("running").await?;
    fixture.ddl(DELAY_COMPILE_UPDATE).await?;
    let mut client = fixture.pool.get().await?;
    client
        .execute(
            "UPDATE expansion_runs SET updated_at = now() - INTERVAL '5 minutes' WHERE id = $1",
            &[&RUN],
        )
        .await?;
    let lock = client.transaction().await?;
    lock.batch_execute("SELECT pg_advisory_xact_lock(27392)")
        .await?;
    let advisory_holder: i32 = lock.query_one("SELECT pg_backend_pid()", &[]).await?.get(0);
    let observer = fixture.pool.get().await?;
    let read_run = async || -> Result<(String, Option<Value>)> {
        let row = observer
            .query_one(
                "SELECT status, checkpoints_json -> 'compile_prepare' FROM expansion_runs WHERE id = $1",
                &[&RUN],
            )
            .await?;
        Ok((row.get(0), row.get(1)))
    };
    let original = read_run().await?;
    assert_eq!(original.0, "running");
    assert!(original.1.is_some());

    let cleanup_while_blocked = async {
        let checked = tokio::time::timeout(Duration::from_secs(2), async {
            fixture.wait_for_candidate().await?;
            loop {
                let row = observer
                    .query_one(
                        "SELECT EXISTS (
                           SELECT 1 FROM pg_locks AS publisher
                           WHERE NOT publisher.granted
                             AND publisher.locktype = 'advisory'
                             AND $1 = ANY(pg_blocking_pids(publisher.pid)))",
                        &[&advisory_holder],
                    )
                    .await?;
                if row.get::<_, bool>(0) {
                    break;
                }
            }
            let cleaned = cleanup_stale_runs(&fixture.pool, 1, Some(TASK)).await?;
            anyhow::ensure!(cleaned.is_empty(), "cleanup returned the prepared run");
            anyhow::ensure!(
                read_run().await? == original,
                "cleanup changed the prepared run"
            );
            Ok::<_, anyhow::Error>(())
        })
        .await;
        lock.rollback().await?;
        checked.context("publisher lock, cleanup, or prepared run read did not finish in time")?
    };
    let (published, checked) = tokio::join!(fixture.finish(), cleanup_while_blocked);
    checked?;
    let published = published.context("publisher failed while cleanup was running")?;
    assert_eq!(published.0, ExpansionStatus::Compiled);
    Ok(())
}

#[tokio::test]
async fn revoked_capture_refuses_without_writing_plan_or_registry() -> Result<()> {
    let fixture = Fixture::new("running").await?;
    let folder = PlanFolder::open(fixture.root.path().to_path_buf(), &PROJECT.to_string())?;
    let capture = fixture.pool.capture_fence();
    fixture.pool.revoke_fence();
    let error = finish_prepared_plan(&fixture.pool, MACHINE, capture, folder, RUN)
        .await
        .err()
        .context("the revoked capture must refuse")?;
    assert!(matches!(
        error.downcast_ref::<TransactionError>(),
        Some(TransactionError::Stale(_))
    ));
    assert_eq!(fs::read_to_string(fixture.plan_path())?, ORIGINAL);
    assert_eq!(
        fixture.registry_hash().await?,
        fixture.prepared.original_hash
    );
    Ok(())
}

#[tokio::test]
async fn pending_metadata_and_symlink_refuse_before_publication() -> Result<()> {
    let fixture = Fixture::new("running").await?;
    let journal = fixture.root.path().join(".gobby/.project-update-recovery");
    fs::create_dir(&journal)?;
    #[cfg(unix)]
    fs::set_permissions(&journal, fs::Permissions::from_mode(0o700))?;
    let pending = journal.join("fixture.pending");
    fs::write(&pending, b"pending")?;
    let error = fixture
        .finish()
        .await
        .expect_err("pending metadata must refuse");
    assert!(matches!(
        error.downcast_ref::<FileError>(),
        Some(FileError::Metadata(_))
    ));
    assert_eq!(fs::read_to_string(fixture.plan_path())?, ORIGINAL);
    assert_eq!(
        fixture.registry_hash().await?,
        fixture.prepared.original_hash
    );

    #[cfg(unix)]
    {
        fs::remove_file(&pending)?;
        let external = tempfile::tempdir()?;
        let external_plan = external.path().join("synthetic.md");
        fs::rename(fixture.plan_path(), &external_plan)?;
        symlink(&external_plan, fixture.plan_path())?;
        let error = fixture.finish().await.expect_err("a symlink must refuse");
        assert!(matches!(
            error.downcast_ref::<FileError>(),
            Some(FileError::Symlink)
        ));
        assert!(fs::symlink_metadata(fixture.plan_path())?.is_symlink());
        assert_eq!(fs::read_to_string(external_plan)?, ORIGINAL);
        assert_eq!(
            fixture.registry_hash().await?,
            fixture.prepared.original_hash
        );
    }
    Ok(())
}

#[tokio::test]
async fn cancelled_run_cannot_publish_and_running_run_cannot_replace_third_bytes() -> Result<()> {
    let cancelled = Fixture::new("cancelled").await?;
    for _ in 0..2 {
        assert_eq!(
            cancelled.finish().await?,
            (ExpansionStatus::Cancelled, None)
        );
        assert_eq!(fs::read_to_string(cancelled.plan_path())?, ORIGINAL);
        assert_eq!(
            cancelled.registry_hash().await?,
            cancelled.prepared.original_hash
        );
        assert!(cancelled.logs().await?.is_empty());
    }
    let running = Fixture::new("running").await?;
    fs::write(running.plan_path(), "concurrent edit")?;
    for _ in 0..2 {
        let error = running
            .finish()
            .await
            .err()
            .context("third bytes must be refused")?;
        assert!(error.to_string().contains("changed"));
        assert_eq!(fs::read_to_string(running.plan_path())?, "concurrent edit");
        assert_eq!(
            running.registry_hash().await?,
            running.prepared.original_hash
        );
        assert!(running.logs().await?.is_empty());
    }
    Ok(())
}
