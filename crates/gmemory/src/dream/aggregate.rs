use std::{
    collections::{BTreeMap, BTreeSet},
    time::{SystemTime, UNIX_EPOCH},
};

use serde_json::json;
use tokio::time::Instant;
use uuid::Uuid;

use super::{
    DreamPlanner, DreamRun, DreamRunRequest, DreamServiceConfig, DreamStore, DreamStoreError,
    DreamSweep, DreamSweepConfig, DreamSweepError, DreamSweepState, RunEnding, report,
    service::{complete_scope, fail_scope},
};

type Scope = Option<Uuid>;

#[derive(Default)]
struct Aggregate<'a> {
    ids: BTreeMap<Scope, Uuid>,
    running: BTreeMap<Scope, DreamSweepState<'a>>,
    finished: BTreeMap<Scope, DreamRun>,
    passes: usize,
}

pub(super) async fn execute<P: DreamPlanner>(
    store: &DreamStore,
    sweep: &DreamSweep<'_, P>,
    parent: &DreamRun,
    request: &DreamRunRequest,
    config: &DreamSweepConfig,
    service: &DreamServiceConfig,
) -> Result<DreamRun, DreamStoreError> {
    let start = Instant::now();
    let elapsed = || {
        config
            .max_runtime
            .is_some_and(|limit| start.elapsed() >= limit)
    };
    let cutoff = parent
        .started_at
        .unwrap_or(parent.created_at)
        .checked_sub(config.redream_after)
        .unwrap_or(UNIX_EPOCH);
    let preview = request.dry_run || request.skip_consolidation;
    if !preview && let Some(digest) = service.platform_truth_digest_hash.as_deref() {
        apply_platform_truth(store, service.current_project_id, digest).await?;
    }
    let foreign_config = DreamSweepConfig {
        truth_digest: None,
        ..config.clone()
    };
    let report_roots = &service.report_roots;
    let mut aggregate = Aggregate::default();
    let mut pending = if preview {
        BTreeSet::new()
    } else {
        aggregate.restore(store, parent).await?
    };
    let mut stop = "drained";
    loop {
        pending.extend(due_scopes(store, cutoff, request.memory_type.as_deref()).await?);
        pending.extend(aggregate.running.keys().copied());
        pending.retain(|scope| !aggregate.finished.contains_key(scope));
        if pending.is_empty() {
            break;
        }
        aggregate.passes += 1;
        for scope in std::mem::take(&mut pending) {
            if elapsed() {
                stop = "window_exhausted";
                break;
            }
            let mut state = match aggregate.running.remove(&scope) {
                Some(state) => state,
                None => {
                    let scoped = DreamRunRequest {
                        project_id: scope,
                        global_only: scope.is_none(),
                        include_global: scope.map(|_| false),
                        ..request.clone()
                    };
                    let id = if let Some(&id) = aggregate.ids.get(&scope) {
                        id
                    } else {
                        let mut options = json!(scoped);
                        options["aggregate_run_id"] = json!(parent.id);
                        let id = store.start_child(scope, request.dry_run, &options).await?;
                        aggregate.ids.insert(scope, id);
                        aggregate.checkpoint(store, parent.id, None).await?;
                        id
                    };
                    let run = store
                        .get(id)
                        .await?
                        .ok_or(DreamStoreError::UnknownRun(id))?;
                    let narrative = report::previous_narrative(store, &run).await;
                    let scope_config = if scope.is_none() || scope == service.current_project_id {
                        config
                    } else {
                        &foreign_config
                    };
                    match sweep
                        .begin_for_service(&run, &scoped.sweep_options(), scope_config, narrative)
                        .await
                    {
                        Ok(state) => state,
                        Err(error) => {
                            let mut run = fail_scope(store, id, &error).await?;
                            report::publish(store, &mut run, report_roots).await;
                            aggregate.finished.insert(scope, run);
                            if dependency_error(&error) {
                                stop = "dependency_failure";
                                break;
                            }
                            continue;
                        }
                    }
                }
            };
            let outcome = loop {
                match sweep.run_unit(&mut state).await {
                    Ok(true) if preview && !elapsed() => continue,
                    outcome => break outcome,
                }
            };
            let id = aggregate.ids[&scope];
            match outcome {
                Ok(true) => {
                    aggregate.running.insert(scope, state);
                }
                Ok(false) => {
                    let mut run = finish_scope(store, sweep, id, state, false).await?;
                    report::publish(store, &mut run, report_roots).await;
                    let exhausted = run.status == "partial";
                    aggregate.finished.insert(scope, run);
                    if exhausted {
                        stop = "window_exhausted";
                        break;
                    }
                }
                Err(error) => {
                    let mut run = fail_scope(store, id, &error).await?;
                    report::publish(store, &mut run, report_roots).await;
                    aggregate.finished.insert(scope, run);
                    if dependency_error(&error) {
                        stop = "dependency_failure";
                        break;
                    }
                }
            }
        }
        aggregate
            .checkpoint(
                store,
                parent.id,
                Some(stop).filter(|reason| *reason != "drained"),
            )
            .await?;
        if stop != "drained" {
            break;
        }
    }
    for (scope, state) in std::mem::take(&mut aggregate.running) {
        let mut run = finish_scope(store, sweep, aggregate.ids[&scope], state, true).await?;
        report::publish(store, &mut run, report_roots).await;
        aggregate.finished.insert(scope, run);
    }
    aggregate.checkpoint(store, parent.id, Some(stop)).await?;
    aggregate.finish(store, parent.id, stop).await
}

fn dependency_error(error: &DreamSweepError) -> bool {
    matches!(
        error,
        DreamSweepError::Store(_) | DreamSweepError::Evidence(_) | DreamSweepError::WorkUnitTimeout
    )
}

async fn finish_scope<P: DreamPlanner>(
    store: &DreamStore,
    sweep: &DreamSweep<'_, P>,
    id: Uuid,
    state: DreamSweepState<'_>,
    partial: bool,
) -> Result<DreamRun, DreamStoreError> {
    match sweep.finalize_for_service(state).await {
        Ok(result) => complete_scope(store, id, result, partial).await,
        Err(error) => fail_scope(store, id, &error).await,
    }
}

async fn due_scopes(
    store: &DreamStore,
    cutoff: SystemTime,
    memory_type: Option<&str>,
) -> Result<Vec<Scope>, DreamStoreError> {
    let rows = store
        .pool
        .get()
        .await?
        .query(
        "SELECT DISTINCT CASE WHEN is_global THEN NULL ELSE project_id END AS scope FROM memories
         WHERE deleted_at IS NULL AND (last_dreamed_at IS NULL OR last_dreamed_at < $1)
           AND (is_global OR project_id IS NOT NULL)
           AND NOT (COALESCE(tags, '[]'::jsonb) @> '[\"review-lesson\"]'::jsonb)
           AND ($2::text IS NULL OR memory_type = $2)
         ORDER BY scope NULLS FIRST",
            &[&cutoff, &memory_type],
        )
        .await?;
    rows.iter()
        .map(|row| row.try_get(0).map_err(Into::into))
        .collect()
}

async fn apply_platform_truth(
    store: &DreamStore,
    current_project: Scope,
    digest: &str,
) -> Result<(), DreamStoreError> {
    store.pool.transaction(None, async |tx| {
        let changed = tx.execute(
            "INSERT INTO memory_dream_truth_state (project_id, digest_hash, updated_at)
             VALUES ('__gobby_platform__', $1, now())
             ON CONFLICT (project_id) DO UPDATE SET digest_hash = EXCLUDED.digest_hash, updated_at = EXCLUDED.updated_at
             WHERE memory_dream_truth_state.digest_hash IS DISTINCT FROM EXCLUDED.digest_hash",
            &[&digest],
        ).await?;
        if changed != 0 {
            tx.execute(
                "UPDATE memories SET last_dreamed_at = NULL, dream_due_version = dream_due_version + 1
                 WHERE deleted_at IS NULL AND last_dreamed_at IS NOT NULL
                   AND (is_global OR (project_id = $1 AND NOT is_global))",
                &[&current_project],
            ).await?;
        }
        Ok::<_, DreamStoreError>(())
    }).await?;
    Ok(())
}

impl Aggregate<'_> {
    async fn restore(
        &mut self,
        store: &DreamStore,
        parent: &DreamRun,
    ) -> Result<BTreeSet<Scope>, DreamStoreError> {
        let mut scopes = BTreeSet::new();
        self.passes = parent
            .checkpoint
            .as_ref()
            .and_then(|checkpoint| checkpoint["pass_number"].as_u64())
            .and_then(|passes| usize::try_from(passes).ok())
            .unwrap_or_default();
        let mut ids = BTreeSet::new();
        if let Some(children) = parent
            .checkpoint
            .as_ref()
            .and_then(|checkpoint| checkpoint["scope_runs"].as_object())
        {
            ids.extend(
                children
                    .values()
                    .filter_map(|id| id.as_str()?.parse::<Uuid>().ok()),
            );
        }
        let linked = store
            .pool
            .get()
            .await?
            .query(
                "SELECT id FROM memory_dream_runs WHERE options ->> 'aggregate_run_id' = $1",
                &[&parent.id.to_string()],
            )
            .await?;
        for row in linked {
            ids.insert(row.try_get(0)?);
        }
        for id in ids {
            let Some(run) = store.get(id).await? else {
                continue;
            };
            let scope = run.project_id;
            let eligible = run.id != parent.id
                && !run.dry_run
                && run.options["aggregate"] != true
                && (run.options["global_only"] == true) == scope.is_none()
                && run.options["include_global"] != true
                && run.options["memory_type"] == parent.options["memory_type"]
                && run.options["skip_consolidation"] != true
                && run.options["full_sweep"].as_bool().unwrap_or(false)
                    == parent.options["full_sweep"].as_bool().unwrap_or(false)
                && run.options["aggregate_run_id"]
                    .as_str()
                    .is_none_or(|owner| owner.parse::<Uuid>().ok() == Some(parent.id));
            if !eligible {
                continue;
            }
            self.ids.insert(scope, id);
            match run.status.as_str() {
                "started" | "interrupted" | "partial" => {
                    if run.status != "started" {
                        store
                            .pool
                            .fenced_transaction(None, async |tx| {
                                tx.execute(
                                    "UPDATE memory_dream_runs SET status = 'started', error = NULL,
                                 completed_at = NULL, updated_at = now()
                             WHERE id = $1 AND status IN ('interrupted', 'partial')",
                                    &[&id],
                                )
                                .await?;
                                Ok::<_, DreamStoreError>(())
                            })
                            .await?;
                    }
                    scopes.insert(scope);
                }
                _ => {
                    self.finished.insert(scope, run);
                }
            }
        }
        Ok(scopes)
    }

    async fn checkpoint(
        &self,
        store: &DreamStore,
        id: Uuid,
        stop: Option<&str>,
    ) -> Result<(), DreamStoreError> {
        let scopes: BTreeMap<_, _> = self
            .ids
            .iter()
            .map(|(scope, run)| (scope_key(*scope), run))
            .collect();
        store
            .save_checkpoint(
                id,
                &json!({
                    "phase": "coordinator",
                    "scope": "all-due",
                    "pass_number": self.passes,
                    "scope_runs": scopes,
                    "stop_reason": stop,
                }),
            )
            .await?
            .ok_or(DreamStoreError::UnknownRun(id))?;
        Ok(())
    }

    async fn finish(
        self,
        store: &DreamStore,
        id: Uuid,
        stop: &str,
    ) -> Result<DreamRun, DreamStoreError> {
        let mut completed = 0;
        let mut failed = 0;
        let mut totals = BTreeMap::<&str, u64>::new();
        let mut action_counts = BTreeMap::<String, u64>::new();
        let mut runs = Vec::new();
        let mut summaries = Vec::new();
        for (scope, run) in self.finished {
            completed += usize::from(run.status == "completed");
            failed += usize::from(run.status == "failed");
            let summary = run.summary.unwrap_or_default();
            for key in [
                "mutations",
                "snapshots",
                "noops",
                "skipped",
                "errors",
                "candidates_reviewed",
                "pages",
            ] {
                let total = totals.entry(key).or_default();
                *total = total.saturating_add(summary[key].as_u64().unwrap_or_default());
            }
            if let Some(counts) = summary["proposed_actions"].as_object() {
                for (action, count) in counts {
                    let total = action_counts.entry(action.clone()).or_default();
                    *total = total.saturating_add(count.as_u64().unwrap_or_default());
                }
            }
            summaries.push(json!({
                "scope": scope_key(scope),
                "run_id": run.id,
                "narrative": summary["narrative"].as_str().unwrap_or_default(),
            }));
            runs.push(json!({
                "project_id": scope, "is_global": scope.is_none(), "run_id": run.id,
                "status": run.status, "success": run.status == "completed", "error": run.error,
                "mutations": summary["mutations"].as_u64().unwrap_or_default(),
                "decision_summary": summary,
            }));
        }
        let ending = if stop != "drained" {
            RunEnding::Partial
        } else if failed > 0 && completed == 0 {
            RunEnding::Failed
        } else {
            RunEnding::Completed
        };
        let mut summary = json!(totals);
        summary["targets"] = json!(runs.len());
        summary["completed"] = json!(completed);
        summary["failed"] = json!(failed);
        summary["passes"] = json!(self.passes);
        summary["stop_reason"] = json!(stop);
        summary["proposed_actions"] = json!(action_counts);
        summary["scope_summaries"] = json!(summaries);
        summary["runs"] = json!(runs);
        store
            .finish_run_with_plan(
                id,
                ending,
                &summary,
                Some(&json!({"aggregate": true})),
                None,
            )
            .await?
            .ok_or(DreamStoreError::UnknownRun(id))
    }
}

fn scope_key(scope: Scope) -> String {
    scope.map_or_else(|| "global".into(), |id| format!("project:{id}"))
}

#[cfg(test)]
mod fence_tests {
    use super::*;
    use crate::fence_tests::{Fixture, PROJECT};

    #[tokio::test]
    async fn restore() {
        let fixture = Fixture::new().await;
        let store = DreamStore::new(fixture.pool.clone());
        let parent = store
            .start_child(None, false, &json!({"aggregate":true}))
            .await
            .unwrap();
        let parent = store.get(parent).await.unwrap().unwrap();
        let child = store
            .start_child(
                Some(PROJECT),
                false,
                &json!({"aggregate_run_id": parent.id}),
            )
            .await
            .unwrap();
        store
            .finish_run(child, RunEnding::Interrupted, &json!({}), None)
            .await
            .unwrap();
        let status = fixture
            .check(
                "SELECT status FROM memory_dream_runs WHERE project_id IS NOT NULL",
                async || {
                    let _ = Aggregate::default().restore(&store, &parent).await;
                },
            )
            .await;
        assert_eq!(status, "started");
    }
}
