use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use chrono::{DateTime, SecondsFormat, Utc};
use gobby_core::family::FamilyContext;
use serde_json::{Value, json};
use tokio::time::{Instant, timeout};
use tokio_postgres::{Row, types::ToSql};
use uuid::Uuid;

use crate::graph::GraphQueue;

use super::{
    DecisionDraft, DecisionStatus, DreamAction, DreamPlanner, DreamRun, DreamStore,
    DreamStoreError, DreamVectors, PlannedAction,
    options::truthy,
    planner::{self, DreamPlannerSettings, Plan},
    related,
};

const MAX_UNIT: usize = 25;
const SAMPLE: usize = 50;
pub(super) const SCOPE: &str =
    "$3::boolean OR ($2::boolean AND m.is_global) OR (m.project_id = $1::uuid AND NOT m.is_global)";
const ELIGIBLE: &str =
    "m.deleted_at IS NULL AND (m.last_dreamed_at IS NULL OR m.last_dreamed_at < $4)
    AND NOT (COALESCE(m.tags, '[]'::jsonb) @> '[\"review-lesson\"]'::jsonb)
    AND ($5::text IS NULL OR m.memory_type = $5)";
const ORDER: &str = "m.last_dreamed_at ASC NULLS FIRST, m.updated_at ASC, m.id ASC";
const COLUMNS: &str =
    "m.id, m.project_id, m.is_global, m.created_at, m.updated_at, m.dream_due_version,
    to_jsonb(m)::text";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DreamScope {
    All,
    Global,
    Project(Uuid),
    ProjectAndGlobal(Uuid),
}

impl DreamScope {
    fn admitted(project: Option<Uuid>, options: &Value) -> Option<Self> {
        match (project, truthy(&options["global_only"])) {
            (None, true) => Some(Self::Global),
            (None, false) => Some(Self::All),
            (Some(_), true) => None,
            (Some(id), false) if options["include_global"] == true => {
                Some(Self::ProjectAndGlobal(id))
            }
            (Some(id), false) => Some(Self::Project(id)),
        }
    }

    pub(super) fn project(self) -> Option<Uuid> {
        match self {
            Self::Project(id) | Self::ProjectAndGlobal(id) => Some(id),
            Self::All | Self::Global => None,
        }
    }

    pub(super) fn includes_global(self) -> bool {
        matches!(self, Self::Global | Self::ProjectAndGlobal(_))
    }

    fn key(self) -> String {
        match self {
            Self::All => "all".into(),
            Self::Global => "global".into(),
            Self::Project(id) | Self::ProjectAndGlobal(id) => format!("project:{id}"),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DreamSweepMode {
    Apply,
    DryRun,
    Inventory,
}

#[derive(Clone)]
pub struct DreamSweepOptions {
    pub scope: DreamScope,
    pub mode: DreamSweepMode,
    pub memory_type: Option<String>,
    pub skip_consolidation: bool,
}

#[derive(Clone)]
pub struct DreamSweepConfig {
    pub redream_after: Duration,
    pub batch_size: usize,
    pub batch_max_chars: usize,
    pub dry_run_max_candidates: Option<usize>,
    pub prompt_path: String,
    pub truth_digest: Option<String>,
    pub max_tokens: Option<u32>,
    pub planner: DreamPlannerSettings,
    pub min_action_confidence: f64,
    pub min_delete_confidence: f64,
    pub min_rescope_confidence: f64,
    pub related_evidence_enabled: bool,
    pub evidence_top_k: usize,
    pub evidence_fetch_limit: usize,
    pub evidence_channel_timeout: Duration,
    pub evidence_phase_timeout: Duration,
    pub evidence_retry_attempts: usize,
    pub work_unit_timeout: Duration,
    pub max_runtime: Option<Duration>,
    pub reconcile_after_apply: bool,
}

impl DreamSweepConfig {
    pub(crate) const DEFAULT_PROMPT_KEY: &'static str = "memory/dream";
}

impl Default for DreamSweepConfig {
    fn default() -> Self {
        Self {
            redream_after: Duration::from_secs(20 * 3600),
            batch_size: 25,
            batch_max_chars: 100_000,
            dry_run_max_candidates: Some(1000),
            prompt_path: Self::DEFAULT_PROMPT_KEY.to_owned(),
            truth_digest: None,
            max_tokens: Some(8192),
            planner: DreamPlannerSettings::default(),
            min_action_confidence: 0.72,
            min_delete_confidence: 0.85,
            min_rescope_confidence: 0.85,
            related_evidence_enabled: true,
            evidence_top_k: 3,
            evidence_fetch_limit: 10,
            evidence_channel_timeout: Duration::from_secs(30),
            evidence_phase_timeout: Duration::from_secs(210),
            evidence_retry_attempts: 3,
            work_unit_timeout: Duration::from_secs(1500),
            max_runtime: Some(Duration::from_secs(14_400)),
            reconcile_after_apply: true,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum DreamSweepError {
    #[error(transparent)]
    Store(#[from] DreamStoreError),
    #[error("invalid dream prompt: {0}")]
    Prompt(String),
    #[error("dream planner failed: {0:?}")]
    Planner(Vec<String>),
    #[error("dream evidence {0} failed")]
    Evidence(&'static str),
    #[error("dream work unit timed out")]
    WorkUnitTimeout,
    #[error("dream sweep does not match the active run")]
    InactiveRun,
}

#[derive(Debug)]
pub struct DreamSweepResult {
    pub summary: Value,
    pub plan: Value,
}

/// Progress for one admitted scope. A coordinator can interleave work units
/// from several scopes before finalizing each sweep.
pub struct DreamSweepState<'a> {
    run_id: Uuid,
    selection: Selection,
    config: &'a DreamSweepConfig,
    progress: SweepProgress,
    queue: SweepQueue,
    unit_size: usize,
    window: Instant,
    finished: bool,
}

enum SweepQueue {
    Due,
    Snapshot { ids: Vec<Uuid>, offset: usize },
    Inventory(DreamSweepResult),
}

pub struct DreamSweep<'a, P> {
    store: &'a DreamStore,
    planner: &'a P,
    vectors: Option<&'a dyn DreamVectors>,
    reconcile_context: Option<&'a FamilyContext>,
}

impl<'a, P: DreamPlanner> DreamSweep<'a, P> {
    pub fn new(store: &'a DreamStore, planner: &'a P) -> Self {
        Self {
            store,
            planner,
            vectors: None,
            reconcile_context: None,
        }
    }

    pub fn with_vectors(mut self, vectors: &'a dyn DreamVectors) -> Self {
        self.vectors = Some(vectors);
        self
    }

    /// Supply the service context for the existing MEM-2 reconciliation pass. Related evidence
    /// then also requires [`Self::with_vectors`].
    pub fn with_reconcile_context(mut self, context: &'a FamilyContext) -> Self {
        self.reconcile_context = Some(context);
        self
    }

    pub async fn run(
        &self,
        run_id: Uuid,
        options: &DreamSweepOptions,
        config: &DreamSweepConfig,
    ) -> Result<DreamSweepResult, DreamSweepError> {
        let mut state = self.begin(run_id, options, config).await?;
        while self.run_unit(&mut state).await? {}
        self.finalize_sweep(state).await
    }

    /// Start tracking an admitted run and freeze the ordered IDs for previews.
    pub async fn begin<'b>(
        &self,
        run_id: Uuid,
        options: &DreamSweepOptions,
        config: &'b DreamSweepConfig,
    ) -> Result<DreamSweepState<'b>, DreamSweepError> {
        let window = Instant::now();
        let run = self
            .store
            .get(run_id)
            .await?
            .ok_or(DreamStoreError::UnknownRun(run_id))?;
        let inventory = options.mode == DreamSweepMode::Inventory || options.skip_consolidation;
        if !matches!(run.status.as_str(), "started" | "running")
            || DreamScope::admitted(run.project_id, &run.options) != Some(options.scope)
            || run.options["memory_type"] != json!(options.memory_type)
            || (!inventory && truthy(&run.options["skip_consolidation"]))
            || (!inventory && run.dry_run != (options.mode == DreamSweepMode::DryRun))
        {
            return Err(DreamSweepError::InactiveRun);
        }
        let started = run.started_at.unwrap_or(run.created_at);
        let selection = Selection {
            options: options.clone(),
            started,
            cutoff: started
                .checked_sub(config.redream_after)
                .unwrap_or(UNIX_EPOCH),
        };
        let unit_size = if config.batch_size == 0 {
            MAX_UNIT
        } else {
            config.batch_size.min(MAX_UNIT)
        };
        let mut progress = SweepProgress::default();
        let queue = if inventory {
            let candidates = selection.ids(self.store, None).await?;
            SweepQueue::Inventory(inventory_plan(&candidates, run.dry_run))
        } else if run.dry_run {
            let limit = config.dry_run_max_candidates;
            let mut ids = selection
                .ids(self.store, limit.map(|limit| limit.saturating_add(1)))
                .await?;
            if let Some(limit) = limit {
                progress.truncated = ids.len() > limit;
                ids.truncate(limit);
            }
            SweepQueue::Snapshot { ids, offset: 0 }
        } else {
            SweepQueue::Due
        };
        Ok(DreamSweepState {
            run_id,
            selection,
            config,
            progress,
            queue,
            unit_size,
            window,
            finished: inventory,
        })
    }

    pub(super) async fn begin_for_service<'b>(
        &self,
        run: &DreamRun,
        options: &DreamSweepOptions,
        config: &'b DreamSweepConfig,
        previous_narrative: Option<String>,
    ) -> Result<DreamSweepState<'b>, DreamSweepError> {
        let mut state = self.begin(run.id, options, config).await?;
        state.progress.service_resume = true;
        if let Some(narrative) = previous_narrative {
            state.progress.narrative = narrative;
        }
        if matches!(state.queue, SweepQueue::Due)
            && let Some(checkpoint) = &run.checkpoint
        {
            state.progress.restore(checkpoint);
        }
        Ok(state)
    }

    /// Execute at most one unit. Return whether another unit may be admitted.
    pub async fn run_unit(&self, state: &mut DreamSweepState<'_>) -> Result<bool, DreamSweepError> {
        if state.finished || state.progress.out_of_time(state.window, state.config) {
            state.finished = true;
            return Ok(false);
        }
        let page = match &state.queue {
            SweepQueue::Due => Page::Due(state.unit_size),
            SweepQueue::Snapshot { ids, offset } => {
                if *offset == ids.len() {
                    state.finished = true;
                    return Ok(false);
                }
                let end = (offset + state.unit_size).min(ids.len());
                Page::Snapshot(&ids[*offset..end])
            }
            SweepQueue::Inventory(_) => return Ok(false),
        };
        let count = self
            .execute_unit(
                state.run_id,
                &state.selection,
                state.config,
                page,
                &mut state.progress,
            )
            .await?;
        let more = match &mut state.queue {
            SweepQueue::Due => count == state.unit_size,
            SweepQueue::Snapshot { ids, offset } => {
                *offset = (*offset + state.unit_size).min(ids.len());
                *offset < ids.len()
            }
            SweepQueue::Inventory(_) => false,
        };
        state.finished = !more;
        Ok(more)
    }

    /// Persist the final checkpoint and plan, and reconcile any applied mutations.
    pub async fn finalize_sweep(
        &self,
        state: DreamSweepState<'_>,
    ) -> Result<DreamSweepResult, DreamSweepError> {
        self.finalize(state, true).await
    }

    pub(super) async fn finalize_for_service(
        &self,
        state: DreamSweepState<'_>,
    ) -> Result<DreamSweepResult, DreamSweepError> {
        self.finalize(state, false).await
    }

    async fn finalize(
        &self,
        state: DreamSweepState<'_>,
        persist_plan: bool,
    ) -> Result<DreamSweepResult, DreamSweepError> {
        let dry_run = match state.queue {
            SweepQueue::Inventory(result) => return Ok(result),
            SweepQueue::Snapshot { .. } => true,
            SweepQueue::Due => false,
        };
        let mut result = state
            .progress
            .result(dry_run, state.config.dry_run_max_candidates);
        self.persist(
            state.run_id,
            &state.progress.checkpoint(state.selection.options.scope, 0),
            persist_plan.then_some(&result.plan),
        )
        .await?;
        if state.progress.mutations > 0
            && state.config.reconcile_after_apply
            && let Some(context) = self.reconcile_context
        {
            result.summary["reconcile"] = GraphQueue::reconcile_applied(context)
                .await
                .unwrap_or_else(|_| json!({"error": "Memory reconciliation failed"}));
        }
        Ok(result)
    }

    async fn execute_unit(
        &self,
        run_id: Uuid,
        selection: &Selection,
        config: &DreamSweepConfig,
        page: Page<'_>,
        sweep: &mut SweepProgress,
    ) -> Result<usize, DreamSweepError> {
        let scope = selection.options.scope;
        let result = timeout(config.work_unit_timeout, async {
            let mut candidates = selection.page(self.store, page).await?;
            let count = candidates.len();
            if count == 0 {
                return Ok(0);
            }
            let ids = candidates.iter().map(|candidate| candidate.id).collect();
            if sweep.previous_ids.as_ref() == Some(&ids) && matches!(page, Page::Due(_)) {
                sweep.stop_reason = "no_progress";
                return Ok(0);
            }
            if config.related_evidence_enabled {
                // Python refuses evidence without a vector store, so a bound sweep never
                // falls back to keywords alone.
                if self.reconcile_context.is_some() && self.vectors.is_none() {
                    return Err(DreamSweepError::Evidence("vector"));
                }
                related::attach(self.store, &mut candidates, scope, config, self.vectors).await?;
            }
            let planned = planner::plan(
                self.store,
                self.planner,
                &mut candidates,
                scope,
                config,
                &sweep.narrative,
            )
            .await?;
            let dry_run = matches!(page, Page::Snapshot(_));
            self.apply(run_id, planned, dry_run, sweep).await?;
            sweep.pages += 1;
            sweep.candidates += count;
            sweep.previous_ids = Some(ids);
            Ok(count)
        })
        .await
        .unwrap_or(Err(DreamSweepError::WorkUnitTimeout));

        match result {
            Ok(count) => {
                if count > 0 {
                    self.persist(run_id, &sweep.checkpoint(scope, count), None)
                        .await?;
                }
                Ok(count)
            }
            Err(error) => {
                sweep.stop_reason = "dependency_failure";
                sweep.dependency_error = Some(error.to_string());
                self.persist(run_id, &sweep.checkpoint(scope, 0), None)
                    .await?;
                Err(error)
            }
        }
    }

    async fn apply(
        &self,
        run_id: Uuid,
        plan: Plan,
        dry_run: bool,
        sweep: &mut SweepProgress,
    ) -> Result<(), DreamSweepError> {
        let (drafts, actions): (Vec<DecisionDraft>, Vec<_>) = plan
            .decisions
            .into_iter()
            .map(|decision| (decision.draft, decision.action))
            .unzip();
        let ids = self.store.stage_decisions(run_id, &drafts).await?;
        let mut counted = BTreeSet::new();
        let stamp = SystemTime::now();
        for ((draft, action), decision_id) in drafts.into_iter().zip(actions).zip(ids) {
            for proposal in draft.proposals {
                if counted.insert(proposal["ordinal"].as_u64()) {
                    let action = proposal["proposal"]["action"].as_str().unwrap_or("invalid");
                    *sweep.proposed.entry(action.to_owned()).or_default() += 1;
                }
            }
            let name = action
                .as_ref()
                .map_or("keep", |action| action.action.as_str());
            *sweep.actions.entry(name.to_owned()).or_default() += 1;
            sweep.planned += 1;
            if !dry_run {
                sweep.executed += 1;
            }
            if dry_run {
                self.store
                    .finish_decision(
                        decision_id,
                        DecisionStatus::Planned,
                        &json!({"mutations": 0}),
                    )
                    .await?;
                sweep.sample.push(draft.effective_action);
                continue;
            }
            let Some(mut action) = action else {
                sweep.noops += 1;
                self.store
                    .finish_decision(decision_id, DecisionStatus::Noop, &json!({"mutations": 0}))
                    .await?;
                if sweep.sample.len() < SAMPLE {
                    sweep.sample.push(draft.effective_action);
                }
                continue;
            };
            action.decision_id = Some(decision_id);
            match self
                .store
                .apply_plan(run_id, std::slice::from_ref(&action), stamp)
                .await
            {
                Ok(applied) if applied.first().is_some_and(Option::is_some) => {
                    sweep.snapshots += 1;
                    if matches!(action.effective_action(), DreamAction::Keep) {
                        sweep.noops += 1;
                    } else {
                        sweep.mutations += 1;
                    }
                }
                Ok(_) => sweep.skipped += 1,
                Err(super::DreamApplyError::InactiveRun(_)) => {
                    return Err(DreamSweepError::InactiveRun);
                }
                Err(error) => {
                    sweep.errors += 1;
                    let reason = match error {
                        super::DreamApplyError::DuplicateContent => {
                            "Memory content already exists in this project/global scope"
                        }
                        _ => "dream action could not be applied",
                    };
                    if sweep.error_details.len() < SAMPLE {
                        sweep
                            .error_details
                            .push(json!({"action": draft.effective_action, "error": reason}));
                    }
                    self.store
                        .finish_decision(
                            decision_id,
                            DecisionStatus::Failed,
                            &json!({"reason": reason, "mutations": 0}),
                        )
                        .await?;
                    if matches!(
                        error,
                        super::DreamApplyError::DuplicateContent
                            | super::DreamApplyError::Transaction(_)
                            | super::DreamApplyError::Write(_)
                    ) {
                        // Keep the original selection fence when advancing a failed candidate.
                        // The failed decision retains its original mutation outcome.
                        action.action = DreamAction::Keep;
                        action.decision_id = None;
                        match self
                            .store
                            .apply_plan(run_id, std::slice::from_ref(&action), stamp)
                            .await
                        {
                            Ok(applied) if applied.first().is_some_and(Option::is_some) => {
                                sweep.snapshots += 1
                            }
                            Err(super::DreamApplyError::InactiveRun(_)) => {
                                return Err(DreamSweepError::InactiveRun);
                            }
                            _ => tracing::debug!(
                                "Dream cursor did not advance for memory {}",
                                action.memory_id
                            ),
                        }
                    }
                }
            }
            if sweep.sample.len() < SAMPLE {
                sweep.sample.push(draft.effective_action);
            }
        }
        sweep.narrative = plan.narrative;
        Ok(())
    }

    async fn persist(
        &self,
        run_id: Uuid,
        checkpoint: &Value,
        plan: Option<&Value>,
    ) -> Result<(), DreamSweepError> {
        let checkpoint = checkpoint.to_string();
        let plan = plan.map(Value::to_string);
        let changed = self.store.pool.transaction(None, async |tx| {
            Ok::<_, DreamStoreError>(tx.execute("UPDATE memory_dream_runs
              SET checkpoint = $2::text::jsonb, plan = COALESCE($3::text::jsonb, plan), updated_at = now()
              WHERE id = $1 AND status IN ('started', 'running')", &[&run_id, &checkpoint, &plan]).await?)
        }).await?;
        if changed != 1 {
            return Err(DreamSweepError::InactiveRun);
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum Page<'a> {
    Due(usize),
    Snapshot(&'a [Uuid]),
}

struct Selection {
    options: DreamSweepOptions,
    started: SystemTime,
    cutoff: SystemTime,
}

impl Selection {
    async fn ids(
        &self,
        store: &DreamStore,
        limit: Option<usize>,
    ) -> Result<Vec<Uuid>, DreamStoreError> {
        let sql = format!(
            "SELECT m.id FROM memories m WHERE ({SCOPE}) AND {ELIGIBLE} ORDER BY {ORDER} LIMIT $6"
        );
        let scope = self.options.scope;
        let bound = limit.map(sql_limit);
        let rows = store
            .pool
            .get()
            .await?
            .query(
                &sql,
                &[
                    &scope.project(),
                    &scope.includes_global(),
                    &(scope == DreamScope::All),
                    &self.cutoff,
                    &self.options.memory_type,
                    &bound,
                ],
            )
            .await?;
        rows.into_iter()
            .map(|row| row.try_get(0).map_err(Into::into))
            .collect()
    }

    async fn page(
        &self,
        store: &DreamStore,
        page: Page<'_>,
    ) -> Result<Vec<Candidate>, DreamStoreError> {
        let scope = self.options.scope;
        let project = scope.project();
        let globals = scope.includes_global();
        let all = scope == DreamScope::All;
        let limit;
        let ids;
        let (sql, binds): (_, Vec<&(dyn ToSql + Sync)>) = match page {
            Page::Due(size) => {
                limit = sql_limit(size);
                (
                    format!(
                        "SELECT {COLUMNS} FROM memories m WHERE ({SCOPE}) AND {ELIGIBLE} ORDER BY {ORDER} LIMIT $6"
                    ),
                    vec![
                        &project,
                        &globals,
                        &all,
                        &self.cutoff,
                        &self.options.memory_type,
                        &limit,
                    ],
                )
            }
            Page::Snapshot(snapshot) => {
                ids = snapshot;
                (
                    format!(
                        "SELECT {COLUMNS} FROM memories m WHERE ({SCOPE}) AND m.deleted_at IS NULL
                    AND m.id = ANY($4) ORDER BY array_position($4, m.id)"
                    ),
                    vec![&project, &globals, &all, &ids],
                )
            }
        };
        let rows = store.pool.get().await?.query(&sql, &binds).await?;
        if let Page::Snapshot(snapshot) = page {
            let hydrated: BTreeSet<Uuid> = rows.iter().map(|row| row.get(0)).collect();
            for id in snapshot.iter().filter(|id| !hydrated.contains(id)) {
                tracing::info!(target: "gobby.memory", "Skipping missing dream snapshot candidate {id}");
            }
        }
        rows.into_iter()
            .map(|row| Candidate::new(row, self.started))
            .collect()
    }
}

fn sql_limit(limit: usize) -> i64 {
    i64::try_from(limit).unwrap_or(i64::MAX)
}

pub(super) struct Candidate {
    pub id: Uuid,
    pub created: SystemTime,
    pub prompt: Value,
    project: Uuid,
    is_global: bool,
    updated: SystemTime,
    due_version: i64,
}

impl Candidate {
    fn new(row: Row, started: SystemTime) -> Result<Self, DreamStoreError> {
        let id: Uuid = row.try_get(0)?;
        let project: Uuid = row.try_get(1)?;
        let is_global = row.try_get(2)?;
        let created = row.try_get(3)?;
        let updated = row.try_get(4)?;
        let source: Value = serde_json::from_str(row.try_get(6)?)?;
        let age = started
            .duration_since(updated)
            .unwrap_or_default()
            .as_secs_f64()
            / 86400.0;
        let mut reasons = vec![if source["last_dreamed_at"].is_null() {
            "never dreamed"
        } else {
            "re-dream cooldown elapsed"
        }];
        if is_global {
            reasons.push("global memory");
        }
        let prompt = json!({
            "id": id, "project_id": project, "is_global": is_global,
            "content": source["content"], "memory_type": source["memory_type"],
            "source_type": source["source_type"], "source_session_id": source["source_session_id"],
            "rationale": source["rationale"], "source_task_id": source["source_task_id"],
            "created_by_agent": source["created_by_agent"],
            "tags": source["tags"].as_array().map_or(&[][..], Vec::as_slice),
            "age_days": (age * 10.0).round_ties_even() / 10.0,
            "access_count": source["access_count"].as_i64().unwrap_or_default(),
            "created_at": iso_stamp(created), "updated_at": iso_stamp(updated),
            "last_accessed_at": stamp_field(&source["last_accessed_at"]),
            "surfaced_count": source["surfaced_count"].as_i64().unwrap_or_default(),
            "last_surfaced_at": stamp_field(&source["last_surfaced_at"]),
            "reasons": reasons,
        });
        Ok(Self {
            id,
            project,
            is_global,
            created,
            updated,
            due_version: row.try_get(5)?,
            prompt,
        })
    }

    pub fn application(&self, action: DreamAction) -> PlannedAction {
        PlannedAction {
            memory_id: self.id,
            project_id: self.project,
            is_global: self.is_global,
            updated_at: self.updated,
            due_version: self.due_version,
            action,
            decision_id: None,
        }
    }

    pub fn evidence(&self) -> Value {
        let mut value = self.prompt.clone();
        value["dream_due_version"] = json!(self.due_version);
        value
    }
}

fn stamp_field(value: &Value) -> Option<String> {
    let stamp = DateTime::parse_from_rfc3339(value.as_str()?).ok()?;
    Some(iso_stamp(stamp.into()))
}

pub(super) fn iso_stamp(stamp: SystemTime) -> String {
    let timestamp = DateTime::<Utc>::from(stamp);
    let precision = if timestamp.timestamp_subsec_nanos() == 0 {
        SecondsFormat::Secs
    } else {
        SecondsFormat::Micros
    };
    timestamp.to_rfc3339_opts(precision, false)
}

fn inventory_plan(candidates: &[Uuid], dry_run: bool) -> DreamSweepResult {
    DreamSweepResult {
        plan: json!({"skip_consolidation": true, "candidate_count": candidates.len(),
            "candidate_ids": &candidates[..candidates.len().min(SAMPLE)],
            "candidate_ids_truncated": candidates.len() > SAMPLE}),
        summary: json!({"dry_run": dry_run, "skip_consolidation": true, "candidates_eligible": candidates.len(),
            "actions": {}, "mutations": 0, "snapshots": 0, "errors": 0}),
    }
}

struct SweepProgress {
    service_resume: bool,
    previous_ids: Option<BTreeSet<Uuid>>,
    candidates: usize,
    pages: usize,
    planned: usize,
    executed: usize,
    mutations: usize,
    snapshots: usize,
    noops: usize,
    skipped: usize,
    errors: usize,
    actions: BTreeMap<String, usize>,
    proposed: BTreeMap<String, usize>,
    narrative: String,
    sample: Vec<Value>,
    error_details: Vec<Value>,
    truncated: bool,
    stop_reason: &'static str,
    dependency_error: Option<String>,
}

impl Default for SweepProgress {
    fn default() -> Self {
        Self {
            service_resume: false,
            previous_ids: None,
            candidates: 0,
            pages: 0,
            planned: 0,
            executed: 0,
            mutations: 0,
            snapshots: 0,
            noops: 0,
            skipped: 0,
            errors: 0,
            actions: BTreeMap::new(),
            proposed: BTreeMap::new(),
            narrative: String::new(),
            sample: Vec::new(),
            error_details: Vec::new(),
            truncated: false,
            stop_reason: "drained",
            dependency_error: None,
        }
    }
}

impl SweepProgress {
    fn restore(&mut self, checkpoint: &Value) {
        let totals = &checkpoint["totals"];
        let count = |key: &str, fallback: &Value| {
            totals[key]
                .as_u64()
                .or_else(|| fallback.as_u64())
                .and_then(|value| usize::try_from(value).ok())
                .unwrap_or_default()
        };
        self.candidates = count("candidates_reviewed", &checkpoint["completed"]);
        self.pages = count("pages", &checkpoint["batch_number"]);
        self.planned = count("planned", &checkpoint["planned"]);
        self.executed = count("executed", &checkpoint["actions"]);
        self.mutations = count("mutations", &checkpoint["mutations"]);
        self.skipped = count("skipped", &checkpoint["skipped_fence"]);
        self.snapshots = count("snapshots", &Value::Null);
        self.noops = count("noops", &Value::Null);
        self.errors = count("errors", &Value::Null);
        if let Some(narrative) = totals["narrative"].as_str().filter(|text| !text.is_empty()) {
            self.narrative = narrative.to_owned();
        }
        self.actions = serde_json::from_value(totals["actions"].clone()).unwrap_or_default();
        self.proposed =
            serde_json::from_value(totals["proposed_actions"].clone()).unwrap_or_default();
        self.sample = totals["action_sample"]
            .as_array()
            .into_iter()
            .flatten()
            .take(SAMPLE)
            .cloned()
            .collect();
        self.error_details = totals["error_details"]
            .as_array()
            .into_iter()
            .flatten()
            .take(SAMPLE)
            .cloned()
            .collect();
    }

    fn out_of_time(&mut self, started: Instant, config: &DreamSweepConfig) -> bool {
        if config
            .max_runtime
            .is_some_and(|limit| started.elapsed() >= limit)
        {
            self.stop_reason = "window_exhausted";
            return true;
        }
        false
    }

    fn result(&self, dry_run: bool, limit: Option<usize>) -> DreamSweepResult {
        let mut summary = json!({
            "dry_run": dry_run, "narrative": self.narrative, "actions": self.actions, "mutations": self.mutations,
            "snapshots": self.snapshots, "errors": self.errors, "noops": self.noops, "skipped": self.skipped,
            "proposed_actions": self.proposed, "error_details": self.error_details, "candidates_reviewed": self.candidates,
            "pages": self.pages, "planner_errors": [],
        });
        let mut plan = json!({"candidate_count": self.candidates, "pages": self.pages,
            "action_counts": self.actions, "planner_errors": [], "action_sample": &self.sample[..self.sample.len().min(SAMPLE)]});
        if dry_run {
            summary["planned_actions"] = json!(self.sample);
            summary["planned_action_count"] = json!(self.planned);
            summary["candidates_truncated"] = json!(self.truncated);
            summary["candidate_limit"] = json!(limit);
            plan["dry_run"] = json!(true);
            plan["actions"] = json!(self.sample);
            plan["action_count"] = json!(self.planned);
            plan["candidates_truncated"] = json!(self.truncated);
            plan["candidate_limit"] = json!(limit);
        }
        DreamSweepResult { summary, plan }
    }

    fn checkpoint(&self, scope: DreamScope, selected: usize) -> Value {
        let mut checkpoint = json!({"phase": "sweep", "scope": scope.key(), "pass_number": 1, "batch_number": self.pages,
            "selected": selected, "completed": self.candidates, "planned": self.planned,
            "actions": self.executed, "mutations": self.mutations, "skipped_fence": self.skipped,
            "remaining": null, "channels": {}, "backlog": {},
            "stop_reason": (selected == 0).then_some(self.stop_reason), "last_dependency_failure": self.dependency_error});
        if self.service_resume {
            checkpoint["totals"] = json!({
                "candidates_reviewed": self.candidates, "pages": self.pages, "planned": self.planned,
                "executed": self.executed, "mutations": self.mutations, "snapshots": self.snapshots,
                "noops": self.noops, "skipped": self.skipped, "errors": self.errors,
                "actions": self.actions, "proposed_actions": self.proposed, "narrative": self.narrative,
                "action_sample": &self.sample[..self.sample.len().min(SAMPLE)], "error_details": self.error_details,
            });
        }
        checkpoint
    }
}
