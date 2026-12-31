use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use gobby_core::postgres_pool::{Pool, Transaction};
use gobby_plans::checkout::select_registered_plan_root;
use gobby_plans::completed_sections::LandingRoots;
use gobby_plans::expansion::{ContractCompileInput, compile_contract_structure};
use gobby_plans::expansion_runs::ExpansionRun;
use gobby_plans::guarded_files::{FileError, PlanFolder};
use gobby_plans::plan_validation::{
    PlanCompletionOutcome, PlanValidationOptions, validate_plan_through_completion,
};
use gobby_plans::registry::{self, PlanRecord};
use gobby_plans::symbol_targets::{ContextValue, HubSymbolIndex, ProjectContext};
use gobby_tasks::git::require_root_in;
use serde_json::Value;
use uuid::Uuid;

use super::checkout::{CheckoutId, CheckoutLookup, CheckoutPin};
use super::inputs::{Agents, ParentTask};
use super::run_log::RunLog;

pub(crate) const PLAN_CHECKOUT_OPTION: &str = "plan_checkout";

pub(crate) struct AdmittedPlan {
    pub(crate) path: String,
    pub(crate) checkout: Value,
}

#[derive(Debug, thiserror::Error)]
#[error("Admitted plan checkout is unavailable or changed")]
pub(crate) struct AdmittedCheckoutUnavailable;

async fn primary_root(tx: &Transaction<'_>, machine: Uuid, project: Uuid) -> Result<String> {
    let machine_id = machine.to_string();
    let project_id = project.to_string();
    require_root_in(tx, &project_id, &machine_id)
        .await?
        .map_err(|error| anyhow::anyhow!("{}", error.message(&project_id, &machine_id)))
}

pub(super) async fn resolve_root(
    pool: &Pool,
    machine: Uuid,
    project: Uuid,
    session: Option<Uuid>,
    requested: PathBuf,
) -> Result<(PathBuf, PathBuf, CheckoutId)> {
    let (primary, workspace, overlays) = pool.read_snapshot(async |tx| -> Result<_> {
        let primary = primary_root(tx, machine, project).await?;
        let workspace = tx.query_opt(
            "SELECT workspace_path FROM sessions WHERE id = $1 AND project_id = $2 AND machine_id = $3",
            &[&session, &project, &machine],
        ).await?.map(|row| row.try_get::<_, Option<String>>(0)).transpose()?.flatten();
        let overlays = tx.query(
            "SELECT id, worktree_path, true FROM worktrees WHERE project_id = $1 AND machine_id = $2
             UNION ALL SELECT id, clone_path, false FROM clones WHERE project_id = $1 AND machine_id = $2",
            &[&project, &machine],
        ).await?.into_iter().map(|row| {
            let id = row.try_get(0)?;
            let checkout = if row.try_get(2)? { CheckoutId::Worktree { id } } else { CheckoutId::Clone { id } };
            Ok::<_, tokio_postgres::Error>((checkout, row.try_get::<_, String>(1)?))
        }).collect::<Result<Vec<_>, _>>()?;
        Ok((primary, workspace, overlays))
    }).await?;
    tokio::task::spawn_blocking(move || {
        let paths = overlays
            .iter()
            .map(|(_, path)| Path::new(path))
            .collect::<Vec<_>>();
        let root = select_registered_plan_root(
            &requested,
            workspace.as_deref().map(Path::new),
            &paths,
            Some(Path::new(&primary)),
        )?;
        let mut matches = overlays.iter().filter(|(_, path)| Path::new(path) == root);
        let checkout = matches.next().map_or(CheckoutId::Primary, |(id, _)| *id);
        ensure!(
            matches.next().is_none(),
            "plan checkout registration is ambiguous"
        );
        Ok((root.to_path_buf(), PathBuf::from(primary), checkout))
    })
    .await?
}

pub(super) async fn preflight_plan(
    pool: &Pool,
    machine: Uuid,
    project: Uuid,
    session: Uuid,
    requested: &str,
    max_plan_bytes: u64,
) -> Result<AdmittedPlan> {
    let requested = PathBuf::from(requested);
    let (root, _, checkout) =
        resolve_root(pool, machine, project, Some(session), requested.clone()).await?;
    tokio::task::spawn_blocking(move || {
        let folder =
            PlanFolder::open_with_limit(root.clone(), &project.to_string(), max_plan_bytes)?;
        let checkout = CheckoutPin::capture(checkout, &folder, &root)?;
        let path = folder.relative(&requested)?;
        folder.check_readable(&path)?;
        let stored = PlanFolder::stored_path(&path);
        Ok(AdmittedPlan {
            path: stored
                .to_str()
                .context("plan path is not UTF-8")?
                .to_owned(),
            checkout: serde_json::to_value(checkout)?,
        })
    })
    .await?
}

pub(super) async fn open_folder(
    root: PathBuf,
    project: Uuid,
    max_plan_bytes: u64,
) -> Result<PlanFolder> {
    Ok(tokio::task::spawn_blocking(move || {
        PlanFolder::open_with_limit(root, &project.to_string(), max_plan_bytes)
    })
    .await??)
}

pub(super) struct Source {
    pub root: PathBuf,
    pub max_plan_bytes: u64,
    pub machine: Uuid,
    pub checkout: CheckoutPin,
    pub path: PathBuf,
    pub bytes: Vec<u8>,
    pub record: Option<PlanRecord>,
    pub roots: Option<LandingRoots>,
}

impl Source {
    /// The plan's path inside the verified checkout.
    pub(super) fn plan_file(&self) -> PathBuf {
        self.root.join(PlanFolder::stored_path(&self.path))
    }
}

pub(super) async fn read_source(
    pool: &Pool,
    machine: Uuid,
    run: &ExpansionRun,
    parent: &ParentTask,
    max_plan_bytes: u64,
) -> Result<Source> {
    let project = run.project_id;
    let plan_file = PathBuf::from(run.plan_file.as_deref().context("run has no plan file")?);
    let admitted = run
        .options
        .as_ref()
        .and_then(|options| options.get(PLAN_CHECKOUT_OPTION))
        .map(|value| serde_json::from_value::<CheckoutPin>(value.clone()))
        .transpose()
        .context(AdmittedCheckoutUnavailable)?;
    let (root, primary, checkout) = if let Some(pin) = &admitted {
        pool.read_snapshot(async |tx| -> Result<_> {
            let registered = pin
                .id
                .registered_root(tx, project, machine, CheckoutLookup::Read)
                .await?;
            let primary = primary_root(tx, machine, project).await?;
            Ok((registered, PathBuf::from(primary), pin.id))
        })
        .await
        .context(AdmittedCheckoutUnavailable)?
    } else {
        resolve_root(
            pool,
            machine,
            project,
            run.triggering_session_id,
            plan_file.clone(),
        )
        .await?
    };
    let reference = parent
        .seq
        .map_or_else(|| parent.id.to_string(), |seq| format!("#{seq}"));
    let record = pool
        .read_snapshot(async |tx| -> Result<_> {
            Ok(registry::get_plan(tx, &reference, Some(run.project_id)).await?)
        })
        .await?;
    tokio::task::spawn_blocking(move || {
        let folder =
            PlanFolder::open_with_limit(root.clone(), &project.to_string(), max_plan_bytes)
                .map_err(|error| {
                    if admitted.is_some()
                        && matches!(&error, FileError::Io(_) | FileError::WrongProject)
                    {
                        anyhow::Error::new(error).context(AdmittedCheckoutUnavailable)
                    } else {
                        error.into()
                    }
                })?;
        let checkout = match admitted {
            Some(pin) => {
                pin.verify(&folder, &root)
                    .context(AdmittedCheckoutUnavailable)?;
                pin
            }
            None => CheckoutPin::capture(checkout, &folder, &root)?,
        };
        let path = folder.relative(&plan_file)?;
        let bytes = folder.read(&path)?;
        let roots = folder
            .checkout_identity()
            .and_then(|identity| LandingRoots::verify(&primary, identity));
        let record = record.filter(|record| {
            record.state == "active"
                && record.plan_kind == "implementation"
                && folder
                    .relative(Path::new(&record.plan_path))
                    .is_ok_and(|registered| registered == path)
        });
        Ok(Source {
            root,
            max_plan_bytes,
            machine,
            checkout,
            path,
            bytes,
            record,
            roots,
        })
    })
    .await?
}

pub(super) struct ContractJob<'a> {
    pub pool: Arc<Pool>,
    pub machine: Uuid,
    pub project: Uuid,
    pub source: &'a Source,
    pub roots: Option<LandingRoots>,
    pub candidate: &'a [u8],
    pub parent: &'a ParentTask,
    pub skills: &'a [String],
    pub agents: &'a Agents,
    /// Logs a validated plan before it is compiled.
    pub detected: Option<RunLog>,
}

pub(super) async fn compile_contract(job: ContractJob<'_>) -> Result<Value> {
    let ContractJob {
        pool,
        machine,
        project,
        source,
        roots,
        candidate,
        parent,
        skills,
        agents,
        detected,
    } = job;
    let path = source.plan_file();
    let fallback = parent.seq.map(|seq| seq.to_string());
    let override_id = source
        .record
        .as_ref()
        .map(|record| record.plan_id.clone())
        .or(fallback);
    let candidate = candidate.to_vec();
    let project_id = project.to_string();
    let context = ProjectContext {
        id: ContextValue::Text(project_id.clone()),
        project_path: ContextValue::Text(source.root.to_string_lossy().into_owned()),
        ..ProjectContext::default()
    };
    let runtime = tokio::runtime::Handle::current();
    let parent_id = parent.id.to_string();
    let parent_title = parent.title.clone();
    let parent_description = parent.description.clone();
    let skills = skills.to_vec();
    let agents = agents.clone();
    tokio::task::spawn_blocking(move || {
        let ready = match runtime.block_on(validate_plan_through_completion(
            &pool,
            project,
            &path,
            &candidate,
            override_id.as_deref(),
            roots,
        )) {
            PlanCompletionOutcome::Ready(ready) => ready,
            PlanCompletionOutcome::Structural(errors) => {
                anyhow::bail!("contract plan failed validation: {errors:?}")
            }
            PlanCompletionOutcome::ExemptionsUnavailable(error) => {
                anyhow::bail!("plan exemptions unavailable: {}", error.reason())
            }
        };
        let index = HubSymbolIndex::from_pool(pool, runtime.clone(), machine);
        let validation = ready.validate(
            Some(&context),
            Some(&index),
            &PlanValidationOptions {
                expected_project_id: Some(&project_id),
                require_symbol_validation: true,
                consumer_coverage_blocking: true,
            },
        );
        ensure!(
            validation.valid(),
            "contract plan failed validation: {}",
            validation.errors().join("; ")
        );
        if let Some(log) = detected {
            runtime.block_on(log.detected(&path));
        }
        compile_contract_structure(
            ContractCompileInput {
                markdown: std::str::from_utf8(&candidate)?,
                plan_path: &path,
                parent_task_id: &parent_id,
                parent_title: &parent_title,
                parent_description: &parent_description,
                tdd_skills: &skills,
            },
            &ready.structure,
            |entry| {
                agents.select(
                    &entry.category,
                    entry.implementation_domain.as_deref(),
                    entry.assigned_agent.as_deref(),
                )
            },
        )
        .map_err(anyhow::Error::msg)
    })
    .await?
}
