//! Native expansion output: `apply_run` and `reset_expansion_output`
//! (`tasks/expansion/_apply.py`, `_reconcile.py`, `_deferrals.py`, `_reset.py`).
//!
//! Apply has no recorded corpus, since no tool calls it alone. Each row names the Python test or
//! source line it takes its expectation from; paths are under `tests/tasks/` unless they start
//! with `_`, which means `src/gobby/tasks/expansion/`.
#[path = "expansion_output/apply.rs"]
mod apply;
#[path = "expansion_output/reexpand.rs"]
mod reexpand;
#[path = "expansion_output/reset.rs"]
mod reset;
mod support;

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::pin::pin;
use std::time::Duration;

use anyhow::{Context as _, Result, bail, ensure};
use gobby_core::postgres_pool::{Pool, PoolSettings, TransactionError};
use gobby_core::write_fence::WriteFence;
use gobby_plans::expansion_runs::ExpansionRun;
use gobby_tasks::expansion::{ResetOutput, apply_run, reset_expansion_output};
use gobby_tasks::write::WriteError;
use serde_json::{Value, json};
use support::{FOREIGN_PROJECT, PROJECT, with_database_url};
use tokio_postgres::types::ToSql;
use tokio_postgres::{Client, NoTls};
use uuid::Uuid;

const TOKEN: &str = "expansion-output-test";
const APP: &str = "gobby-gdaemon-expansion-output-test";
const MACHINE: &str = "70000000-0000-0000-0000-000000000001";
const SESSION: Uuid = Uuid::from_u128(0x7000_0000_0000_0000_0000_0000_0000_0002);
const COMMIT: &str = "51151d39d1f7d0a882e08eec2a936052f03f901d";
const DEPENDENCY_LOCK: &str = "task_dependency_mutation";
const EXISTING_OUTPUT: &str = "Expansion output already exists for this task. \
                               Reset expansion output before applying a new run.";

struct Fx {
    client: Client,
    url: String,
    pool: Pool,
    checkout: CheckoutFixture,
}

struct CheckoutFixture(PathBuf);

impl CheckoutFixture {
    fn new() -> Result<Self> {
        let path = std::env::temp_dir().join(format!("gobby-expansion-output-{}", Uuid::new_v4()));
        std::fs::create_dir(&path)?;
        Ok(Self(path))
    }
}

impl Drop for CheckoutFixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn database(test: impl AsyncFnOnce(Fx) -> Result<()>) -> Result<()> {
    gobby_test_support::hub_guard::database_url_for_tests()
        .context("isolated DATABASE_URL required")?;
    with_database_url(async move |client, url| {
        client
            .batch_execute(&format!(
                "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
                 VALUES ('{TOKEN}', 1, 'fixture');
                 WITH owner AS (
                    INSERT INTO users (id, email, name, password_hash)
                    VALUES (gen_random_uuid(), 'expansion@example.invalid', 'expansion', 'unused')
                    RETURNING id
                 )
                 INSERT INTO machines (id, owner_user_id) SELECT '{MACHINE}', id FROM owner;
                 INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num)
                 VALUES ('{SESSION}', 'expansion', '{MACHINE}', 'claude', '{PROJECT}', 1);"
            ))
            .await?;
        let settings = PoolSettings {
            max_size: 4,
            application_name: APP.into(),
            acquire_timeout: Duration::from_secs(5),
        };
        let pool = Pool::build(&url, settings)?.with_fence(WriteFence::new(TOKEN, 1));
        let checkout = CheckoutFixture::new()?;
        let root = checkout.0.join("repo");
        std::fs::create_dir(&root)?;
        let root = root.canonicalize()?;
        let root = root.to_str().context("fixture checkout path")?;
        client
            .execute(
                "INSERT INTO project_checkouts (machine_id, project_id, root_path)
                 VALUES ($1::text::uuid, $2::text::uuid, $3)",
                &[&MACHINE, &PROJECT, &root],
            )
            .await?;
        test(Fx {
            client,
            url,
            pool,
            checkout,
        })
        .await
    })
}

impl Fx {
    async fn connect(&self) -> Result<Client> {
        let (client, connection) = tokio_postgres::connect(&self.url, NoTls).await?;
        tokio::spawn(connection);
        Ok(client)
    }

    async fn exec(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) -> Result<u64> {
        Ok(self.client.execute(sql, params).await?)
    }

    /// A task written past the store, and its `#N` reference.
    async fn task_in(
        &self,
        project: &str,
        title: &str,
        parent: Option<Uuid>,
        kind: &str,
    ) -> Result<(Uuid, String)> {
        let id = Uuid::from_u128(rand_id(&self.client).await?);
        let row = self
            .client
            .query_one(
                "INSERT INTO tasks (id, project_id, parent_task_id, title, task_type,
                                    validation_criteria, seq_num, path_cache)
                 SELECT $1, $2::text::uuid, $3, $4, $5, 'Completion is observable.', n, n::text
                   FROM (SELECT COALESCE(MAX(seq_num), 0) + 1 AS n FROM tasks
                          WHERE project_id = $2::text::uuid) next
                 RETURNING seq_num",
                &[&id, &project, &parent, &title, &kind],
            )
            .await?;
        Ok((id, format!("#{}", row.get::<_, i32>(0))))
    }

    async fn epic(&self, title: &str, parent: Option<Uuid>) -> Result<(Uuid, String)> {
        self.task_in(PROJECT, title, parent, "epic").await
    }

    /// The epic an expansion applies to.
    async fn parent(&self) -> Result<Uuid> {
        Ok(self.epic("Expansion parent", None).await?.0)
    }

    /// A compiled run of `parent`, one second newer than any earlier one.
    async fn run(&self, parent: Uuid, spec: &Value) -> Result<Uuid> {
        self.run_from(parent, spec, None).await
    }

    async fn run_from(&self, parent: Uuid, spec: &Value, plan: Option<&str>) -> Result<Uuid> {
        let id = Uuid::from_u128(rand_id(&self.client).await?);
        self.exec(
            "INSERT INTO expansion_runs (id, parent_task_id, project_id, status, input_source,
                                         plan_file, compiled_spec_json, triggering_session_id,
                                         created_at)
             SELECT $1, $2, $3::text::uuid, 'compiled', 'plan', $4, $5,
                    $6, TIMESTAMPTZ '2026-01-01 00:00:00+00' + COUNT(*) * INTERVAL '1 second'
               FROM expansion_runs",
            &[&id, &parent, &PROJECT, &plan, spec, &SESSION],
        )
        .await?;
        Ok(id)
    }

    async fn apply(&self, run: Uuid) -> Result<ExpansionRun, WriteError> {
        apply_run(&self.pool, run, Some(SESSION)).await
    }

    /// Applies `spec` as a new run of `parent`.
    async fn expand(&self, parent: Uuid, spec: &Value) -> Result<ExpansionRun> {
        Ok(self.apply(self.run(parent, spec).await?).await?)
    }

    async fn reset(&self, parent: Uuid, run: Option<Uuid>) -> Result<ResetOutput, WriteError> {
        reset_expansion_output(&self.pool, parent, run).await
    }

    async fn row(&self, task: Uuid) -> Result<Value> {
        let row = self
            .client
            .query_opt("SELECT to_jsonb(t) FROM tasks t WHERE id = $1", &[&task])
            .await?;
        Ok(row.context("task is gone")?.get(0))
    }

    async fn blockers(&self, task: Uuid) -> Result<BTreeSet<Uuid>> {
        let rows = self
            .client
            .query(
                "SELECT depends_on FROM task_dependencies
                  WHERE task_id = $1 AND dep_type = 'blocks'",
                &[&task],
            )
            .await?;
        Ok(rows.iter().map(|row| row.get(0)).collect())
    }

    /// Titles of the children in the order they were numbered.
    async fn children(&self, parent: Uuid) -> Result<Vec<String>> {
        let rows = self
            .client
            .query(
                "SELECT title FROM tasks WHERE parent_task_id = $1 ORDER BY seq_num",
                &[&parent],
            )
            .await?;
        Ok(rows.iter().map(|row| row.get(0)).collect())
    }

    async fn artifact(&self, task: Uuid, column: &str) -> Result<Value> {
        let row = self
            .client
            .query_opt(
                "SELECT COALESCE(to_jsonb(a) -> $2::text, 'null') FROM task_artifacts a
                  WHERE task_id = $1",
                &[&task, &column],
            )
            .await?;
        Ok(row.map_or(Value::Null, |row| row.get(0)))
    }

    async fn files(&self, task: Uuid) -> Result<Vec<(String, String)>> {
        let rows = self
            .client
            .query(
                "SELECT file_path, annotation_source FROM task_affected_files
                  WHERE task_id = $1 ORDER BY file_path",
                &[&task],
            )
            .await?;
        Ok(rows.iter().map(|row| (row.get(0), row.get(1))).collect())
    }

    async fn close(&self, task: Uuid, reason: &str) -> Result<()> {
        self.exec(
            "UPDATE tasks SET closed_at = now(), closed_reason = $2 WHERE id = $1",
            &[&task, &reason],
        )
        .await?;
        Ok(())
    }

    /// Everything apply and reset may write, for rows that expect no change at all.
    async fn snapshot(&self) -> Result<Value> {
        let row = self
            .client
            .query_one(
                "SELECT jsonb_build_object(
                    'tasks', (SELECT jsonb_agg(to_jsonb(t) ORDER BY t.id) FROM tasks t),
                    'edges', (SELECT jsonb_agg(to_jsonb(d) ORDER BY d.id) FROM task_dependencies d),
                    'files', (SELECT jsonb_agg(to_jsonb(f) ORDER BY f.id) FROM task_affected_files f),
                    'artifacts', (SELECT jsonb_agg(to_jsonb(a) ORDER BY a.task_id)
                                    FROM task_artifacts a),
                    'runs', (SELECT jsonb_agg(to_jsonb(r) ORDER BY r.id) FROM expansion_runs r))",
                &[],
            )
            .await?;
        Ok(row.get(0))
    }

    /// Returns once `count` of the pool's backends wait on a heavyweight lock.
    async fn until_waiting(&self, count: i64) -> Result<()> {
        poll(async || {
            let row = self
                .client
                .query_one(
                    "SELECT count(*) FROM pg_stat_activity
                      WHERE datname = current_database() AND application_name = $1
                        AND wait_event_type = 'Lock'",
                    &[&APP],
                )
                .await?;
            Ok(row.get::<_, i64>(0) == count)
        })
        .await
    }
}

async fn poll(ready: impl AsyncFn() -> Result<bool>) -> Result<()> {
    for _ in 0..500 {
        if ready().await? {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    bail!("the expected lock wait did not appear")
}

async fn rand_id(client: &Client) -> Result<u128> {
    let row = client.query_one("SELECT gen_random_uuid()", &[]).await?;
    Ok(row.get::<_, Uuid>(0).as_u128())
}

/// Runs `act` while `work` waits on a lock, then lets `work` end. Work that ends without waiting
/// fails the row.
async fn while_waiting<T>(
    fx: &Fx,
    count: i64,
    work: impl Future<Output = T>,
    act: impl AsyncFnOnce() -> Result<()>,
) -> Result<T> {
    let mut work = pin!(work);
    tokio::select! {
        biased;
        _ = work.as_mut() => bail!("the work ended before it waited on a lock"),
        waiting = fx.until_waiting(count) => waiting?,
    }
    act().await?;
    Ok(tokio::time::timeout(Duration::from_secs(10), work).await?)
}

async fn hold_advisory(holder: &Client, key: &str) -> Result<()> {
    holder.batch_execute("BEGIN").await?;
    holder
        .execute("SELECT pg_advisory_xact_lock(hashtext($1))", &[&key])
        .await?;
    Ok(())
}

async fn hold_task(holder: &Client, task: Uuid) -> Result<()> {
    holder.batch_execute("BEGIN").await?;
    lock_task(holder, task).await
}

async fn lock_task(holder: &Client, task: Uuid) -> Result<()> {
    let locked = holder
        .execute("SELECT id FROM tasks WHERE id = $1 FOR UPDATE", &[&task])
        .await?;
    ensure!(locked == 1, "no task row to lock");
    Ok(())
}

/// Refuses `call` under a superseded and then a revoked lease, with nothing written.
async fn refuses_lost_leases<T>(
    fx: &Fx,
    call: impl AsyncFn() -> Result<T, WriteError>,
) -> Result<()> {
    let before = fx.snapshot().await?;
    for revoked in [false, true] {
        let epoch = if revoked { 1_i64 } else { 2 };
        fx.exec(
            "UPDATE deployment_runtime SET fencing_epoch = $1",
            &[&epoch],
        )
        .await?;
        if revoked {
            fx.pool.revoke_fence();
        }
        let error = call().await.err().context("a lost lease was accepted")?;
        ensure!(
            matches!(error, WriteError::Transaction(TransactionError::Stale(_))),
            "revoked={revoked}: {error}"
        );
        ensure!(fx.snapshot().await? == before, "revoked={revoked} wrote");
    }
    Ok(())
}

fn uuid_at(map: Option<&Value>, key: &str) -> Result<Uuid> {
    let id = map
        .and_then(|map| map.get(key))
        .and_then(Value::as_str)
        .with_context(|| format!("no task id for {key}"))?;
    Ok(id.parse()?)
}

/// The task a compiled leaf became.
fn leaf_id(run: &ExpansionRun, leaf: &str) -> Result<Uuid> {
    uuid_at(run.task_id_map.as_ref(), leaf)
}

fn checkpoint<'a>(run: &'a ExpansionRun, key: &str) -> Result<&'a Value> {
    run.checkpoints
        .as_ref()
        .and_then(|checkpoints| checkpoints.get(key))
        .with_context(|| format!("no checkpoint {key}"))
}

fn phase_id(run: &ExpansionRun, phase: &str) -> Result<Uuid> {
    uuid_at(Some(checkpoint(run, "phase_parent_map")?), phase)
}

fn created_ids(run: &ExpansionRun) -> Result<Vec<Uuid>> {
    let ids = run.created_task_ids.clone().context("no created ids")?;
    Ok(serde_json::from_value::<Vec<String>>(ids)?
        .iter()
        .map(|id| id.parse())
        .collect::<Result<_, _>>()?)
}

fn labels(task: &Value) -> BTreeSet<&str> {
    let labels = task["labels"].as_array().into_iter().flatten();
    labels.filter_map(Value::as_str).collect()
}

/// A leaf without a source section, so a second expansion cannot be reconciled with it.
fn plain_leaf(id: &str, phase: &str, title: &str) -> Value {
    json!({
        "id": id, "phase_id": phase, "title": title, "category": "code",
        "validation": "Completion is observable."
    })
}

/// A leaf that names its plan section (`expansion/test_reexpand_reconciliation.py:62`).
fn section_leaf(id: &str, section: &str, phase: &str, title: &str) -> Value {
    json!({
        "id": id, "phase_id": phase, "title": title, "category": "code",
        "task_type": "feature", "validation": format!("{title} is observable."),
        "description": format!("Plan section `{section}`.\n\n{title}"),
        "labels": [format!("covers:plan:{section}:{section}.1")],
        "source_section_id": section
    })
}

/// A spec whose phases are those the leaves name, in order of appearance.
fn spec(leaves: &[Value], edges: &[(&str, &str)]) -> Value {
    let mut phases: Vec<Value> = Vec::new();
    for leaf in leaves {
        match phases
            .iter_mut()
            .find(|phase| phase["id"] == leaf["phase_id"])
        {
            Some(phase) => phase["task_ids"]
                .as_array_mut()
                .expect("phase task ids")
                .push(leaf["id"].clone()),
            None => phases.push(json!({
                "id": leaf["phase_id"],
                "title": format!("Epic {}", leaf["phase_id"].as_str().unwrap_or_default()),
                "summary": "Phase summary",
                "task_ids": [leaf["id"]]
            })),
        }
    }
    let edges: Vec<Value> = edges
        .iter()
        .map(|(task, blocker)| json!({"task_id": task, "depends_on": blocker}))
        .collect();
    json!({
        "version": 1, "contract_plan": true, "plan_id": "plan",
        "phases": phases, "tasks": leaves, "dependencies": edges
    })
}

/// A placeholder deferral section.
fn deferral(section: &str, title: &str, depends_on: &[&str]) -> Value {
    json!({
        "section_id": section, "title": title, "task_ref": "#TBD-created-at-expansion",
        "depends_on": depends_on, "reason": "gated on evidence", "owner": "synthetic-owner",
        "original_acceptance_items": [{
            "item_id": format!("{section}.1"), "prose": "The switch is flipped",
            "artifact_kind": "behavior", "artifact_ref": format!("{section}.1")
        }]
    })
}
