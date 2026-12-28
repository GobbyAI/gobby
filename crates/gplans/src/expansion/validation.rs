use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use gobby_core::postgres_pool::{Transaction, TransactionError};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::document::{is_expansion_category, is_implementation_domain, is_normalized_task_type};
use crate::expansion_runs::json_truthy;
use crate::semantic_lint::{collect_description_target_inventory, normalize_target_path};

/// Checks compiled task scope, phase membership, and dependency integrity.
pub fn validate_compiled_spec(spec: &Value) -> Value {
    let mut errors = Vec::new();
    let tasks = members(&mut errors, spec, "tasks");
    let phases = members(&mut errors, spec, "phases");
    let dependencies = members(&mut errors, spec, "dependencies");
    if tasks.is_empty() {
        errors.push("Compiled spec contains no tasks".to_owned());
    }
    if phases.is_empty() {
        errors.push("Compiled spec contains no phases".to_owned());
    }

    let task_ids = identities(tasks, "Task", &mut errors);
    let phase_ids = identities(phases, "Phase", &mut errors);
    for task in tasks {
        validate_task(task, &phase_ids, &mut errors);
    }
    for phase in phases {
        let phase_id = label(phase.get("id"));
        let members = members(&mut errors, phase, "task_ids");
        if members.is_empty() {
            errors.push(format!("Phase {phase_id} has no task_ids"));
        }
        for member in members {
            if !member.as_str().is_some_and(|id| task_ids.contains(id)) {
                errors.push(format!(
                    "Phase {phase_id} references unknown task {}",
                    label(Some(member))
                ));
            }
        }
    }
    validate_dependencies(dependencies, &task_ids, &mut errors);

    json!({
        "valid": errors.is_empty(),
        "errors": errors,
        "task_count": tasks.len(),
        "phase_count": phases.len(),
        "plan_file": spec.get("plan_file"),
    })
}

/// Verifies the compiled leaves against the task mapping inside the caller's transaction.
pub async fn validate_applied_run(
    tx: &Transaction<'_>,
    project_id: Uuid,
    compiled_spec: &Value,
    task_id_map: &Map<String, Value>,
) -> Result<Value, TransactionError> {
    let mut errors = Vec::new();
    let tasks = members(&mut errors, compiled_spec, "tasks");
    let mapped_ids: HashMap<_, _> = tasks
        .iter()
        .filter_map(|task| {
            let id = task.get("id")?.as_str()?;
            let uuid = Uuid::parse_str(task_id_map.get(id)?.as_str()?).ok()?;
            Some((id, uuid))
        })
        .collect();
    let ids: Vec<_> = mapped_ids.values().copied().collect();
    let existing: HashSet<Uuid> = if ids.is_empty() {
        HashSet::new()
    } else {
        tx.query(
            "SELECT id FROM tasks WHERE project_id = $1 AND id = ANY($2)",
            &[&project_id, &ids],
        )
        .await?
        .iter()
        .map(|row| row.try_get(0))
        .collect::<Result<_, _>>()?
    };

    for task in tasks {
        let id = label(task.get("id"));
        match task_id_map.get(id.as_ref()) {
            None => errors.push(format!("Missing created task mapping for {id}")),
            Some(value)
                if !mapped_ids
                    .get(id.as_ref())
                    .is_some_and(|uuid| existing.contains(uuid)) =>
            {
                errors.push(format!(
                    "Created task {} for {id} no longer exists",
                    label(Some(value))
                ));
            }
            Some(_) => {}
        }
    }
    Ok(json!({"valid": errors.is_empty(), "errors": errors}))
}

fn members<'a>(errors: &mut Vec<String>, value: &'a Value, key: &str) -> &'a [Value] {
    match value.get(key) {
        Some(Value::Array(items)) => items,
        Some(value) if json_truthy(value) => {
            errors.push(format!("Compiled spec {key} must be an array"));
            &[]
        }
        _ => &[],
    }
}

fn identities<'a>(items: &'a [Value], kind: &str, errors: &mut Vec<String>) -> HashSet<&'a str> {
    let ids = items
        .iter()
        .filter_map(|item| item.get("id")?.as_str())
        .filter(|id| !id.is_empty());
    let count = ids.clone().count();
    let unique: HashSet<_> = ids.collect();
    if count != unique.len() {
        errors.push(format!("{kind} IDs must be unique"));
    }
    unique
}

fn label(value: Option<&Value>) -> Cow<'_, str> {
    match value {
        None | Some(Value::Null) => Cow::Borrowed("None"),
        Some(Value::String(value)) => Cow::Borrowed(value),
        Some(Value::Bool(true)) => Cow::Borrowed("True"),
        Some(Value::Bool(false)) => Cow::Borrowed("False"),
        Some(value) => Cow::Owned(value.to_string()),
    }
}

fn validate_task(task: &Value, phase_ids: &HashSet<&str>, errors: &mut Vec<String>) {
    let id = label(task.get("id"));
    let targets = task
        .get("description")
        .and_then(Value::as_str)
        .map(collect_description_target_inventory)
        .unwrap_or_default();
    let affected_files = members(errors, task, "affected_files");
    if affected_files.iter().any(|path| !path.is_string()) {
        errors.push(format!("Task {id} affected_files entries must be strings"));
    }
    let scope: HashSet<_> = affected_files
        .iter()
        .filter_map(Value::as_str)
        .filter_map(normalize_target_path)
        .map(|path| path.trim_end_matches('/').to_owned())
        .collect();
    let missing: Vec<_> = targets
        .into_iter()
        .filter(|target| {
            !scope.contains(target.trim_end_matches('/'))
                && !target
                    .match_indices('/')
                    .any(|(offset, _)| scope.contains(&target[..offset]))
        })
        .collect();
    if !missing.is_empty() {
        errors.push(format!(
            "Task {id} Targets missing from affected_files: {}. Add these paths to affected_files before applying.",
            missing.join(", ")
        ));
    }

    let phase_id = task.get("phase_id");
    if !phase_id
        .and_then(Value::as_str)
        .is_some_and(|phase| phase_ids.contains(phase))
    {
        errors.push(format!(
            "Task {id} references unknown phase {}",
            label(phase_id)
        ));
    }
    if !task.get("title").is_some_and(json_truthy) {
        errors.push(format!("Task {id} is missing a title"));
    }
    let category = task
        .get("category")
        .map_or(Cow::Borrowed("code"), |value| label(Some(value)));
    if !is_expansion_category(&category) {
        errors.push(format!("Task {id} has unsupported category:{category}"));
    }
    if matches!(category.as_ref(), "planning" | "research") {
        errors.push(format!(
            "Task {id} cannot be a {category} expansion leaf; plan expansion output must be development-forward"
        ));
    }
    if let Some(kind) = task.get("task_type")
        && !kind.as_str().is_some_and(is_normalized_task_type)
    {
        errors.push(format!(
            "Task {id} has unsupported task_type:{}",
            label(Some(kind))
        ));
    }
    if let Some(domain) = task
        .get("implementation_domain")
        .filter(|value| !value.is_null())
        && !domain.as_str().is_some_and(is_implementation_domain)
    {
        errors.push(format!(
            "Task {id} has unsupported implementation_domain:{}",
            label(Some(domain))
        ));
    }
}

fn validate_dependencies(edges: &[Value], task_ids: &HashSet<&str>, errors: &mut Vec<String>) {
    let mut prerequisite_counts: HashMap<_, _> = task_ids.iter().map(|id| (*id, 0_usize)).collect();
    let mut dependents: HashMap<&str, Vec<&str>> = HashMap::new();
    for edge in edges {
        let id = edge.get("task_id");
        let blocker = edge.get("depends_on");
        let Some(task) = id
            .and_then(Value::as_str)
            .filter(|id| task_ids.contains(id))
        else {
            errors.push(format!("Dependency references unknown task {}", label(id)));
            continue;
        };
        let Some(prerequisite) = blocker
            .and_then(Value::as_str)
            .filter(|id| task_ids.contains(id))
        else {
            errors.push(format!(
                "Dependency {task} -> {} references unknown blocker",
                label(blocker)
            ));
            continue;
        };
        if prerequisite == task {
            errors.push(format!("Task {task} cannot depend on itself"));
            continue;
        }
        dependents.entry(prerequisite).or_default().push(task);
        *prerequisite_counts.entry(task).or_default() += 1;
    }

    // Remove ready tasks iteratively so even a long path has bounded stack use.
    let mut ready: Vec<_> = prerequisite_counts
        .iter()
        .filter_map(|(id, count)| (*count == 0).then_some(*id))
        .collect();
    let mut visited = 0;
    while let Some(id) = ready.pop() {
        visited += 1;
        for &dependent in dependents.get(id).into_iter().flatten() {
            if let Some(count) = prerequisite_counts.get_mut(dependent) {
                *count -= 1;
                if *count == 0 {
                    ready.push(dependent);
                }
            }
        }
    }
    if visited != task_ids.len() {
        errors.push("Compiled spec dependency graph contains a cycle".to_owned());
    }
}
