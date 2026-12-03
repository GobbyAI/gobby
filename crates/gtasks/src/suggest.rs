//! Next-task suggestion.
//!
//! Ports `suggest_next_task` without `session_id` (`mcp_proxy/tools/task_readiness.py:166-399,
//! 583-745`). A call carrying `session_id` relays to Python, which records the selection.

use std::cmp::Reverse;
use std::collections::HashSet;

use serde_json::{Value, json};
use tokio_postgres::{Client, Error, Row};
use uuid::Uuid;

use crate::detail::resolve_mcp_task_reference;
use crate::model::task_projections;
use crate::ordering::{Key, hierarchy};
use crate::query::{TaskQueue, projected_state, queue_task_ids};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SuggestOptions<'a> {
    pub task_type: Option<&'a str>,
    pub prefer_subtasks: bool,
    /// A task reference: `#N`, `N`, a path or a UUID.
    pub parent_task_id: Option<&'a str>,
    pub count: i64,
}

impl Default for SuggestOptions<'_> {
    fn default() -> Self {
        Self {
            task_type: None,
            prefer_subtasks: true,
            parent_task_id: None,
            count: 1,
        }
    }
}

/// A ready task with its projections.
struct Candidate {
    id: String,
    full: Value,
    brief: Value,
}

/// Return the single suggestion payload, or the batch payload when `count > 1`. No project
/// is every project.
pub async fn suggest_next_task<'a>(
    client: &Client,
    project: impl Into<Option<&'a str>>,
    options: &SuggestOptions<'_>,
) -> Result<Value, Error> {
    let Some(project) = project.into() else {
        return Ok(json!({"suggestion": null, "reason": "No ready tasks found"}));
    };
    let batch = options.count > 1;
    // A batch reports `suggestions: []` where a single call reports `suggestion: null`.
    let early = |mut payload: Value| {
        if batch && let Some(map) = payload.as_object_mut() {
            map.remove("suggestion");
            map.insert("suggestions".into(), json!([]));
        }
        payload
    };
    let mut parent = None;
    if let Some(reference) = options.parent_task_id.filter(|text| !text.is_empty()) {
        match resolve_mcp_task_reference(client, reference, Some(project)).await? {
            Ok(id) => parent = Some(id),
            Err(message) => {
                return Ok(early(json!({
                    "error": format!("Invalid parent_task_id: {message}"),
                    "suggestion": null,
                })));
            }
        }
    }

    // `_resolve_ready_tasks` (task_readiness.py:205-328).
    let mut ready = ready_ids(client, project, options.task_type).await?;
    if let Some(parent) = &parent {
        let descendants = descendant_ids(client, parent).await?;
        let scoped: Vec<String> = ready
            .iter()
            .filter(|id| descendants.contains(*id))
            .cloned()
            .collect();
        // With no ready descendant, the parent itself when it is ready and of the type.
        ready = if scoped.is_empty() && ready.contains(parent) {
            vec![parent.clone()]
        } else {
            scoped
        };
    }
    if ready.is_empty() {
        return Ok(early(
            json!({"suggestion": null, "reason": "No ready tasks found"}),
        ));
    }
    let in_progress = claimed_actionable_ids(client, project).await?;
    let active: HashSet<&String> = in_progress.iter().collect();
    let active_ancestry = match in_progress.first() {
        Some(first) => ancestry_chain(client, first).await?,
        None => Vec::new(),
    };
    let candidates: Vec<Candidate> = hydrate(client, &ready)
        .await?
        .into_iter()
        .filter(|candidate| !active.contains(&candidate.id) && claimed_session(candidate).is_none())
        .collect();
    if candidates.is_empty() {
        return Ok(early(json!({
            "suggestion": null,
            "reason": "No ready tasks found (all ready tasks are already claimed)",
        })));
    }

    let scored = score(
        client,
        candidates,
        options.prefer_subtasks,
        &active_ancestry,
    )
    .await?;
    if batch {
        return batch_payload(client, &scored, &in_progress, options.count).await;
    }
    let best = &scored[0];
    let mut reasons = Vec::new();
    match best.candidate.full["priority"].as_i64() {
        Some(0) => reasons.push("critical priority".to_owned()),
        Some(1) => reasons.push("high priority".to_owned()),
        _ => {}
    }
    if best.is_leaf {
        reasons.push("actionable leaf task".to_owned());
    }
    if let Some(category) = category(&best.candidate) {
        reasons.push(format!("has category ({category})"));
    }
    if best.proximity > 0 {
        reasons.push("same branch as current work".to_owned());
    }
    let reason = if reasons.is_empty() {
        "best available option".to_owned()
    } else {
        reasons.join(", ")
    };
    let alternatives: Vec<Value> = scored
        .iter()
        .skip(1)
        .take(3)
        .map(|item| {
            json!({
                "ref": item.candidate.brief["ref"],
                "title": item.candidate.full["title"],
                "score": item.score,
            })
        })
        .collect();
    Ok(json!({
        "suggestion": best.candidate.brief,
        "score": best.score,
        "reason": format!("Selected because: {reason}"),
        "alternatives": alternatives,
        "recommended_skills": always_apply_skills(client, project).await?,
    }))
}

/// `list_ready_tasks(project_id, task_type)` in hierarchy order. The type filter applies
/// before ordering, as Python's query does.
async fn ready_ids(
    client: &Client,
    project: &str,
    task_type: Option<&str>,
) -> Result<Vec<String>, Error> {
    let ids = queue_task_ids(client, project, TaskQueue::Ready, usize::MAX, 0).await?;
    let Some(task_type) = task_type.filter(|text| !text.is_empty()) else {
        return Ok(ids);
    };
    let rows = client
        .query(
            "SELECT t.id, t.parent_task_id, t.priority, t.created_at,
                    (SELECT array_agg(d.depends_on) FROM task_dependencies d
                     WHERE d.task_id = t.id AND d.dep_type = 'blocks')
             FROM tasks t WHERE t.id = ANY($1::text[]::uuid[]) AND t.task_type = $2
             ORDER BY t.priority ASC, t.created_at ASC, t.id ASC",
            &[&ids, &task_type],
        )
        .await?;
    ordered(&rows)
}

/// Hierarchy order of `(id, parent, priority, created_at, blockers)` rows.
fn ordered(rows: &[Row]) -> Result<Vec<String>, Error> {
    let keys = rows
        .iter()
        .map(|row| {
            Ok(Key {
                id: row.try_get(0)?,
                parent: row.try_get(1)?,
                priority: row.try_get::<_, Option<i32>>(2)?.unwrap_or(999),
                created_at: row.try_get(3)?,
                blockers: row.try_get::<_, Option<Vec<Uuid>>>(4)?.unwrap_or_default(),
            })
        })
        .collect::<Result<Vec<_>, Error>>()?;
    Ok(hierarchy(&keys).iter().map(Uuid::to_string).collect())
}

/// Every descendant of `parent` in any project (`_get_ready_descendants`).
async fn descendant_ids(client: &Client, parent: &str) -> Result<HashSet<String>, Error> {
    let rows = client
        .query(
            "WITH RECURSIVE descendants(id) AS (
                SELECT id FROM tasks WHERE parent_task_id = $1::text::uuid
                UNION
                SELECT t.id FROM tasks t JOIN descendants d ON t.parent_task_id = d.id
             )
             SELECT id::text FROM descendants",
            &[&parent],
        )
        .await?;
    rows.iter().map(|row| row.try_get(0)).collect()
}

/// `list_tasks(claimed=True, closed=False, project_id)` in hierarchy order, keeping the
/// actionable (unclosed, unescalated) tasks.
async fn claimed_actionable_ids(client: &Client, project: &str) -> Result<Vec<String>, Error> {
    let rows = client
        .query(
            "SELECT t.id, t.parent_task_id, t.priority, t.created_at,
                    (SELECT array_agg(d.depends_on) FROM task_dependencies d
                     WHERE d.task_id = t.id AND d.dep_type = 'blocks'),
                    COALESCE(t.is_escalated, FALSE) OR t.escalated_at IS NOT NULL
             FROM tasks t
             WHERE t.project_id = $1::text::uuid AND t.claimed_by_session_id IS NOT NULL
               AND t.closed_at IS NULL
             ORDER BY t.priority ASC, t.created_at ASC, t.id ASC",
            &[&project],
        )
        .await?;
    let mut escalated = HashSet::new();
    for row in &rows {
        if row.try_get::<_, bool>(5)? {
            escalated.insert(row.try_get::<_, Uuid>(0)?.to_string());
        }
    }
    let mut ids = ordered(&rows)?;
    ids.retain(|id| !escalated.contains(id));
    Ok(ids)
}

/// `_get_ancestry_chain`: the task, then each parent up to the root.
async fn ancestry_chain(client: &Client, task_id: &str) -> Result<Vec<String>, Error> {
    let mut chain: Vec<String> = Vec::new();
    let mut current = Some(task_id.to_owned());
    while let Some(id) = current.take() {
        if chain.contains(&id) {
            break;
        }
        let Some(row) = client
            .query_opt(
                "SELECT parent_task_id::text FROM tasks WHERE id = $1::text::uuid",
                &[&id],
            )
            .await?
        else {
            break;
        };
        current = row.try_get(0)?;
        chain.push(id);
    }
    Ok(chain)
}

/// `_compute_proximity_boost`.
fn proximity(task_ancestry: &[String], active_ancestry: &[String]) -> i64 {
    let Some(active_task) = active_ancestry.first() else {
        return 0;
    };
    for (depth, ancestor) in (0i64..).zip(task_ancestry) {
        if active_ancestry.contains(ancestor) {
            if ancestor == active_task {
                return 50;
            }
            return (50 - depth * 10).max(0);
        }
    }
    0
}

/// Full and brief projections of `ids`, in that order.
async fn hydrate(client: &Client, ids: &[String]) -> Result<Vec<Candidate>, Error> {
    let sql = format!(
        "SELECT t.*, ({}) AS projected_state
         FROM unnest($1::text[]::uuid[]) WITH ORDINALITY AS page(id, ordinal)
         JOIN tasks t ON t.id = page.id ORDER BY page.ordinal",
        projected_state()
    );
    client
        .query(&sql, &[&ids])
        .await?
        .iter()
        .map(|row| {
            let (full, brief) = task_projections(row)?;
            let id = full["id"].as_str().unwrap_or_default().to_owned();
            Ok(Candidate { id, full, brief })
        })
        .collect()
}

/// `get_claimed_session_id`: the state owner, else the claiming session.
fn claimed_session(candidate: &Candidate) -> Option<&str> {
    [
        &candidate.full["state"]["owner_session_id"],
        &candidate.full["claimed_by_session_id"],
    ]
    .into_iter()
    .find_map(|value| value.as_str().filter(|text| !text.is_empty()))
}

fn category(candidate: &Candidate) -> Option<&str> {
    candidate.full["category"]
        .as_str()
        .filter(|text| !text.is_empty())
}

struct Scored {
    candidate: Candidate,
    score: i64,
    is_leaf: bool,
    proximity: i64,
}

/// `_score_tasks`: priority, leaf, category and proximity, sorted by score descending with
/// ready order kept among ties.
async fn score(
    client: &Client,
    candidates: Vec<Candidate>,
    prefer_subtasks: bool,
    active_ancestry: &[String],
) -> Result<Vec<Scored>, Error> {
    let ids: Vec<&str> = candidates.iter().map(|item| item.id.as_str()).collect();
    let parents: HashSet<String> = client
        .query(
            "SELECT DISTINCT parent_task_id::text FROM tasks
             WHERE parent_task_id = ANY($1::text[]::uuid[]) AND closed_at IS NULL",
            &[&ids],
        )
        .await?
        .iter()
        .map(|row| row.try_get(0))
        .collect::<Result<_, _>>()?;
    let mut scored = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        let priority = candidate.full["priority"].as_i64().unwrap_or_default();
        let mut score = (4 - priority) * 110;
        let is_leaf = !parents.contains(&candidate.id);
        if prefer_subtasks && is_leaf {
            score += 25;
        }
        if category(&candidate).is_some() {
            score += 10;
        }
        let mut boost = 0;
        if !active_ancestry.is_empty() {
            boost = proximity(
                &ancestry_chain(client, &candidate.id).await?,
                active_ancestry,
            );
            score += boost;
        }
        scored.push(Scored {
            candidate,
            score,
            is_leaf,
            proximity: boost,
        });
    }
    scored.sort_by_key(|item| Reverse(item.score));
    Ok(scored)
}

async fn affected_files(client: &Client, task_id: &str) -> Result<HashSet<String>, Error> {
    client
        .query(
            "SELECT file_path FROM task_affected_files WHERE task_id = $1::text::uuid",
            &[&task_id],
        )
        .await?
        .iter()
        .map(|row| row.try_get(0))
        .collect()
}

/// Batch mode: greedy selection that skips a task whose annotated files collide with
/// claimed work or an earlier pick (task_readiness.py:651-696).
async fn batch_payload(
    client: &Client,
    scored: &[Scored],
    in_progress: &[String],
    count: i64,
) -> Result<Value, Error> {
    let mut occupied = HashSet::new();
    for task in in_progress {
        occupied.extend(affected_files(client, task).await?);
    }
    let limit = usize::try_from(count).unwrap_or(usize::MAX);
    let mut selected = Vec::new();
    let mut selected_files = HashSet::new();
    let mut skipped = Vec::new();
    for item in scored {
        if selected.len() >= limit {
            break;
        }
        let files = affected_files(client, &item.candidate.id).await?;
        if !files.is_empty() {
            if !files.is_disjoint(&occupied) || !files.is_disjoint(&selected_files) {
                skipped.push(item.candidate.brief["ref"].clone());
                continue;
            }
            selected_files.extend(files);
        }
        selected.push(item.candidate.brief.clone());
    }
    let conflicts = skipped.len();
    skipped.truncate(10);
    Ok(json!({
        "suggestions": selected,
        "total_ready": scored.len(),
        "count": count,
        "conflicts_avoided": conflicts,
        "skipped_refs": skipped,
    }))
}

/// The installed, enabled skills visible to `project` that always apply
/// (`HookSkillManager.recommend_skills`, `ParsedSkill.is_always_apply`). Per-category
/// references come from an installed rule, never from code.
async fn always_apply_skills(client: &Client, project: &str) -> Result<Vec<String>, Error> {
    let rows = client
        .query(
            "SELECT name, metadata::text FROM (
                SELECT DISTINCT ON (name) name, metadata FROM skills
                WHERE deleted_at IS NULL AND enabled = TRUE
                  AND (project_id::text = $1 OR project_id IS NULL)
                ORDER BY name, (project_id IS NOT NULL) DESC
             ) visible ORDER BY name ASC",
            &[&project],
        )
        .await?;
    let mut names = Vec::new();
    for row in &rows {
        let metadata: Option<String> = row.try_get(1)?;
        let metadata: Value = metadata
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or(Value::Null);
        let Some(always) = always_apply(&metadata) else {
            // Python's lookup raises on a non-object `skillport` and recommends nothing.
            return Ok(Vec::new());
        };
        if always {
            names.push(row.try_get(0)?);
        }
    }
    Ok(names)
}

/// `is_always_apply`: top-level `alwaysApply`, else `skillport.alwaysApply`, by Python
/// truthiness. `None` when `skillport` is present but not an object.
fn always_apply(metadata: &Value) -> Option<bool> {
    if !truthy(metadata) {
        return Some(false);
    }
    match metadata.get("alwaysApply") {
        Some(value) if !value.is_null() => Some(truthy(value)),
        _ => match metadata.get("skillport") {
            None => Some(false),
            Some(Value::Object(skillport)) => {
                Some(skillport.get("alwaysApply").is_some_and(truthy))
            }
            Some(_) => None,
        },
    }
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|number| number != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}
