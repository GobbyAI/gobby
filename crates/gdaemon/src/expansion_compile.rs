mod checkout;
mod contract;
mod inputs;
mod model;
mod prompt;
mod publication;
mod repository_context;
mod run_log;

use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use gobby_ai::llm::TextGenerationService;
use gobby_core::family::ConfigEpochPublisher;
use gobby_core::postgres_pool::{FenceCapture, Pool, TransactionError};
use gobby_plans::document::decode_plan;
use gobby_plans::expansion::{
    ContractManifest, compile_qa_checkpoint, prepare_contract_manifest, validate_compiled_spec,
};
use gobby_plans::expansion_runs::{self, ExpansionRun, ExpansionStatus};
use serde_json::{Value, json};
use tokio::sync::watch;
use tokio::time::Instant;
use uuid::Uuid;

pub use self::checkout::CheckoutBusy;
use self::checkout::CheckoutLookup;
pub(crate) use self::contract::{AdmittedCheckoutUnavailable, AdmittedPlan, PLAN_CHECKOUT_OPTION};
use self::contract::{ContractJob, Source, compile_contract, open_folder, read_source};
use self::inputs::{Agents, parent_task, tdd_skills};
use self::publication::{
    PreparedCheckpoint, PreparedPlan, Recovery, WRITE_TIMEOUT, checkpoint, lock_registration,
    lock_run, read_run,
};
pub(crate) use self::repository_context::REPOSITORY_CHECKOUT_OPTION;
use self::run_log::RunLog;

pub type CompileError = anyhow::Error;

/// A committed recovery and the status observed under the same run lock.
pub struct RecoveredPrepare {
    pub run: ExpansionRun,
    pub previous_status: ExpansionStatus,
}

/// Validates, compiles, and publishes an admitted expansion run.
pub struct ExpansionCompiler {
    pool: Arc<Pool>,
    generation: Arc<TextGenerationService>,
    config: Arc<ConfigEpochPublisher>,
    machine_id: Uuid,
}

impl ExpansionCompiler {
    pub fn new(
        pool: Arc<Pool>,
        generation: Arc<TextGenerationService>,
        config: Arc<ConfigEpochPublisher>,
        machine_id: Uuid,
    ) -> Self {
        Self {
            pool,
            generation,
            config,
            machine_id,
        }
    }

    /// Reconcile a previously prepared plan without consulting the model or configuration.
    /// The runtime entry point must first admit the caller, who may be of another project
    /// (ruling 50).
    pub async fn recover_prepared(
        &self,
        run_id: Uuid,
        fence: FenceCapture,
    ) -> Result<Option<RecoveredPrepare>, CompileError> {
        fence.with_current_binding(&self.pool, || ())?;
        let run = read_run(&self.pool, run_id).await?;
        if checkpoint(&run)?.is_none() {
            return Ok(None);
        }
        match publication::recover_registered(
            &self.pool,
            self.machine_id,
            fence,
            run,
            None,
            self.max_plan_bytes(),
        )
        .await?
        {
            Recovery::Recovered(recovered) => Ok(Some(recovered)),
            Recovery::Unprepared(_) => Ok(None),
        }
    }

    pub(crate) async fn preflight_plan(
        &self,
        project: Uuid,
        session: Uuid,
        requested: &str,
    ) -> Result<AdmittedPlan, CompileError> {
        contract::preflight_plan(
            &self.pool,
            self.machine_id,
            project,
            session,
            requested,
            self.max_plan_bytes(),
        )
        .await
    }

    fn max_plan_bytes(&self) -> u64 {
        use gobby_core::config::plan_file_limit;

        plan_file_limit::effective(
            self.config
                .current()
                .active_values
                .get(plan_file_limit::KEY),
        )
    }

    pub(crate) async fn preflight_repository(&self, project: Uuid, caller: Uuid) -> Option<Value> {
        // A missing pin remains a durable model refusal after the run is admitted.
        repository_context::preflight(&self.pool, self.machine_id, project, caller)
            .await
            .ok()
    }

    /// Compile a running expansion or resume its pending publication after the runtime admits
    /// the caller, who may be of another project (ruling 50).
    pub async fn compile(
        &self,
        run_id: Uuid,
        fence: FenceCapture,
        cancelled: watch::Receiver<bool>,
    ) -> Result<ExpansionRun, CompileError> {
        let run = read_run(&self.pool, run_id).await?;
        let max_plan_bytes = self.max_plan_bytes();
        if checkpoint(&run)?.is_some() {
            return Ok(recovered_run(
                publication::recover_registered(
                    &self.pool,
                    self.machine_id,
                    fence,
                    run,
                    Some(&cancelled),
                    max_plan_bytes,
                )
                .await?,
            ));
        }
        if run.status.is_terminal() || run.status == ExpansionStatus::Compiled {
            return Ok(run);
        }
        ensure!(
            run.status == ExpansionStatus::Running,
            "run is not admitted for compilation"
        );
        fence.with_current_binding(&self.pool, || ())?;
        ensure_running(&cancelled)?;
        let parent = parent_task(&self.pool, run.project_id, run.parent_task_id).await?;
        let agents = Agents::load(&self.pool, run.project_id).await?;
        let mut source = if run.plan_file.is_some() {
            Some(read_source(&self.pool, self.machine_id, &run, &parent, max_plan_bytes).await?)
        } else {
            None
        };
        let log = RunLog {
            pool: Arc::clone(&self.pool),
            fence: fence.clone(),
            run_id,
        };
        let manifest = if let Some(source) = &source {
            let fallback = parent.seq.map(|seq| seq.to_string());
            let plan_id = source
                .record
                .as_ref()
                .map(|record| record.plan_id.as_str())
                .or(fallback.as_deref());
            match prepare_contract_manifest(&source.path, &source.bytes, plan_id) {
                Ok(manifest) => manifest,
                Err(refusal) => {
                    log.refused(&source.plan_file(), &refusal).await;
                    return Err(anyhow::Error::msg(refusal));
                }
            }
        } else {
            ContractManifest::Legacy
        };
        let spec = if let Some(source) = source
            .as_mut()
            .filter(|_| manifest != ContractManifest::Legacy)
        {
            let skills = tdd_skills(Arc::clone(&self.pool), run.project_id).await?;
            let roots = source.roots.take();
            let bytes = match &manifest {
                ContractManifest::Synthesized(candidate) => candidate,
                _ => &source.bytes,
            };
            compile_contract(ContractJob {
                pool: Arc::clone(&self.pool),
                machine: self.machine_id,
                project: run.project_id,
                source,
                roots,
                candidate: bytes,
                parent: &parent,
                skills: &skills,
                agents: &agents,
                // A synthesized plan gets this line when its file is published.
                detected: (manifest == ContractManifest::Existing).then_some(log),
            })
            .await?
        } else {
            ensure_running(&cancelled)?;
            fence.with_current_binding(&self.pool, || ())?;
            let epoch = self.config.current();
            model::check_enabled(&epoch)?;
            let repository = repository_context::build_prompt_context(
                &self.pool,
                self.machine_id,
                &run,
                &parent,
                &epoch,
            )
            .await?;
            ensure_running(&cancelled)?;
            fence.with_current_binding(&self.pool, || ())?;
            model::compile_model(
                &self.pool,
                &self.generation,
                model::ModelContext {
                    epoch: &epoch,
                    repository: &repository,
                },
                &run,
                &parent,
                &agents,
                cancelled.clone(),
            )
            .await?
        };
        let checks = CompileChecks::new(spec)?;
        let prepare = match manifest {
            ContractManifest::Synthesized(candidate) => {
                let source = source
                    .as_ref()
                    .context("synthesized plan source is absent")?;
                let record = source
                    .record
                    .as_ref()
                    .context("synthesized plans require an active registration")?;
                Some(PreparedPlan {
                    registry_id: record.id,
                    plan_path: record.plan_path.clone(),
                    original_hash: decode_plan(&source.bytes)?.source_hash,
                    candidate: String::from_utf8(candidate)?,
                    compiled_spec: checks.spec.clone(),
                    compile_validation: checks.validation.clone(),
                    expansion_qa: checks.qa.clone(),
                })
            }
            _ => None,
        };
        ensure_running(&cancelled)?;
        let stored = store_compile(
            &self.pool,
            &run,
            fence.clone(),
            &cancelled,
            source.as_ref(),
            &checks,
            prepare.as_ref(),
        )
        .await?;
        if checkpoint(&stored)?.is_some() {
            return Ok(recovered_run(
                publication::recover_registered(
                    &self.pool,
                    self.machine_id,
                    fence,
                    stored,
                    Some(&cancelled),
                    max_plan_bytes,
                )
                .await?,
            ));
        }
        Ok(stored)
    }
}

async fn store_compile(
    pool: &Pool,
    run: &ExpansionRun,
    fence: FenceCapture,
    cancelled: &watch::Receiver<bool>,
    source: Option<&Source>,
    checks: &CompileChecks,
    prepare: Option<&PreparedPlan>,
) -> Result<ExpansionRun> {
    let run_id = run.id;
    let deadline = Instant::now() + WRITE_TIMEOUT;
    let mut previous_contention = None;
    loop {
        ensure_running(cancelled)?;
        let folder = if let Some(source) = source {
            Some(
                tokio::time::timeout_at(
                    deadline,
                    open_folder(source.root.clone(), run.project_id, source.max_plan_bytes),
                )
                .await
                .map_err(|_| {
                    previous_contention
                        .take()
                        .unwrap_or_else(|| TransactionError::DeadlinePassed.into())
                })??,
            )
        } else {
            None
        };
        let guarded_source = folder.as_ref().zip(source);
        let attempt = fence.clone().scope(pool.transaction_finalizing_until(
            deadline, WRITE_TIMEOUT, None, true, async |tx| {
                let locked = lock_run(tx, run_id).await?;
                ensure!(locked.project_id == run.project_id
                    && locked.parent_task_id == run.parent_task_id
                    && locked.plan_file == run.plan_file, "expansion run identity changed");
                if locked.status.is_terminal() || locked.status == ExpansionStatus::Compiled
                    || checkpoint(&locked)?.is_some()
                {
                    return Ok(locked);
                }
                ensure!(locked.status == ExpansionStatus::Running, "run is not admitted for compilation");
                let prepared = if let Some(prepare) = prepare {
                    let (folder, source) = guarded_source.context("prepared checkout source is missing")?;
                    let root = source.checkout.id
                        .registered_root(tx, locked.project_id, source.machine, CheckoutLookup::Lock).await?;
                    source.checkout.verify(folder, &root)?;
                    lock_registration(tx, folder, &locked, &source.path, prepare.registry_id).await?;
                    Some(PreparedCheckpoint {
                        checkout: &source.checkout,
                        plan: prepare,
                    })
                } else {
                    None
                };
                if let Some((folder, source)) = guarded_source {
                    fence.with_current_binding(pool, || folder.verify_source(&source.path, &source.bytes))??;
                }
                ensure_running(cancelled)?;
                if let Some(prepared) = prepared {
                    let checkpoint = serde_json::to_value(prepared)?;
                    tx.execute(
                        "UPDATE expansion_runs SET checkpoints_json = COALESCE(checkpoints_json, '{}'::jsonb) ||
                            jsonb_build_object('compile_prepare', $2::jsonb), updated_at = now() WHERE id = $1",
                        &[&run_id, &checkpoint],
                    ).await?;
                } else {
                    let checkpoints = json!({"compile_validation": checks.validation, "expansion_qa": checks.qa});
                    tx.execute(
                        "UPDATE expansion_runs SET status = 'compiled', compiled_spec_json = $2,
                            checkpoints_json = COALESCE(checkpoints_json, '{}'::jsonb) || $3::jsonb,
                            updated_at = now() WHERE id = $1",
                        &[&run_id, &checks.spec, &checkpoints],
                    ).await?;
                    run_log::completed(tx, run_id, &checks.spec).await?;
                }
                let stored = expansion_runs::get(tx, run_id).await?.context("expansion run disappeared during compile")?;
                ensure_running(cancelled)?;
                fence.with_current_binding(pool, || ())?;
                Ok(stored)
            },
        )).await;
        drop(folder);
        let Err(error) = attempt else {
            return attempt;
        };
        if !error.is::<CheckoutBusy>() {
            return Err(prepare_deadline_error(error, previous_contention));
        }

        // Wait for the checkout writer after releasing the run row and plan folder.
        ensure_running(cancelled)?;
        let source = source.context("prepared checkout source is missing")?;
        let ready = fence
            .clone()
            .scope(pool.transaction_finalizing_until(
                deadline,
                WRITE_TIMEOUT,
                None,
                true,
                async |tx| {
                    source
                        .checkout
                        .id
                        .registered_root(tx, run.project_id, source.machine, CheckoutLookup::Wait)
                        .await?;
                    Ok(())
                },
            ))
            .await;
        previous_contention = Some(error);
        if let Err(error) = ready {
            return Err(prepare_deadline_error(error, previous_contention));
        }
    }
}

fn prepare_deadline_error(
    error: CompileError,
    previous_contention: Option<CompileError>,
) -> CompileError {
    if matches!(
        error.downcast_ref::<TransactionError>(),
        Some(TransactionError::DeadlinePassed)
    ) {
        return previous_contention.unwrap_or(error);
    }
    error
}

struct CompileChecks {
    spec: Value,
    validation: Value,
    qa: Value,
}

impl CompileChecks {
    fn new(spec: Value) -> Result<Self> {
        let validation = validate_compiled_spec(&spec);
        ensure!(
            validation["valid"] == true,
            "compiled expansion spec failed validation: {}",
            validation["errors"]
        );
        let qa = compile_qa_checkpoint(&spec);
        ensure!(
            qa["valid"] == true,
            "compiled expansion spec failed QA: {}",
            qa["errors"]
        );
        Ok(Self {
            spec,
            validation,
            qa,
        })
    }
}

fn ensure_running(cancelled: &watch::Receiver<bool>) -> Result<()> {
    ensure!(
        !*cancelled.borrow() && cancelled.has_changed().is_ok(),
        "expansion compile cancelled"
    );
    Ok(())
}

fn recovered_run(recovery: Recovery) -> ExpansionRun {
    match recovery {
        Recovery::Recovered(recovery) => recovery.run,
        Recovery::Unprepared(run) => run,
    }
}
