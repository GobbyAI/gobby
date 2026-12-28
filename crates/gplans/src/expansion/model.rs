use std::collections::{HashMap, HashSet};

use serde_json::{Value, json};

use super::contract::AGENT_SELECTION_MARKER;
use crate::document::is_expansion_category;
use crate::expansion_runs::json_truthy;

/// Normalize a model reply into a candidate expansion specification.
pub fn normalize_model_spec(
    raw: &Value,
    parent_task_id: &str,
    parent_title: &str,
    parent_description: &str,
    plan_file: Option<&str>,
    select_agent: impl Fn(&Value) -> Option<String>,
) -> Result<Value, String> {
    let raw_tasks = list(raw, "tasks")?;
    if raw_tasks.is_empty() {
        return Err("Compiled spec returned no tasks".to_owned());
    }
    let default_phase = [json!({"title": parent_title, "summary": parent_description})];
    let raw_phases = list(raw, "phases")?;
    let raw_phases = if raw_phases.is_empty() {
        &default_phase
    } else {
        raw_phases
    };

    let mut phases = Vec::new();
    let mut phase_positions = HashMap::new();
    let mut phase_order = HashMap::new();
    for (index, phase) in raw_phases.iter().enumerate() {
        let id = identifier(phase, "id", format!("phase-{}", index + 1))?;
        phase_order.insert(id, index + 1);
    }
    for (index, phase) in raw_phases.iter().enumerate() {
        let id = identifier(phase, "id", format!("phase-{}", index + 1))?;
        let order = phase_order[&id];
        let normalized = normalize_phase(
            phase,
            &id,
            format!("Phase {order}"),
            format!("Verify Phase {order} behavior"),
        )?;
        let position = *phase_positions.entry(id).or_insert(phases.len());
        if position == phases.len() {
            phases.push(normalized);
        } else {
            phases[position] = normalized;
        }
    }
    let first_phase = phases[0]["id"]
        .as_str()
        .expect("normalized phase id")
        .to_owned();
    let mut tasks = Vec::with_capacity(raw_tasks.len());
    let mut edges = Vec::new();
    let mut groups: Vec<(&str, Vec<String>)> = Vec::new();
    let mut group_positions = HashMap::new();
    for (index, task) in raw_tasks.iter().enumerate() {
        let id = identifier(task, "id", format!("task-{:03}", index + 1))?;
        let phase_id = identifier(task, "phase_id", first_phase.clone())?;
        let title = default_text(task, "title", format!("Task {}", index + 1));
        let category = task
            .get("category")
            .cloned()
            .unwrap_or_else(|| json!("code"));
        let (agent, skills, description) = selection(task, &category, &select_agent);
        let group = alias(task, "execution_group", "parallel_group");
        if json_truthy(group) {
            let name = group
                .as_str()
                .ok_or("Compiled task execution group must be text")?;
            let position = *group_positions.entry(name).or_insert(groups.len());
            if position == groups.len() {
                groups.push((name, Vec::new()));
            }
            groups[position].1.push(id.clone());
        }
        let position = *phase_positions
            .entry(phase_id.clone())
            .or_insert(phases.len());
        if position == phases.len() {
            phases.push(normalize_phase(
                &Value::Null,
                &phase_id,
                format!("Phase {}", position + 1),
                format!("Verify {title}"),
            )?);
        }
        phases[position]["task_ids"]
            .as_array_mut()
            .expect("normalized phase task ids")
            .push(json!(id));
        for blocker in list(task, "depends_on")?.iter().filter_map(Value::as_str) {
            edges.push((id.clone(), blocker.to_owned()));
        }
        tasks.push(json!({
            "id": id, "phase_id": phase_id, "title": title, "description": description,
            "priority": priority(&task["priority"]),
            "task_type": task.get("task_type").cloned().unwrap_or_else(|| json!("task")),
            "category": category, "validation": alias(task, "validation", "validation_criteria"),
            "affected_files": list(task, "affected_files")?, "execution_group": group,
            "assigned_agent": agent, "additional_skills": skills,
            "implementation_domain": task["implementation_domain"]
        }));
    }
    for edge in list(raw, "dependencies")? {
        if !edge.is_object() {
            return Err("Compiled spec dependency must be an object".to_owned());
        }
        if json_truthy(&edge["task_id"]) && json_truthy(&edge["depends_on"]) {
            edges.push((
                identifier(edge, "task_id", String::new())?,
                identifier(edge, "depends_on", String::new())?,
            ));
        }
    }
    let mut seen = HashSet::new();
    let dependencies: Vec<_> = edges
        .iter()
        .filter(|edge| seen.insert(*edge))
        .map(|(task, blocker)| json!({"task_id": task, "depends_on": blocker}))
        .collect();
    let execution_groups: Vec<_> = groups
        .into_iter()
        .map(|(id, task_ids)| json!({"id": id, "mode": "parallel", "task_ids": task_ids}))
        .collect();
    let plan_file = plan_file
        .filter(|path| !path.is_empty())
        .map_or_else(|| raw["plan_file"].clone(), |path| json!(path));
    Ok(json!({
        "version": 1, "parent_task_id": parent_task_id, "plan_file": plan_file,
        "phases": phases, "tasks": tasks, "dependencies": dependencies,
        "execution_groups": execution_groups
    }))
}

fn normalize_phase(
    phase: &Value,
    id: &str,
    title: String,
    test_summary: String,
) -> Result<Value, String> {
    let intent = &phase["test_intent"];
    if json_truthy(intent) && !intent.is_object() {
        return Err("Compiled phase test_intent must be an object".to_owned());
    }
    Ok(json!({
        "id": id, "title": default_text(phase, "title", title), "summary": default_text(phase, "summary", String::new()),
        "test_intent": {
            "summary": default_text(intent, "summary", test_summary),
            "behaviors": list(intent, "behaviors")?,
            "suggested_test_files": list(intent, "suggested_test_files")?,
            "entry_criteria": list(intent, "entry_criteria")?,
        },
        "task_ids": []
    }))
}

fn selection(
    task: &Value,
    category: &Value,
    select_agent: &impl Fn(&Value) -> Option<String>,
) -> (Option<String>, Option<Vec<String>>, String) {
    let mut description = default_text(task, "description", String::new());
    if !category.as_str().is_some_and(is_expansion_category) {
        return (None, None, description);
    }
    let assigned = select_agent(task);
    if assigned.is_none() && !description.contains("## Agent Selection") {
        description = format!("{}\n\n{AGENT_SELECTION_MARKER}", description.trim_end())
            .trim_start()
            .to_owned();
    }
    let skills = &task["additional_skills"];
    let skills = match skills {
        Value::Array(list) => list.iter().map(text).collect(),
        value if json_truthy(value) => vec![text(value)],
        _ => Vec::new(),
    };
    (assigned, Some(skills), description)
}

fn list<'a>(item: &'a Value, field: &str) -> Result<&'a [Value], String> {
    match &item[field] {
        Value::Array(items) => Ok(items),
        value if !json_truthy(value) => Ok(&[]),
        _ => Err(format!("Compiled spec {field} must be a list")),
    }
}

fn identifier(item: &Value, field: &str, fallback: String) -> Result<String, String> {
    if !item.is_object() {
        return Err("Compiled spec members must be objects".to_owned());
    }
    match &item[field] {
        value if !json_truthy(value) => Ok(fallback),
        Value::String(value) => Ok(value.clone()),
        _ => Err(format!("Compiled spec {field} must be text")),
    }
}

fn alias<'a>(item: &'a Value, field: &str, fallback: &str) -> &'a Value {
    let value = &item[field];
    if json_truthy(value) {
        value
    } else {
        &item[fallback]
    }
}

fn default_text(item: &Value, key: &str, fallback: String) -> String {
    let value = &item[key];
    if json_truthy(value) {
        text(value)
    } else {
        fallback
    }
}

fn text(value: &Value) -> String {
    match value {
        Value::String(value) => value.clone(),
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        value => value.to_string(),
    }
}

fn priority(value: &Value) -> i64 {
    match value {
        Value::Bool(value) => i64::from(*value),
        Value::String(value) => value.trim().parse().unwrap_or(2),
        value => value
            .as_i64()
            .or_else(|| {
                let number = value.as_f64()?.trunc();
                (number >= i64::MIN as f64 && number < i64::MAX as f64).then_some(number as i64)
            })
            .unwrap_or(2),
    }
}
