//! Evaluate coverage from a project's task tree and a parsed plan.

mod artifact;
mod manifest;
mod matrix;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::LazyLock;

use chrono::{SecondsFormat, Utc};
use gobby_core::json::{Json, PYTHON, Style, dumps};
use gobby_core::postgres_pool::{Transaction, TransactionError};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::document::{
    PlanAcceptanceItem, PlanArtifactKind, PlanSection, PlanSectionDetail, PlanSectionDetails,
};
use crate::registry::PlanRecord;
use crate::structure_errors::structural_errors;
use crate::validation::{PlanStructure, parse_implementation_draft};

use artifact::artifact_referenced;
pub use manifest::{ManifestError, write_coverage_manifest};
#[cfg(unix)]
pub use manifest::{publish_coverage, publish_coverage_from_checkout, remove_coverage};
pub use matrix::{MatrixError, coverage_scalar_text, evaluate_coverage_matrix};

static COVERS: LazyLock<Regex> = LazyLock::new(|| {
    let id = r"(?:\d+[a-z]?|[A-Z]+[0-9]+[a-z]?)(?:\.(?:\d+[a-z]?|[A-Z]+[0-9]+[a-z]?))*";
    Regex::new(&format!(r"^covers:([A-Za-z0-9._-]+):({id}):({id})$"))
        .expect("valid coverage label grammar")
});

#[derive(Debug, Deserialize, Serialize)]
pub struct CoverageTask {
    reference: String,
    labels: Vec<String>,
    criteria: String,
    state: String,
    parent: Option<String>,
    path: Option<String>,
    dependencies: Vec<String>,
    close_reason: Option<String>,
}

/// Read the data used for coverage and deferral validation from one project snapshot.
pub async fn coverage_tasks(
    tx: &Transaction<'_>,
    project: Uuid,
) -> Result<Vec<CoverageTask>, TransactionError> {
    let rows = tx
        .query(
            "WITH refs AS (
                 SELECT *, COALESCE('#' || seq_num::text, id::text) AS ref
                   FROM tasks WHERE project_id = $1
             )
             SELECT task.ref, COALESCE(task.labels, '[]'::jsonb),
                    COALESCE(NULLIF(task.validation_criteria, ''), task.description, ''),
                    CASE WHEN task.closed_at IS NOT NULL THEN 'closed'
                         WHEN task.escalated_at IS NOT NULL OR task.is_escalated THEN 'escalated'
                         WHEN task.hold_state IN ('needs_human', 'deferred') THEN task.hold_state
                         WHEN task.labels ? 'awaiting-human-review' THEN 'needs_human'
                         WHEN task.blocked_by_merge OR EXISTS (
                             SELECT 1 FROM task_dependencies d JOIN tasks peer ON peer.id = d.depends_on
                             WHERE d.task_id = task.id AND d.dep_type = 'blocks' AND peer.closed_at IS NULL
                         ) THEN 'blocked'
                         WHEN task.claimed_by_session_id IS NOT NULL THEN 'in_progress'
                         ELSE 'open' END,
                    parent.ref, task.path_cache,
                    ARRAY(SELECT peer.ref FROM task_dependencies d JOIN refs peer ON peer.id = d.depends_on
                          WHERE d.task_id = task.id AND d.dep_type = 'blocks' ORDER BY peer.ref),
                    task.closed_reason
               FROM refs task LEFT JOIN refs parent ON parent.id = task.parent_task_id
              ORDER BY task.created_at ASC, task.priority ASC, task.id ASC",
            &[&project],
        )
        .await?;
    rows.into_iter()
        .map(|row| {
            let labels: Value = row.try_get(1)?;
            Ok(CoverageTask {
                reference: row.try_get(0)?,
                labels: labels
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect(),
                criteria: row.try_get(2)?,
                state: row.try_get(3)?,
                parent: row.try_get(4)?,
                path: row.try_get(5)?,
                dependencies: row.try_get(6)?,
                close_reason: row.try_get(7)?,
            })
        })
        .collect()
}

impl CoverageTask {
    fn abandoned(&self) -> bool {
        self.state == "closed" && self.close_reason.as_deref() == Some("moot")
    }

    fn hash_fields(&self) -> Value {
        json!({
            "ref": self.reference, "labels": self.labels, "validation_criteria": self.criteria,
            "state": self.state, "parent_ref": self.parent, "path_cache": self.path,
            "dependencies": self.dependencies,
        })
    }
}

fn normalize_task(reference: &str) -> String {
    let reference = reference.trim();
    if !reference.is_empty() && reference.chars().all(|character| character.is_numeric()) {
        format!("#{reference}")
    } else {
        reference.to_owned()
    }
}

fn scoped_tasks<'a>(tasks: &'a [CoverageTask], scope: &CoverageScope<'_>) -> Vec<&'a CoverageTask> {
    let root = normalize_task(scope.root_task_ref);
    let key = root.trim_start_matches('#');
    let prefix = format!("{key}.");
    let mut children: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let mut included = BTreeSet::new();
    for task in tasks {
        if let Some(parent) = &task.parent {
            children.entry(parent).or_default().push(&task.reference);
        }
        if task.reference.trim_start_matches('#') == key
            || task
                .path
                .as_ref()
                .is_some_and(|path| path == key || path.starts_with(&prefix))
        {
            included.insert(task.reference.as_str());
        }
    }
    let mut frontier: Vec<_> = included.iter().copied().collect();
    while let Some(parent) = frontier.pop() {
        for child in children.get(parent).into_iter().flatten() {
            if included.insert(*child) {
                frontier.push(*child);
            }
        }
    }
    tasks
        .iter()
        .filter(|task| {
            included.contains(task.reference.as_str())
                || task.labels.iter().any(|label| {
                    COVERS
                        .captures(label)
                        .is_some_and(|parts| parts[1] == *scope.plan_id)
                })
        })
        .collect()
}

fn hash(value: &Value) -> String {
    let style = Style {
        sort_keys: true,
        ..PYTHON
    };
    let encoded = dumps(&Json::from(value), style).expect("ordinary plan coverage JSON");
    hex::encode(Sha256::digest(encoded))
}

/// Evaluate the DB-backed coverage shape shared by the registry and expansion.
pub fn evaluate_coverage(
    plan: &PlanStructure<'_>,
    record: &PlanRecord,
    tasks: &[CoverageTask],
) -> Value {
    evaluate_database(
        &plan.details.sections,
        &plan.sections,
        &CoverageScope {
            plan_id: &record.plan_id,
            plan_hash: record.plan_hash.as_deref(),
            root_task_ref: &record.root_task_ref,
            project_id: &record.project_id.to_string(),
        },
        tasks,
    )
}

/// The plan identity and project scope shared by registry and standalone coverage.
pub struct CoverageScope<'a> {
    pub plan_id: &'a str,
    pub plan_hash: Option<&'a str>,
    pub root_task_ref: &'a str,
    pub project_id: &'a str,
}

/// The draft plan data used by both coverage modes.
pub struct CoveragePlan<'a> {
    pub source_hash: String,
    sections: Vec<PlanSection<'a>>,
    details: PlanSectionDetails<'a>,
}

/// Parse coverage details in draft mode, which permits plans without deliverables.
pub fn parse_coverage_plan<'a>(
    path: &'a Path,
    bytes: &'a [u8],
) -> Result<CoveragePlan<'a>, String> {
    let draft = parse_implementation_draft(path, bytes, None)
        .map_err(|errors| structural_errors(path, &errors).join("\n"))?;
    Ok(CoveragePlan {
        source_hash: draft.source_hash,
        sections: draft.sections,
        details: draft.details,
    })
}

pub fn evaluate_coverage_snapshot(
    plan: &CoveragePlan<'_>,
    scope: &CoverageScope<'_>,
    tasks: &[CoverageTask],
) -> Value {
    evaluate_database(&plan.details.sections, &plan.sections, scope, tasks)
}

fn evaluate_database(
    details: &[PlanSectionDetail<'_>],
    sections: &[PlanSection<'_>],
    scope: &CoverageScope<'_>,
    tasks: &[CoverageTask],
) -> Value {
    let scoped = scoped_tasks(tasks, scope);
    let store: BTreeMap<&str, &CoverageTask> = tasks
        .iter()
        .map(|task| (task.reference.as_str(), task))
        .collect();
    let mut hash_order = scoped.clone();
    hash_order.sort_by(|left, right| left.reference.cmp(&right.reference));
    let source = hash(&Value::Array(
        hash_order
            .into_iter()
            .map(CoverageTask::hash_fields)
            .collect(),
    ));
    let items: BTreeMap<_, _> = details
        .iter()
        .map(|section| (section.section_id, acceptance(section)))
        .collect();
    let labels = scoped
        .iter()
        .copied()
        .filter(|task| !task.abandoned())
        .flat_map(|task| {
            task.labels
                .iter()
                .filter(|label| label.starts_with("covers:"))
                .map(move |label| (task, label))
        });
    let mut by_item: BTreeMap<(&str, &str), Vec<&CoverageTask>> = BTreeMap::new();
    let mut invalid = Vec::new();
    for (task, label) in labels {
        let Some(parts) = COVERS.captures(label) else {
            invalid.push(invalid_label(
                task,
                "<invalid-covers-label>",
                label,
                label,
                &format!("invalid covers label: '{label}'"),
            ));
            continue;
        };
        let plan_id = parts.get(1).expect("plan capture").as_str();
        if plan_id != scope.plan_id {
            continue;
        }
        let section = parts.get(2).expect("section capture").as_str();
        let item = parts.get(3).expect("item capture").as_str();
        if !sections.iter().any(|entry| entry.section_id == section) {
            invalid.push(invalid_label(
                task,
                section,
                item,
                label,
                &format!("section '{section}' is not present in plan '{plan_id}'"),
            ));
        } else if !items
            .get(section)
            .is_some_and(|items| items.iter().any(|entry| entry.item_id == item))
        {
            invalid.push(invalid_label(
                task,
                section,
                item,
                label,
                &format!("item '{item}' is not present in section '{section}'"),
            ));
        } else {
            by_item.entry((section, item)).or_default().push(task);
        }
    }
    let mut rows = Vec::new();
    for section in details {
        for item in &items[section.section_id] {
            let tasks = by_item
                .get(&(section.section_id, item.item_id))
                .map_or(&[][..], Vec::as_slice);
            rows.push(evaluate_item(section, item, tasks, &store, scope));
        }
    }
    rows.extend(invalid);
    json!({
        "header": {
            "plan_id": scope.plan_id, "plan_hash": scope.plan_hash,
            "root_task_ref": scope.root_task_ref, "project_id": scope.project_id,
            "generated_at": Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
            "task_tree_source": "db", "task_tree_source_hash": source,
            "evidence_summary": [], "evidence": []
        },
        "rows": rows,
    })
}

fn acceptance<'a>(section: &'a PlanSectionDetail<'a>) -> Vec<PlanAcceptanceItem<'a>> {
    if let Some(deferral) = &section.deferral {
        return deferral
            .original_acceptance_ids
            .iter()
            .map(|id| PlanAcceptanceItem {
                item_id: id,
                prose: id.clone(),
                artifact_kind: PlanArtifactKind::Behavior,
                artifact_ref: id.clone(),
                source_line: 0,
            })
            .collect();
    }
    section
        .acceptance_items
        .iter()
        .map(|item| PlanAcceptanceItem {
            item_id: item.item_id,
            prose: item.prose.clone(),
            artifact_kind: item.artifact_kind,
            artifact_ref: item.artifact_ref.clone(),
            source_line: item.source_line,
        })
        .collect()
}

fn invalid_label(
    task: &CoverageTask,
    section: &str,
    item: &str,
    label: &str,
    detail: &str,
) -> Value {
    json!({
        "section_id": section, "item_id": item, "plan_node_hash": "", "status": "invalid",
        "leaves": [{
            "leaf_task_ref": task.reference,
            "validation_criteria_snippet": detail,
            "matched_artifact_ref": label
        }],
        "deferral_target": null, "detail": ""
    })
}

fn evaluate_item(
    section: &PlanSectionDetail<'_>,
    item: &PlanAcceptanceItem<'_>,
    covering: &[&CoverageTask],
    store: &BTreeMap<&str, &CoverageTask>,
    scope: &CoverageScope<'_>,
) -> Value {
    let mut covered = Vec::new();
    let mut invalid = Vec::new();
    for task in covering {
        let criteria = task
            .criteria
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let snippet = if criteria.chars().count() <= 160 {
            criteria
        } else {
            criteria.chars().take(159).chain("...".chars()).collect()
        };
        let leaf = json!({
            "leaf_task_ref": task.reference, "validation_criteria_snippet": snippet,
            "matched_artifact_ref": item.artifact_ref
        });
        if artifact_referenced(item, &task.criteria) {
            covered.push(leaf);
        } else {
            invalid.push(leaf);
        }
    }
    let mut leaves = Vec::new();
    let (status, target, detail) = if !covered.is_empty() {
        leaves = covered;
        ("covered", None, String::new())
    } else if !invalid.is_empty() {
        leaves = invalid;
        ("invalid", None, String::new())
    } else if section.deferral.is_some() {
        evaluate_deferral(section, store, scope)
    } else {
        ("missing", None, String::new())
    };
    json!({
        "section_id": section.section_id, "item_id": item.item_id,
        "plan_node_hash": plan_node_hash(section, item), "status": status,
        "leaves": leaves, "deferral_target": target, "detail": detail,
    })
}

fn plan_node_hash(section: &PlanSectionDetail<'_>, item: &PlanAcceptanceItem<'_>) -> String {
    let artifact_kind = match item.artifact_kind {
        PlanArtifactKind::File => "file",
        PlanArtifactKind::Symbol => "symbol",
        PlanArtifactKind::Test => "test",
        PlanArtifactKind::Behavior => "behavior",
    };
    hash(&json!({
        "section_id": section.section_id, "item_id": item.item_id, "prose": item.prose,
        "artifact_kind": artifact_kind, "artifact_ref": item.artifact_ref,
    }))
}

fn evaluate_deferral(
    section: &PlanSectionDetail<'_>,
    store: &BTreeMap<&str, &CoverageTask>,
    scope: &CoverageScope<'_>,
) -> (&'static str, Option<String>, String) {
    let deferral = section.deferral.as_ref().expect("a deferred section");
    let mut target = normalize_task(&deferral.task_ref);
    let provenance = format!("deferred-from:{}:{}", scope.plan_id, section.section_id);
    let placeholder = !target.strip_prefix('#').is_some_and(|suffix| {
        !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit())
    });
    if !store.contains_key(target.as_str()) && placeholder {
        let mut matches = store
            .values()
            .filter(|task| task.labels.contains(&provenance));
        if let Some(task) = matches.next()
            && matches.next().is_none()
        {
            target.clone_from(&task.reference);
        }
    }
    let Some(task) = store.get(target.as_str()) else {
        return ("invalid", Some(target), "task is missing".into());
    };
    let refusal = if task.state == "closed" && task.close_reason.as_deref() != Some("done") {
        Some(format!(
            "task has non-active state 'closed' with close reason '{}'",
            task.close_reason.as_deref().unwrap_or("")
        ))
    } else if !task.labels.contains(&provenance) {
        Some(format!("task labels do not include '{provenance}'"))
    } else if let Some(item) = acceptance(section)
        .into_iter()
        .find(|item| !artifact_referenced(item, &task.criteria))
    {
        Some(format!(
            "task validation criteria do not duplicate artifact '{}'",
            item.artifact_ref
        ))
    } else if deferral.reason.trim().is_empty() || deferral.owner.trim().is_empty() {
        Some("deferral reason and owner are required".into())
    } else {
        let root = normalize_task(scope.root_task_ref);
        let reachable = dependency_closure(&root, store);
        let out_of_scope = format!("out-of-scope-for:{root}");
        let cited = task
            .labels
            .iter()
            .filter_map(|label| label.strip_prefix("cited-parent:"))
            .map(normalize_task)
            .any(|parent| {
                !reachable.contains(parent.as_str())
                    && store.get(parent.as_str()).is_some_and(|task| {
                        task.state != "closed" && task.labels.contains(&out_of_scope)
                    })
            });
        (!reachable.contains(target.as_str()) && !cited).then(|| {
            "task is neither a recovery epic dependency nor a valid cited-parent deferral".into()
        })
    };
    if let Some(refusal) = refusal {
        ("invalid", Some(target), refusal)
    } else {
        ("deferred", Some(target), "deferral is valid".into())
    }
}

fn dependency_closure<'a>(
    root: &str,
    store: &BTreeMap<&str, &'a CoverageTask>,
) -> BTreeSet<&'a str> {
    let mut seen = BTreeSet::new();
    let mut pending: Vec<_> = store
        .get(root)
        .into_iter()
        .flat_map(|task| &task.dependencies)
        .collect();
    while let Some(reference) = pending.pop() {
        if seen.insert(reference.as_str())
            && let Some(task) = store.get(reference.as_str())
        {
            pending.extend(&task.dependencies);
        }
    }
    seen
}
