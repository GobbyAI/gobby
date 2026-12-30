//! Plan coverage for the QA of an expansion run (`tasks/expansion_qa_coverage.py`).
//!
//! Differences from Python: the plan must lie in the checkout's plan folder with no symlink on its
//! path, the project must be the run's, and a caller of another or of no project is refused.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use gobby_core::postgres_pool::{Pool, Transaction};
use gobby_plans::coverage::{coverage_tasks, evaluate_coverage, publish_coverage};
use gobby_plans::expansion_runs::{self, ExpansionRun};
use gobby_plans::guarded_files::PlanFolder;
use gobby_plans::registry::{PlanReadError, PlanRecord, get_plan};
use gobby_plans::structure_errors::structural_errors;
use gobby_plans::validation::validate_implementation_structure;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::{ExpansionApply, reference};
use crate::git::{lexical_normal, require_root_in};
use crate::refs::resolve_mcp_task_reference_with;
use crate::targets::CheckoutRefusal;
use crate::write::annotations::set_artifacts_in;
use crate::write::{WriteError, column};

/// The tool's arguments. An absent plan argument comes from the plan registered for the run.
pub(crate) struct QaRequest<'a> {
    pub run_id: Uuid,
    pub plan_path: Option<&'a str>,
    pub plan_id: Option<&'a str>,
    pub plan_hash: Option<&'a str>,
    pub root_task: Option<&'a str>,
    pub project_id: Option<&'a str>,
    pub regenerate: bool,
    /// The caller's verified project. `None` only for a daemon-owned call.
    pub caller_project: Option<&'a str>,
    pub machine: Option<&'a str>,
    pub max_plan_bytes: u64,
}

/// The artifact columns of the root task that this pass reads.
#[derive(Default)]
struct Artifacts {
    checkout: Option<String>,
    plan_hash: Option<String>,
    base_commit: Option<String>,
}

fn invalid(error: impl std::fmt::Display) -> WriteError {
    WriteError::Invalid(error.to_string())
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, WriteError> + Send + 'static,
) -> Result<T, WriteError> {
    tokio::task::spawn_blocking(work).await.map_err(invalid)?
}

/// `_bound_plan_for_run`: the one active plan registered for the nearest covered ancestor.
async fn bound_plan(tx: &Transaction<'_>, run: &ExpansionRun) -> Result<PlanRecord, WriteError> {
    let mut covering: Vec<PlanRecord> = tx
        .query_as(
            "WITH RECURSIVE ancestry(id, parent_task_id, depth, seen) AS (
                 SELECT id, parent_task_id, 0, ARRAY[id] FROM tasks WHERE id = $1
                 UNION ALL
                 SELECT t.id, t.parent_task_id, a.depth + 1, a.seen || t.id
                 FROM ancestry a JOIN tasks t ON t.id = a.parent_task_id
                 WHERE NOT t.id = ANY(a.seen)
             ), covering AS (
                 SELECT p.id, a.depth
                 FROM ancestry a
                 JOIN tasks t ON t.id = a.id
                 JOIN plans p ON p.project_id = $2 AND p.state = 'active'
                  AND btrim(p.root_task_ref)
                      IN (t.id::text, t.seq_num::text, '#' || t.seq_num, t.path_cache)
             )
             SELECT p.* FROM plans p JOIN covering c ON c.id = p.id
             WHERE c.depth = (SELECT min(depth) FROM covering)
             ORDER BY p.updated_at DESC, p.plan_id",
            &[&run.parent_task_id, &run.project_id],
        )
        .await?;
    if covering.len() > 1 {
        let row = tx
            .query_one(
                "SELECT seq_num FROM tasks WHERE id = $1",
                &[&run.parent_task_id],
            )
            .await?;
        let paths: Vec<String> = covering
            .iter()
            .map(|plan| format!("'{}'", plan.plan_path))
            .collect();
        return Err(WriteError::Invalid(format!(
            "Task {} is covered by multiple active registered plans: {}. Archive the conflicting \
             registration before expansion.",
            reference(run.parent_task_id, column(&row, 0)?),
            paths.join(", ")
        )));
    }
    let run_id = run.id;
    let plan = covering.pop().ok_or_else(|| {
        invalid(format!(
            "Expansion run {run_id} is not bound to an active registered plan"
        ))
    })?;
    if let Some(file) = &run.plan_file
        && lexical_normal(Path::new(file)) != lexical_normal(Path::new(&plan.plan_path))
    {
        return Err(WriteError::Invalid(format!(
            "Expansion run {run_id} is bound to plan '{file}', but the active registered plan is \
             '{}'",
            plan.plan_path
        )));
    }
    if plan.plan_hash.as_deref().is_none_or(str::is_empty) {
        return Err(WriteError::Invalid(format!(
            "Active registered plan '{}' has no plan hash",
            plan.plan_id
        )));
    }
    Ok(plan)
}

/// `_resolve_root_task`: the named root, else the run's parent.
async fn root_task(
    tx: &Transaction<'_>,
    root: &str,
    run: &ExpansionRun,
) -> Result<Uuid, WriteError> {
    let found = resolve_mcp_task_reference_with(
        tx,
        |tx, statement, params| Box::pin(tx.query(statement, params)),
        root,
        Some(&run.project_id.to_string()),
    )
    .await?;
    match found {
        Ok(id) => Uuid::parse_str(&id).map_err(invalid),
        Err(_) => Ok(run.parent_task_id),
    }
}

async fn artifacts(tx: &Transaction<'_>, task: Uuid) -> Result<Artifacts, WriteError> {
    let row = tx
        .query_opt(
            "SELECT COALESCE(NULLIF(worktree_path, ''), NULLIF(clone_path, '')),
                    NULLIF(plan_file_hash, ''), base_commit_sha
             FROM task_artifacts WHERE task_id = $1",
            &[&task],
        )
        .await?;
    let Some(row) = row else {
        return Ok(Artifacts::default());
    };
    Ok(Artifacts {
        checkout: column(&row, 0)?,
        plan_hash: column(&row, 1)?,
        base_commit: column(&row, 2)?,
    })
}

/// The caller machine's primary checkout of `project`.
async fn primary_root(
    tx: &Transaction<'_>,
    project: &str,
    machine: Option<&str>,
) -> Result<String, WriteError> {
    let unresolved = |error| WriteError::Checkout(CheckoutRefusal::Unresolved(error));
    let machine = machine.ok_or_else(|| {
        unresolved("the caller has no machine_id for project checkout".to_owned())
    })?;
    require_root_in(tx, project, machine)
        .await?
        .map_err(|error| unresolved(error.message(project, machine)))
}

/// Stores the QA result and returns the run's status. Drift also fails a run that is still active.
async fn save(
    tx: &Transaction<'_>,
    run: Uuid,
    result: &Value,
    failure: Option<&str>,
) -> Result<String, WriteError> {
    let row = tx
        .query_one(
            "UPDATE expansion_runs SET qa_result_json = $2, updated_at = NOW()
             WHERE id = $1 RETURNING status",
            &[&run, &result],
        )
        .await?;
    let Some(error) = failure else {
        return column(&row, 0);
    };
    tx.execute(
        "UPDATE expansion_runs SET status = 'failed', error = $2, completed_at = NOW()
         WHERE id = $1 AND status IN ('pending', 'running', 'compiled', 'applying')",
        &[&run, &error],
    )
    .await?;
    Ok("failed".to_owned())
}

/// Python's report shape: evidence sits on each row, and this pass never supplies any.
fn report(mut payload: Value) -> Value {
    if let Some(header) = payload["header"].as_object_mut() {
        header.remove("evidence");
    }
    for row in payload["rows"].as_array_mut().into_iter().flatten() {
        row["evidence"] = json!([]);
    }
    payload
}

fn failures(report: &Value) -> Vec<Value> {
    report["rows"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let status = row["status"]
                .as_str()
                .filter(|status| matches!(*status, "missing" | "invalid"))?;
            let detail = row["detail"]
                .as_str()
                .filter(|detail| !detail.is_empty())
                .map_or_else(|| format!("coverage status {status}"), str::to_owned);
            let leaves: Vec<&Value> = row["leaves"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|leaf| &leaf["leaf_task_ref"])
                .collect();
            Some(json!({
                "section_id": row["section_id"], "item_id": row["item_id"], "status": status,
                "detail": detail, "leaves": leaves,
            }))
        })
        .collect()
}

/// Checks the plan coverage of a run, publishes the manifest and stores the result with the
/// artifact pointers of the root task. `None` when the run does not exist.
pub(crate) async fn qa_coverage(
    pool: &Pool,
    request: &QaRequest<'_>,
) -> Result<Option<Value>, WriteError> {
    let run = pool
        .transaction(None, async |tx| {
            expansion_runs::get(tx, request.run_id).await
        })
        .await?;
    let Some(run) = run else {
        return Ok(None);
    };
    let given = request.project_id.filter(|project| !project.is_empty());
    for project in [request.caller_project, given].into_iter().flatten() {
        if Uuid::parse_str(project) != Ok(run.project_id) {
            return Err(WriteError::Invalid(format!(
                "Expansion run {} does not belong to project {project}",
                run.id
            )));
        }
    }
    pool.fenced_transaction(Some(&ExpansionApply(run.parent_task_id)), async |tx| {
        coverage_in(tx, &run, request).await
    })
    .await
    .map(Some)
}

async fn coverage_in(
    tx: &Transaction<'_>,
    run: &ExpansionRun,
    request: &QaRequest<'_>,
) -> Result<Value, WriteError> {
    let given =
        |argument: Option<&str>| argument.filter(|text| !text.is_empty()).map(str::to_owned);
    let mut plan_path = given(request.plan_path);
    let mut plan_id = given(request.plan_id);
    let mut plan_hash = given(request.plan_hash);
    let mut root = given(request.root_task);
    let project_given = given(request.project_id);
    if [&plan_path, &plan_id, &plan_hash, &root, &project_given]
        .into_iter()
        .any(Option::is_none)
    {
        let bound = bound_plan(tx, run).await?;
        plan_path = plan_path.or(Some(bound.plan_path));
        plan_id = plan_id.or(Some(bound.plan_id));
        plan_hash = plan_hash.or(bound.plan_hash);
        root = root.or(Some(bound.root_task_ref));
    }
    let plan_path = plan_path.unwrap_or_default();
    let plan_id = plan_id.unwrap_or_default();
    let plan_hash = plan_hash.unwrap_or_default();
    // The registry stores the root without its '#', and the manifest identity compares spellings.
    let root = root.unwrap_or_default();
    let root = root.trim();
    let root = root.strip_prefix('#').unwrap_or(root).to_owned();
    let project = run.project_id.to_string();

    let task = root_task(tx, &root, run).await?;
    let artifacts = artifacts(tx, task).await?;
    let checkout = match artifacts.checkout {
        Some(path) => path,
        None => primary_root(tx, &project, request.machine).await?,
    };
    let (folder, path, bytes) = blocking({
        let (project, plan_path) = (project.clone(), plan_path.clone());
        let max_plan_bytes = request.max_plan_bytes;
        move || {
            let folder =
                PlanFolder::open_with_limit(PathBuf::from(checkout), &project, max_plan_bytes)
                    .map_err(invalid)?;
            let path = folder.relative(Path::new(&plan_path)).map_err(invalid)?;
            let bytes = folder.read(&path).map_err(invalid)?;
            Ok((Arc::new(folder), path, bytes))
        }
    })
    .await?;
    let actual: String = Sha256::digest(&bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();

    // A registration decides once it exists; the artifact pointer only governs unregistered plans.
    let registered = get_plan(tx, &plan_id, Some(run.project_id))
        .await
        .map_err(|error| match error {
            PlanReadError::Database(error) => WriteError::Transaction(error),
            blank @ PlanReadError::BlankRef => invalid(blank),
        })?
        .filter(|plan| {
            plan.state == "active"
                && folder
                    .relative(Path::new(&plan.plan_path))
                    .is_ok_and(|registered| registered == path)
        })
        .and_then(|plan| plan.plan_hash)
        .filter(|hash| !hash.is_empty());
    let expected = registered
        .or(artifacts.plan_hash)
        .unwrap_or_else(|| plan_hash.clone());
    if actual != expected || plan_hash != expected {
        return drift(tx, run.id, &expected, &plan_hash, &actual).await;
    }

    let tasks = coverage_tasks(tx, run.project_id).await?;
    let absolute = folder.absolute(&path);
    let record = PlanRecord {
        id: Uuid::nil(),
        project_id: run.project_id,
        plan_id: plan_id.clone(),
        plan_path: plan_path.clone(),
        plan_hash: Some(actual.clone()),
        plan_kind: "implementation".to_owned(),
        state: "active".to_owned(),
        root_task_ref: root.clone(),
        created_at: run.created_at,
        updated_at: run.updated_at,
        archived_at: None,
    };
    let (coverage, manifest) = blocking({
        let (absolute, regenerate) = (absolute.clone(), request.regenerate);
        move || {
            let structure = validate_implementation_structure(&absolute, &bytes, None)
                .map_err(|errors| invalid(structural_errors(&absolute, &errors).join("; ")))?;
            let payload = evaluate_coverage(&structure, &record, &tasks);
            let coverage = report(payload.clone());
            let manifest = publish_coverage(&folder, &path, &bytes, &record, payload, regenerate)
                .map_err(invalid)?;
            let manifest = folder.relative(&manifest).map_err(invalid)?;
            Ok((coverage, PlanFolder::stored_path(&manifest)))
        }
    })
    .await?;

    let failures = failures(&coverage);
    let passed = failures.is_empty();
    let result = json!({
        "passed": passed,
        "manifest_path": manifest,
        "coverage": coverage,
        "failures": failures,
        "scope": {
            "plan_path": absolute, "plan_id": plan_id, "plan_hash": actual, "root_task": root,
            "project_id": project, "task_tree": "db",
        },
        "artifacts": {
            "task_id": task, "plan_file_path": plan_path, "plan_file_hash": actual,
            "base_commit_sha": artifacts.base_commit, "expansion_run_id": run.id,
        },
    });
    // Last, so no task row is locked while the plan is evaluated and the manifest written.
    let fields = Map::from_iter([
        ("plan_file_path".to_owned(), json!(plan_path)),
        ("plan_file_hash".to_owned(), json!(actual)),
        ("expansion_run_id".to_owned(), json!(run.id)),
    ]);
    set_artifacts_in(tx, &task.to_string(), &fields).await?;
    let status = save(tx, run.id, &result, None).await?;
    Ok(json!({
        "ok": true, "run_id": run.id, "passed": passed, "manifest_path": manifest,
        "qa_result": result, "run_status": status,
    }))
}

/// `_fail_plan_hash_drift`.
async fn drift(
    tx: &Transaction<'_>,
    run: Uuid,
    expected: &str,
    input: &str,
    actual: &str,
) -> Result<Value, WriteError> {
    let reason = "plan_hash_drift";
    let detail = format!("{reason}: expected {expected}, input {input}, actual {actual}");
    let result = json!({
        "passed": false, "reason": reason, "detail": detail, "expected_plan_hash": expected,
        "input_plan_hash": input, "actual_plan_hash": actual,
    });
    let status = save(tx, run, &result, Some(&detail)).await?;
    Ok(json!({
        "ok": false, "error": reason, "reason": reason, "detail": detail,
        "expected_plan_hash": expected, "input_plan_hash": input, "actual_plan_hash": actual,
        "qa_result": result, "run_status": status,
    }))
}
