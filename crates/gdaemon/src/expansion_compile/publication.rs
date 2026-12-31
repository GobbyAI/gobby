use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use gobby_core::postgres_pool::{FenceCapture, Pool, Transaction};
use gobby_plans::coverage::{coverage_tasks, evaluate_coverage, publish_coverage};
use gobby_plans::document::decode_plan;
use gobby_plans::expansion_runs::{self, ExpansionRun, ExpansionStatus};
use gobby_plans::guarded_files::PlanFolder;
use gobby_plans::registry::{self, PlanRecord};
use gobby_plans::validation::validate_implementation_structure;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::watch;
use tokio::time::Instant;
use uuid::Uuid;

use super::checkout::{CheckoutLookup, CheckoutPin};
use super::contract::open_folder;
use super::{RecoveredPrepare, ensure_running, run_log};

pub(super) const WRITE_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Deserialize, PartialEq, Serialize)]
pub(super) struct PreparedPlan {
    pub(super) registry_id: Uuid,
    pub(super) plan_path: String,
    pub(super) original_hash: String,
    pub(super) candidate: String,
    pub(super) compiled_spec: Value,
    pub(super) compile_validation: Value,
    pub(super) expansion_qa: Value,
}

#[derive(Debug, Deserialize, PartialEq, Serialize)]
pub(super) struct PreparedCheckpoint<P = PreparedPlan, C = CheckoutPin> {
    #[serde(flatten)]
    pub(super) plan: P,
    pub(super) checkout: C,
}

#[cfg(test)]
async fn finish_prepared_plan(
    pool: &Pool,
    machine: Uuid,
    fence: FenceCapture,
    folder: PlanFolder,
    run_id: Uuid,
) -> Result<ExpansionRun> {
    let run = read_run(pool, run_id).await?;
    Ok(
        match recover(pool, machine, fence, folder, run, None).await? {
            Recovery::Recovered(recovered) => recovered.run,
            Recovery::Unprepared(run) => run,
        },
    )
}

pub(super) enum Recovery {
    Recovered(RecoveredPrepare),
    Unprepared(ExpansionRun),
}

pub(super) fn checkpoint(run: &ExpansionRun) -> Result<Option<PreparedCheckpoint>> {
    run.checkpoints
        .as_ref()
        .and_then(|checkpoints| checkpoints.get("compile_prepare"))
        .map(|value| {
            serde_json::from_value(value.clone()).map_err(|_| {
                anyhow::anyhow!("invalid compile preparation or missing prepared checkout binding")
            })
        })
        .transpose()
}

pub(super) async fn read_run(pool: &Pool, run_id: Uuid) -> Result<ExpansionRun> {
    pool.read_snapshot(async |tx| {
        expansion_runs::get(tx, run_id)
            .await?
            .context("expansion run not found")
    })
    .await
}

pub(super) async fn lock_run(tx: &Transaction<'_>, run_id: Uuid) -> Result<ExpansionRun> {
    tx.query_opt(
        "SELECT id FROM expansion_runs WHERE id = $1 FOR UPDATE",
        &[&run_id],
    )
    .await?
    .context("expansion run not found")?;
    expansion_runs::get(tx, run_id)
        .await?
        .context("expansion run not found")
}

fn plan_path(folder: &PlanFolder, run: &ExpansionRun, prepare: &PreparedPlan) -> Result<PathBuf> {
    folder.verify_project(&run.project_id.to_string())?;
    let prepared_path = folder.relative(Path::new(&prepare.plan_path))?;
    let run_path = run
        .plan_file
        .as_deref()
        .context("compile preparation lacks run plan identity")?;
    ensure!(
        folder.relative(Path::new(run_path))? == prepared_path,
        "compile preparation does not match run plan identity"
    );
    Ok(prepared_path)
}

pub(super) async fn lock_registration(
    tx: &Transaction<'_>,
    folder: &PlanFolder,
    run: &ExpansionRun,
    path: &Path,
    id: Uuid,
) -> Result<PlanRecord> {
    let record: PlanRecord = tx
        .query_opt_as(
            "SELECT p.* FROM plans p JOIN tasks t ON t.id = $3 AND t.project_id = p.project_id
             WHERE p.id = $1 AND p.project_id = $2
               AND p.state = 'active' AND p.plan_kind = 'implementation'
               AND ltrim(p.root_task_ref, '#') IN (t.id::text, t.seq_num::text)
             FOR UPDATE OF p",
            &[&id, &run.project_id, &run.parent_task_id],
        )
        .await?
        .context("compile preparation does not match plan registration identity")?;
    ensure!(
        folder.relative(Path::new(&record.plan_path))? == path,
        "compile preparation does not match plan registration identity"
    );
    Ok(record)
}

pub(super) async fn recover(
    pool: &Pool,
    machine: Uuid,
    fence: FenceCapture,
    guarded_folder: PlanFolder,
    run: ExpansionRun,
    cancelled: Option<&watch::Receiver<bool>>,
) -> Result<Recovery> {
    if let Some(signal) = cancelled {
        ensure_running(signal)?;
    }
    fence.with_current_binding(pool, || ())?;
    let Some(prepared) = checkpoint(&run)? else {
        return Ok(Recovery::Unprepared(run));
    };
    // The transaction callback may be dropped before PostgreSQL finishes COMMIT.
    let folder = &guarded_folder;
    let path = plan_path(folder, &run, &prepared.plan)?;
    let bytes = folder.read(&path)?;
    let candidate = prepared.plan.candidate.as_bytes();
    let staged = if run.status == ExpansionStatus::Running
        && current_file(&bytes, &prepared.plan) == PlanFileState::Original
    {
        Some(folder.stage_plan(&path, &bytes, candidate)?)
    } else {
        None
    };

    let run_id = run.id;
    fence
        .clone()
        .scope(pool.transaction_finalizing_until(
            Instant::now() + WRITE_TIMEOUT,
            WRITE_TIMEOUT,
            None,
            true,
            async move |tx| {
                let run = lock_run(tx, run_id).await?;
                let Some(locked) = checkpoint(&run)? else {
                    return Ok(Recovery::Unprepared(run));
                };
                ensure!(locked == prepared, "compile preparation identity changed");
                ensure!(
                    path == plan_path(folder, &run, &locked.plan)?,
                    "run plan identity changed"
                );
                let root = locked
                    .checkout
                    .id
                    .registered_root(tx, run.project_id, machine, CheckoutLookup::Lock)
                    .await?;
                locked.checkout.verify(folder, &root)?;
                let record =
                    lock_registration(tx, folder, &run, &path, locked.plan.registry_id).await?;
                let observed = folder.read(&path)?;
                let action = publication_action(run.status, current_file(&observed, &locked.plan))
                    .map_err(anyhow::Error::msg)?;
                let previous_status = run.status;
                if action != PublicationAction::Abandon {
                    let candidate = locked.plan.candidate.as_bytes();
                    let source = decode_plan(candidate)?;
                    let plan_id = record.plan_id.clone();
                    let structure =
                        validate_implementation_structure(&path, candidate, Some(&plan_id))
                            .map_err(|errors| {
                                anyhow::anyhow!("prepared plan structure is invalid: {errors:?}")
                            })?;
                    let tasks = coverage_tasks(tx, run.project_id).await?;
                    fence.with_current_binding(pool, || -> Result<()> {
                        if let Some(signal) = cancelled {
                            ensure_running(signal)?;
                        }
                        locked.checkout.verify(folder, &root)?;
                        if action == PublicationAction::PublishAndCompile {
                            let staged = staged.context("plan file changed before publication")?;
                            folder.publish_staged_plan(staged, &bytes)?;
                        } else {
                            folder.verify_source(&path, candidate)?;
                            folder.sync_plan_parent(&path)?;
                        }
                        Ok(())
                    })??;
                    let (record, _) = registry::set_hash(tx, record, &source.source_hash).await?;
                    let coverage = evaluate_coverage(&structure, &record, &tasks);
                    fence.with_current_binding(pool, || -> Result<()> {
                        if let Some(signal) = cancelled {
                            ensure_running(signal)?;
                        }
                        locked.checkout.verify(folder, &root)?;
                        publish_coverage(folder, &path, candidate, &record, coverage, true)?;
                        Ok(())
                    })??;
                }
                let plan_file = root.join(PlanFolder::stored_path(&path));
                settle_prepared(tx, run_id, &locked.plan, action, &plan_file).await?;
                let run = expansion_runs::get(tx, run_id)
                    .await?
                    .context("expansion run disappeared during publication")?;
                if let Some(signal) = cancelled {
                    ensure_running(signal)?;
                }
                fence.with_current_binding(pool, || ())?;
                Ok(Recovery::Recovered(RecoveredPrepare {
                    run,
                    previous_status,
                }))
            },
        ))
        .await
}

pub(super) async fn recover_registered(
    pool: &Pool,
    machine: Uuid,
    fence: FenceCapture,
    run: ExpansionRun,
    cancelled: Option<&watch::Receiver<bool>>,
    max_plan_bytes: u64,
) -> Result<Recovery> {
    let Some(prepared) = checkpoint(&run)? else {
        return Ok(Recovery::Unprepared(run));
    };
    let root = pool
        .read_snapshot(async |tx| {
            prepared
                .checkout
                .id
                .registered_root(tx, run.project_id, machine, CheckoutLookup::Read)
                .await
        })
        .await?;
    let folder = open_folder(root.clone(), run.project_id, max_plan_bytes)
        .await
        .map_err(|_| anyhow::anyhow!("prepared checkout could not be safely opened"))?;
    prepared.checkout.verify(&folder, &root)?;
    recover(pool, machine, fence, folder, run, cancelled).await
}

async fn settle_prepared(
    tx: &Transaction<'_>,
    run_id: Uuid,
    plan: &PreparedPlan,
    action: PublicationAction,
    plan_file: &Path,
) -> Result<()> {
    match action {
        PublicationAction::PublishAndCompile | PublicationAction::CompilePublished => {
            tx.execute(
                "UPDATE expansion_runs SET status = 'compiled', compiled_spec_json = $2,
                   checkpoints_json = (checkpoints_json - 'compile_prepare') ||
                       jsonb_build_object('compile_validation', $3::jsonb, 'expansion_qa', $4::jsonb),
                   updated_at = now() WHERE id = $1",
                &[&run_id, &plan.compiled_spec, &plan.compile_validation, &plan.expansion_qa],
            ).await?;
            run_log::published(tx, run_id, plan_file, Some(&plan.compiled_spec)).await?;
        }
        PublicationAction::Abandon | PublicationAction::ReconcilePublished => {
            let disposition = if action == PublicationAction::Abandon {
                "abandoned_before_publication"
            } else {
                "reconciled_terminal_publication"
            };
            tx.execute(
                "UPDATE expansion_runs SET checkpoints_json = (checkpoints_json - 'compile_prepare') ||
                    jsonb_build_object('compile_recovery', $2::text), updated_at = now() WHERE id = $1",
                &[&run_id, &disposition],
            ).await?;
            if action == PublicationAction::ReconcilePublished {
                run_log::published(tx, run_id, plan_file, None).await?;
            }
        }
    }
    Ok(())
}

fn current_file(bytes: &[u8], plan: &PreparedPlan) -> PlanFileState {
    if bytes == plan.candidate.as_bytes() {
        PlanFileState::Candidate
    } else if decode_plan(bytes).is_ok_and(|source| source.source_hash == plan.original_hash) {
        PlanFileState::Original
    } else {
        PlanFileState::Changed
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PlanFileState {
    Original,
    Candidate,
    Changed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PublicationAction {
    PublishAndCompile,
    CompilePublished,
    Abandon,
    ReconcilePublished,
}

fn publication_action(
    status: ExpansionStatus,
    file: PlanFileState,
) -> Result<PublicationAction, &'static str> {
    use ExpansionStatus::{Cancelled, Failed, Running};
    use PlanFileState::{Candidate, Changed, Original};
    use PublicationAction::{Abandon, CompilePublished, PublishAndCompile, ReconcilePublished};

    match (status, file) {
        (Running, Original) => Ok(PublishAndCompile),
        (Running, Candidate) => Ok(CompilePublished),
        (Cancelled | Failed, Original) => Ok(Abandon),
        (Cancelled | Failed, Candidate) => Ok(ReconcilePublished),
        (_, Changed) => Err("plan file changed after compile preparation"),
        _ => Err("run status does not admit prepared compile publication"),
    }
}

#[cfg(test)]
mod postgres_tests;
#[cfg(test)]
mod tests;
