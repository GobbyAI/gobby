use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use gobby_core::postgres_pool::Pool;
use gobby_plans::checkout::select_registered_plan_root;
use gobby_plans::completed_sections::LandingRoots;
use gobby_plans::expansion::{ContractCompileInput, compile_contract_structure};
use gobby_plans::expansion_runs::ExpansionRun;
use gobby_plans::guarded_files::PlanFolder;
use gobby_plans::plan_validation::{
    PlanCompletionOutcome, PlanValidationOptions, validate_plan_through_completion,
};
use gobby_plans::registry::{self, PlanRecord};
use gobby_plans::symbol_targets::{ContextValue, HubSymbolIndex, ProjectContext};
use gobby_tasks::git::require_root_in;
use serde_json::Value;
use uuid::Uuid;

use super::checkout::{CheckoutId, CheckoutPin};
use super::inputs::{Agents, ParentTask};

async fn resolve_root(
    pool: &Pool,
    machine: Uuid,
    run: &ExpansionRun,
) -> Result<(PathBuf, PathBuf, CheckoutId)> {
    let project = run.project_id;
    let requested = PathBuf::from(run.plan_file.as_deref().context("run has no plan file")?);
    let machine_id = machine.to_string();
    let project_id = project.to_string();
    let session = run.triggering_session_id;
    let (primary, workspace, overlays) = pool.read_snapshot(async |tx| -> Result<_> {
        let primary = require_root_in(tx, &project_id, &machine_id).await?
            .map_err(|error| anyhow::anyhow!("{}", error.message(&project_id, &machine_id)))?;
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

pub(super) async fn open_folder(root: PathBuf, project: Uuid) -> Result<PlanFolder> {
    Ok(tokio::task::spawn_blocking(move || PlanFolder::open(root, &project.to_string())).await??)
}

pub(super) struct Source {
    pub root: PathBuf,
    pub machine: Uuid,
    pub checkout: CheckoutPin,
    pub path: PathBuf,
    pub bytes: Vec<u8>,
    pub record: Option<PlanRecord>,
    pub roots: Option<LandingRoots>,
}

pub(super) async fn read_source(
    pool: &Pool,
    machine: Uuid,
    run: &ExpansionRun,
    parent: &ParentTask,
) -> Result<Source> {
    let (root, primary, checkout) = resolve_root(pool, machine, run).await?;
    let reference = parent
        .seq
        .map_or_else(|| parent.id.to_string(), |seq| format!("#{seq}"));
    let record = pool
        .read_snapshot(async |tx| -> Result<_> {
            Ok(registry::get_plan(tx, &reference, Some(run.project_id)).await?)
        })
        .await?;
    let plan_file = PathBuf::from(run.plan_file.as_deref().context("run has no plan file")?);
    let project = run.project_id;
    tokio::task::spawn_blocking(move || {
        let folder = PlanFolder::open(root.clone(), &project.to_string())?;
        let checkout = CheckoutPin::capture(checkout, &folder, &root)?;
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
    } = job;
    let path = source.root.join(PlanFolder::stored_path(&source.path));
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
        let index = HubSymbolIndex::from_pool(pool, runtime, machine);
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
