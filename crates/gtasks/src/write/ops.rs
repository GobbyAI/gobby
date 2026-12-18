//! Operator task reports: doctor, stats and validation history
//! (`cli/tasks/main.py:193-233`, `utils/validation.py:18-79`,
//! `cli/tasks/_crud_listing.py:251-331`, `cli/tasks/_crud_detail.py:61-102`).

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use gobby_core::postgres_pool::{Pool, TransactionError};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::WriteError;
use crate::graph::dependency_cycles;
use crate::model::{isoformat, optional, task_projections};
use crate::query::{
    QueueFilters, TaskQueue, count_by_state, hierarchy_page, projected_state, queue_order,
};

/// The task states in sorted order (`TASK_STATES`, `state_semantics.py:15`).
const STATES: [&str; 7] = [
    "blocked",
    "closed",
    "deferred",
    "escalated",
    "in_progress",
    "needs_human",
    "open",
];

/// The global integrity report (`TaskValidator.validate_all`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DoctorReport {
    /// `{id, task_id, depends_on, dep_type}` for each dependency whose task is gone.
    pub orphan_dependencies: Vec<Value>,
    /// `{id, title, project_id}` for each task whose project is gone.
    pub invalid_projects: Vec<Value>,
    /// Each dependency cycle as its task ids.
    pub cycles: Vec<Vec<String>>,
}

impl DoctorReport {
    /// No check found a problem; otherwise the doctor exits as failed.
    pub fn is_clean(&self) -> bool {
        self.orphan_dependencies.is_empty()
            && self.invalid_projects.is_empty()
            && self.cycles.is_empty()
    }
}

/// Runs the three integrity checks across every project.
pub async fn doctor(pool: &Pool) -> Result<DoctorReport, WriteError> {
    let client = pool.get().await.map_err(database)?;
    let objects = async |sql: &str| -> Result<Vec<Value>, WriteError> {
        client
            .query(sql, &[])
            .await
            .map_err(database)?
            .iter()
            .map(|row| row.try_get::<_, Value>(0).map_err(database))
            .collect()
    };
    let orphan_dependencies = objects(
        "SELECT json_build_object('id', d.id, 'task_id', d.task_id, 'depends_on', d.depends_on,
                'dep_type', d.dep_type)
           FROM task_dependencies d
           LEFT JOIN tasks t1 ON d.task_id = t1.id
           LEFT JOIN tasks t2 ON d.depends_on = t2.id
          WHERE t1.id IS NULL OR t2.id IS NULL",
    )
    .await?;
    let invalid_projects = objects(
        "SELECT json_build_object('id', t.id, 'title', t.title, 'project_id', t.project_id)
           FROM tasks t
           LEFT JOIN projects p ON t.project_id = p.id
          WHERE p.id IS NULL",
    )
    .await?;
    let cycles = dependency_cycles(&client).await.map_err(database)?;
    Ok(DoctorReport {
        orphan_dependencies,
        invalid_projects,
        cycles,
    })
}

/// The project's task counts: total, by_state, by_priority, by_type, claimed, unclaimed,
/// closed, escalated, ready and blocked.
pub async fn task_stats(pool: &Pool, project_id: Uuid) -> Result<Value, WriteError> {
    let client = pool.get().await.map_err(database)?;
    let project = project_id.to_string();
    let counts = count_by_state(&client, &project).await.map_err(database)?;
    let mut by_state = Map::new();
    let mut total = 0;
    for state in STATES {
        let count = counts[state].as_i64().unwrap_or_default();
        total += count;
        by_state.insert(state.to_owned(), json!(count));
    }
    let sql = format!(
        "SELECT t.*, ({}) AS projected_state FROM tasks t WHERE t.project_id = $1",
        projected_state()
    );
    let postgres: &tokio_postgres::Client = &client;
    // Python counts over its task list, so `by_type` meets each type in
    // hierarchy order (`_crud_listing.py:251-331`).
    let order = hierarchy_page(
        postgres,
        "",
        "SELECT t.id, t.parent_task_id, t.priority, t.created_at FROM tasks t \
         WHERE t.project_id = $1",
        &[&project_id],
        usize::MAX,
        0,
    )
    .await
    .map_err(database)?;
    let position: HashMap<Uuid, usize> = order.into_iter().zip(0..).collect();
    let mut rows = Vec::new();
    for row in client.query(&sql, &[&project_id]).await.map_err(database)? {
        let id: Uuid = row.try_get("id").map_err(database)?;
        rows.push((position.get(&id).copied().unwrap_or(usize::MAX), row));
    }
    rows.sort_by_key(|(rank, _)| *rank);
    let mut by_priority = [0_i64; 5];
    let mut other_priority = 0;
    let mut by_type = Map::new();
    let (mut claimed, mut unclaimed, mut closed, mut escalated) = (0, 0, 0, 0);
    for (_, row) in rows {
        let (full, _) = task_projections(&row).map_err(database)?;
        let state = &full["state"];
        if state["is_closed"] == true {
            closed += 1;
        } else {
            if state["is_claimed"] == true {
                claimed += 1;
            } else {
                unclaimed += 1;
            }
            if state["is_escalated"] == true {
                escalated += 1;
            }
        }
        match optional::<i32>(&row, "priority").map_err(database)? {
            Some(priority @ 0..=4) => by_priority[priority as usize] += 1,
            Some(_) => other_priority += 1,
            None => {}
        }
        if let Some(task_type) = full["task_type"].as_str().filter(|kind| !kind.is_empty()) {
            let count = by_type.entry(task_type).or_insert(json!(0));
            *count = json!(count.as_i64().unwrap_or_default() + 1);
        }
    }
    let filters = QueueFilters {
        project: Some(&project),
        ..QueueFilters::default()
    };
    let ready = queue_order(postgres, TaskQueue::Ready, &filters)
        .await
        .map_err(database)?
        .len();
    let blocked = by_state["blocked"].clone();
    Ok(json!({
        "total": total,
        "by_state": by_state,
        "by_priority": {
            "critical": by_priority[0],
            "high": by_priority[1],
            "medium": by_priority[2],
            "low": by_priority[3],
            "backlog": by_priority[4],
            "other": other_priority,
        },
        "by_type": by_type,
        "claimed": claimed,
        "unclaimed": unclaimed,
        "closed": closed,
        "escalated": escalated,
        "ready": ready,
        "blocked": blocked,
    }))
}

/// `{task_id, iterations}` for a resolved task, ordered by iteration then id. A task with
/// no history has no iterations. A reference that resolves to no task is a not-found error;
/// the Python oracle returns silently there (`_crud_detail.py:61-102`), a declared
/// lane-local divergence.
pub async fn validation_history(pool: &Pool, task_id: &str) -> Result<Value, WriteError> {
    let not_found = || WriteError::NotFound(task_id.to_owned());
    let id = Uuid::parse_str(task_id).map_err(|_| not_found())?;
    let client = pool.get().await.map_err(database)?;
    client
        .query_opt("SELECT 1 FROM tasks WHERE id = $1", &[&id])
        .await
        .map_err(database)?
        .ok_or_else(not_found)?;
    let rows = client
        .query(
            "SELECT iteration, status, feedback, issues, created_at FROM task_validation_history
              WHERE task_id = $1 ORDER BY iteration ASC, id ASC",
            &[&id],
        )
        .await
        .map_err(database)?;
    let mut iterations = Vec::with_capacity(rows.len());
    for row in rows {
        let issues = optional::<String>(&row, "issues")
            .map_err(database)?
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .filter(Value::is_array)
            .unwrap_or_else(|| json!([]));
        iterations.push(json!({
            "iteration": row.try_get::<_, i32>("iteration").map_err(database)?,
            "status": row.try_get::<_, String>("status").map_err(database)?,
            "feedback": optional::<String>(&row, "feedback").map_err(database)?,
            "issues": issues,
            "created_at": isoformat(row.try_get::<_, DateTime<Utc>>("created_at").map_err(database)?),
        }));
    }
    Ok(json!({"task_id": id.to_string(), "iterations": iterations}))
}

fn database(error: impl Into<TransactionError>) -> WriteError {
    WriteError::Transaction(error.into())
}
