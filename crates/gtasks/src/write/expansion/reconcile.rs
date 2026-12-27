//! Matching a second expansion to the tasks of the first by plan section
//! (`tasks/expansion/_reconcile.py`).

use std::collections::{BTreeMap, BTreeSet};

use gobby_core::postgres_pool::Transaction;
use gobby_plans::expansion_runs::ExpansionRun;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{id_map, is_placeholder, items, text};
use crate::write::{WriteError, column};

/// What becomes of an existing leaf that a new spec entry names.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Adopted {
    /// Closed, claimed, committed or escalated: the task and its blockers stay as they are.
    Protected(Uuid),
    Update(Uuid),
}

/// The section matches of one apply, and the report it stores.
pub(super) struct Reconciliation {
    prior: BTreeMap<String, Uuid>,
    report: BTreeMap<&'static str, Vec<Value>>,
}

fn section(item: &Value) -> Option<&str> {
    text(item, "source_section_id")
}

/// True when both specs name the source section of every leaf.
fn matches_by_section(prior: &ExpansionRun, spec: &Value) -> bool {
    let named = |spec: &Value| {
        let tasks = items(spec, "tasks");
        !tasks.is_empty() && tasks.iter().all(|task| section(task).is_some())
    };
    named(spec) && prior.compiled_spec.as_ref().is_some_and(named)
}

/// The holder tasks a run recorded for its placeholder deferrals.
pub(super) fn holders(run: &ExpansionRun) -> BTreeMap<String, Uuid> {
    id_map(recorded(run, "deferral_task_map"))
}

fn recorded<'a>(run: &'a ExpansionRun, key: &str) -> Option<&'a Value> {
    run.checkpoints.as_ref()?.get(key)
}

/// A task that exists and was not closed as moot.
async fn is_live(tx: &Transaction<'_>, task: Uuid) -> Result<bool, WriteError> {
    let row = tx
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM tasks WHERE id = $1
                 AND (closed_at IS NULL OR closed_reason IS DISTINCT FROM 'moot'))",
            &[&task],
        )
        .await?;
    column(&row, 0)
}

/// The phase epic a prior run used, while it is live.
pub(super) async fn reusable_phase(
    tx: &Transaction<'_>,
    prior: &ExpansionRun,
    phase: &str,
) -> Result<Option<Uuid>, WriteError> {
    match id_map(recorded(prior, "phase_parent_map")).get(phase) {
        Some(task) if is_live(tx, *task).await? => Ok(Some(*task)),
        _ => Ok(None),
    }
}

impl Reconciliation {
    /// Indexes the live leaves of `prior` and reports the sections `spec` dropped. `None` when a
    /// leaf of either spec names no section.
    pub(super) async fn prepare(
        tx: &Transaction<'_>,
        prior_run: &ExpansionRun,
        spec: &Value,
    ) -> Result<Option<Self>, WriteError> {
        let Some(prior_spec) = prior_run
            .compiled_spec
            .as_ref()
            .filter(|_| matches_by_section(prior_run, spec))
        else {
            return Ok(None);
        };
        let mapping = id_map(prior_run.task_id_map.as_ref());
        let mut prior = BTreeMap::new();
        for item in items(prior_spec, "tasks") {
            let task = text(item, "id").and_then(|id| mapping.get(id));
            if let (Some(section), Some(task)) = (section(item), task)
                && is_live(tx, *task).await?
            {
                prior.insert(section.to_owned(), *task);
            }
        }
        let kept: BTreeSet<&str> = items(spec, "tasks").iter().filter_map(section).collect();
        let placeholders: BTreeSet<&str> = items(spec, "deferrals")
            .iter()
            .filter(|deferral| is_placeholder(deferral))
            .filter_map(|deferral| text(deferral, "section_id"))
            .collect();
        let mut plan = Self {
            prior,
            report: BTreeMap::new(),
        };
        let dropped: Vec<_> = plan
            .prior
            .iter()
            .filter(|(section, _)| !kept.contains(section.as_str()))
            .map(|(section, task)| (section.clone(), *task))
            .collect();
        for (section, task) in dropped {
            plan.record("removed", &section, task);
        }
        for (section, task) in holders(prior_run) {
            if !placeholders.contains(section.as_str()) && is_live(tx, task).await? {
                plan.record("removed", &section, task);
            }
        }
        Ok(Some(plan))
    }

    fn record(&mut self, list: &'static str, section: &str, task: Uuid) {
        let row = json!({"section_id": section, "task_id": task});
        self.report.entry(list).or_default().push(row);
    }

    /// Records what became of a spec entry's leaf.
    pub(super) fn record_leaf(&mut self, list: &'static str, item: &Value, task: Uuid) {
        if let Some(section) = section(item) {
            self.record(list, section, task);
        }
    }

    pub(super) fn record_skipped_edge(&mut self, item: &Value, task: Uuid, depends_on: Uuid) {
        if let Some(section) = section(item) {
            self.report
                .entry("skipped_edges")
                .or_default()
                .push(json!({"section_id": section, "task_id": task, "depends_on": depends_on}));
        }
    }

    /// The existing leaves that `tasks` name, for one ordered lock before the first [`Self::adopt`].
    pub(super) fn prior_leaves(&self, tasks: &[Value]) -> Vec<String> {
        let leaves = tasks
            .iter()
            .filter_map(|item| self.prior.get(section(item)?));
        leaves.map(Uuid::to_string).collect()
    }

    /// Decides the fate of a spec entry's existing leaf from its locked row.
    /// This needs Read Committed, which the pool always opens: a snapshot would predate a claim
    /// or close that committed during the wait.
    pub(super) async fn adopt(
        &mut self,
        tx: &Transaction<'_>,
        item: &Value,
    ) -> Result<Option<Adopted>, WriteError> {
        let Some(task) = section(item).and_then(|section| self.prior.get(section).copied()) else {
            return Ok(None);
        };
        let Some(row) = tx
            .query_opt(
                "SELECT closed_at IS NOT NULL, closed_reason,
                        CASE WHEN claimed_by_session_id IS NOT NULL THEN 'claimed'
                             WHEN COALESCE(commits::jsonb, '[]'::jsonb) <> '[]'::jsonb
                               OR closed_commit_sha IS NOT NULL THEN 'linked_commits'
                             WHEN escalated_at IS NOT NULL THEN 'escalated' END
                 FROM tasks WHERE id = $1 FOR UPDATE",
                &[&task],
            )
            .await?
        else {
            return Ok(None);
        };
        if column(&row, 0)? {
            if column::<Option<String>>(&row, 1)?.as_deref() == Some("moot") {
                return Ok(None);
            }
            self.record_leaf("preserved", item, task);
            return Ok(Some(Adopted::Protected(task)));
        }
        let Some(reason) = column::<Option<String>>(&row, 2)? else {
            return Ok(Some(Adopted::Update(task)));
        };
        self.report
            .entry("untouched")
            .or_default()
            .push(json!({"section_id": section(item), "task_id": task, "reason": reason}));
        Ok(Some(Adopted::Protected(task)))
    }

    pub(super) fn checkpoint(&self) -> Value {
        let list = |name| self.report.get(name).cloned().unwrap_or_default();
        json!({
            "preserved": list("preserved"),
            "reused": list("reused"),
            "created": list("created"),
            "removed": list("removed"),
            "untouched": list("untouched"),
            "skipped_edges": list("skipped_edges"),
        })
    }
}
