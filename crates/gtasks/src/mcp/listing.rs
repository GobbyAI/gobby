//! `list_tasks` and the bounded compact task page (`mcp_proxy/tools/tasks/_listing.py`).
//!
//! Python measures every candidate page as `json.dumps(page, default=str, indent=2)`
//! encoded to UTF-8, so [`pretty_len`] reproduces that byte length: ASCII-escaped strings,
//! `", "`/`": "` scalars and two-space indentation.

use std::sync::Arc;

use gobby_core::json::{Json, PYTHON, dumps, quote};
use gobby_core::mcp::{ToolContext, ToolError};
use gobby_core::postgres_pool::Pool;
use serde_json::{Map, Value, json};
use tokio_postgres::{Client, Error};
use uuid::Uuid;

use super::tools::{ListTasks, priority, refused};
use super::{Arguments, CompactRow, isoformat, pool_failure, raised, scope};
use crate::detail::{candidate_sent_times, close_receipts, state_payload};
use crate::diff::python_repr;
use crate::query::{ListFilters, TaskSort, active_blockers, hydrate, list_tasks_snapshot};

/// The page budget in bytes (`_listing.py:37,79,123`).
const BUDGET: usize = 14_000;
/// Room kept for `total` and continuation metadata when one row is bounded (`:37`).
const ROW_MARGIN: usize = 256;

/// The compact page's columns, in row order (`_listing.py:66-80`).
pub const COLUMNS: [&str; 13] = [
    "ref",
    "title",
    "path",
    "type",
    "claim_owner",
    "closed_at",
    "escalated_at",
    "escalation_reason",
    "blocked_by",
    "state",
    "candidate_sent_at",
    "receipts",
    "latest_linked_commit",
];

/// `json.dumps(value)` of a scalar or a whole value.
fn dumped(value: &Value) -> String {
    dumps(&Json::from(value), PYTHON).expect("PYTHON writes every float a Value can hold")
}

/// The byte length of `json.dumps(value, indent=2)` at nesting `level`.
fn pretty_len(value: &Value, level: usize) -> usize {
    let close = 1 + 2 * level;
    match value {
        Value::Array(items) if !items.is_empty() => {
            let inner: usize = items
                .iter()
                .map(|item| 1 + 2 * (level + 1) + pretty_len(item, level + 1))
                .sum();
            1 + inner + (items.len() - 1) + close + 1
        }
        Value::Object(map) if !map.is_empty() => {
            let inner: usize = map
                .iter()
                .map(|(key, item)| {
                    1 + 2 * (level + 1) + quote(key, true).len() + 2 + pretty_len(item, level + 1)
                })
                .sum();
            1 + inner + (map.len() - 1) + close + 1
        }
        Value::Array(_) | Value::Object(_) => 2,
        scalar => dumped(scalar).len(),
    }
}

fn columns() -> Value {
    json!(COLUMNS)
}

/// `_bound_compact_row`: omit large values with full-fetch pointers before eliding the
/// whole row.
fn bound_row(mut row: Vec<Value>, task_id: &str, ref_errors: Option<&[Value]>) -> Vec<Value> {
    let fits = |row: &[Value]| {
        let mut page = Map::new();
        page.insert("columns".into(), columns());
        page.insert("rows".into(), json!([row]));
        page.insert("count".into(), json!(1));
        page.insert("next_offset".into(), Value::Null);
        if let Some(errors) = ref_errors.filter(|errors| !errors.is_empty()) {
            page.insert("ref_errors".into(), Value::Array(errors.to_vec()));
        }
        pretty_len(&Value::Object(page), 0) < BUDGET - ROW_MARGIN
    };
    if fits(&row) {
        return row;
    }
    let pointer = format!("Value elided; get_task(task_id='{task_id}', brief=false)");
    let mut order = [1usize, 7, 8, 11];
    // `sorted(..., reverse=True)` is stable: equal lengths keep this order.
    order.sort_by_key(|&index| std::cmp::Reverse(dumped(&row[index]).len()));
    for column in order {
        match column {
            11 => {
                if let Value::Array(receipts) = &mut row[11] {
                    for receipt in receipts.iter_mut() {
                        if let Value::Array(fields) = receipt {
                            fields.truncate(3);
                            fields.push(json!({"_elided": pointer}));
                        }
                    }
                }
            }
            8 => {
                if let Value::Array(blockers) = &mut row[8] {
                    for blocker in blockers.iter_mut() {
                        let reference = blocker.get(0).cloned().unwrap_or(Value::Null);
                        *blocker = json!([reference, pointer]);
                    }
                }
            }
            _ if !row[column].is_null() => row[column] = Value::String(pointer.clone()),
            _ => {}
        }
        if fits(&row) {
            return row;
        }
    }
    let mut elided = vec![
        row[0].clone(),
        Value::String(format!("Row elided; {pointer}")),
    ];
    elided.resize(COLUMNS.len(), Value::Null);
    elided
}

fn error(message: &str) -> Value {
    json!({"error": message})
}

/// The bounded compact page of `rows`, the tasks at positions `offset..` of the caller's
/// selection (`compact_tasks`, `_listing.py:57-130`). Unresolved refs ride the first row;
/// a page that cannot hold them, or them and one row, is an error.
pub fn compact_page(
    rows: Vec<CompactRow>,
    offset: usize,
    ref_errors: Option<Vec<Value>>,
    total: Option<i64>,
) -> Value {
    let ref_errors = ref_errors.filter(|errors| !errors.is_empty());
    let mut result = Map::new();
    result.insert("columns".into(), columns());
    result.insert("rows".into(), json!([]));
    result.insert("count".into(), json!(0));
    result.insert("next_offset".into(), Value::Null);
    if let Some(total) = total {
        result.insert("total".into(), json!(total));
    }
    if let Some(errors) = &ref_errors {
        result.insert("ref_errors".into(), Value::Array(errors.clone()));
        if pretty_len(&Value::Object(result.clone()), 0) >= BUDGET {
            return error("Ref errors exceed compact page budget; reduce the refs batch");
        }
    }
    let continuation = offset + rows.len() + ref_errors.as_ref().map_or(0, Vec::len);
    let mut kept: Vec<Value> = Vec::new();
    for (index, row) in rows.into_iter().enumerate() {
        let first_errors = if kept.is_empty() {
            ref_errors.as_deref()
        } else {
            None
        };
        kept.push(Value::Array(bound_row(row.row, &row.task_id, first_errors)));
        result.insert("rows".into(), Value::Array(kept.clone()));
        result.insert("count".into(), json!(kept.len()));
        let mut bounded = result.clone();
        bounded.insert("next_offset".into(), json!(continuation));
        if pretty_len(&Value::Object(bounded), 0) >= BUDGET {
            kept.pop();
            result.insert("rows".into(), Value::Array(kept.clone()));
            result.insert("count".into(), json!(kept.len()));
            result.insert("next_offset".into(), json!(offset + index));
            if kept.is_empty() {
                return error("Ref errors leave no room for a compact row; reduce the refs batch");
            }
            break;
        }
    }
    Value::Object(result)
}

/// `task_discovery_payload` (`tasks/_formatters.py:88-102`) of a full projection.
pub(super) fn discovery_payload(full: &Value) -> Value {
    let mut payload = Map::new();
    for key in [
        "ref",
        "id",
        "seq_num",
        "title",
        "task_type",
        "category",
        "priority",
        "path_cache",
        "updated_at",
    ] {
        payload.insert(key.into(), full[key].clone());
    }
    payload.insert(
        "state".into(),
        full.as_object().map_or(Value::Null, state_payload),
    );
    Value::Object(payload)
}

/// The unbounded compact rows of full projections (`tasks/_listing.py:88-117`).
pub(super) async fn compact_rows(
    client: &Client,
    rows: &[(Value, Value)],
) -> Result<Vec<CompactRow>, Error> {
    let ids: Vec<String> = rows
        .iter()
        .filter_map(|(full, _)| full["id"].as_str().map(str::to_owned))
        .collect();
    let blockers = active_blockers(client, &ids).await?;
    let candidate_times = candidate_sent_times(client, &ids).await?;
    let mut compact = Vec::with_capacity(rows.len());
    for ((full, _), task_id) in rows.iter().zip(ids) {
        let pointer = json!({"_elided": format!("get_task(task_id='{task_id}', brief=false)")});
        let mut receipts = close_receipts(client, &task_id).await?;
        for receipt in receipts.as_array_mut().into_iter().flatten() {
            receipt[3] = pointer.clone();
        }
        let latest = full["commits"]
            .as_array()
            .and_then(|commits| commits.last());
        let row = vec![
            // The full id without a number, unlike the projection's eight characters.
            match full["seq_num"].as_i64() {
                Some(number) if number != 0 => json!(format!("#{number}")),
                _ => json!(task_id),
            },
            full["title"].clone(),
            full["path_cache"].clone(),
            full["task_type"].clone(),
            full["claimed_by_session_id"].clone(),
            full["closed_at"].clone(),
            full["escalated_at"].clone(),
            full["escalation_reason"].clone(),
            json!(blockers.get(&task_id).map_or(&[][..], Vec::as_slice)),
            discovery_payload(full)["state"].clone(),
            candidate_times
                .get(&task_id)
                .cloned()
                .unwrap_or(Value::Null),
            receipts,
            latest.cloned().unwrap_or(Value::Null),
        ];
        compact.push(CompactRow { task_id, row });
    }
    Ok(compact)
}

/// Whether the view is compact, the limit and the offset, or Python's argument error. A
/// compact page holds at most 100 tasks (`tasks/_listing.py:163-173`).
pub(super) fn paging<R>(
    arguments: &Arguments<R>,
    default_limit: i64,
) -> Result<(bool, i64, usize), Value> {
    let refusal = || error("Use view=default|compact, offset >= 0, limit >= 1");
    let compact = match arguments.str("view").unwrap_or("default") {
        "default" => false,
        "compact" => true,
        _ => return Err(refusal()),
    };
    let limit = arguments.int("limit").unwrap_or(default_limit);
    let offset = arguments.int("offset").unwrap_or(0);
    let offset = usize::try_from(offset).map_err(|_| refusal())?;
    if limit < 1 {
        return Err(refusal());
    }
    Ok((
        compact,
        if compact { limit.min(100) } else { limit },
        offset,
    ))
}

/// Sets `next_offset` when the page was not cut and more tasks follow it.
pub(super) fn continue_page(result: &mut Value, shown: usize, offset: usize, total: i64) {
    let next = offset + shown;
    if shown > 0
        && result["next_offset"].is_null()
        && i64::try_from(next).is_ok_and(|next| next < total)
    {
        result["next_offset"] = json!(next);
    }
}

/// The default view of a page (`tasks/_listing.py:199`).
fn discovery_page(rows: &[(Value, Value)]) -> Value {
    let tasks: Vec<Value> = rows
        .iter()
        .map(|(full, _)| discovery_payload(full))
        .collect();
    json!({"tasks": tasks, "count": rows.len()})
}

pub(super) async fn list_tasks(
    pool: Arc<Pool>,
    context: ToolContext,
    arguments: Arguments<ListTasks>,
) -> Result<Value, ToolError> {
    let mut client = pool.get().await.map_err(pool_failure)?;
    let project = match scope::project_filter(&client, &context, &arguments).await? {
        Ok(project) => project,
        Err(error) => return Ok(refused(error)),
    };
    let project = project.as_deref();
    let (compact, limit, offset) = match paging(&arguments, 50) {
        Ok(paging) => paging,
        Err(error) => return Ok(error),
    };
    let limit = usize::try_from(limit).unwrap_or(usize::MAX);
    let text = |key: &str| arguments.str(key).filter(|text| !text.is_empty());
    let updated_since = match text("updated_since").map(isoformat::aware).transpose() {
        Ok(since) => since,
        Err(message) => return Ok(error(&message)),
    };
    if let Some(refs) = arguments.strings("refs") {
        return listed_refs(&client, &context, project, &refs, (compact, limit, offset)).await;
    }
    let parent = match scope::parent_id(&client, &context, &arguments, project).await? {
        Ok(parent) => parent,
        Err(error) => return Ok(refused(format!("Invalid parent_task_id: {error}"))),
    };
    let task_types = text("task_type")
        .map(task_type_filter_values)
        .transpose()
        .map_err(ToolError::InvalidArguments)?;
    let labels = arguments.strings("labels");
    let filters = ListFilters {
        project,
        parent: parent.as_deref(),
        priority: priority(&arguments),
        claimed: arguments.bool("claimed"),
        closed: arguments.bool("closed"),
        escalated: arguments.bool("escalated"),
        task_types: task_types.as_deref(),
        label: text("label"),
        labels: labels.as_deref(),
        title_contains: text("title_like"),
        updated_since,
        state: arguments.str("state"),
        candidate: arguments.bool("candidate"),
        sort: sort(arguments.str("sort_by")).map_err(ToolError::InvalidArguments)?,
        ..ListFilters::default()
    };
    let page = list_tasks_snapshot(&mut client, &filters, limit, offset)
        .await
        .map_err(raised)?;
    let mut result = if compact {
        let rows = compact_rows(&client, &page.rows).await.map_err(raised)?;
        let mut result = compact_page(rows, offset, None, Some(page.total));
        continue_page(&mut result, page.rows.len(), offset, page.total);
        result
    } else {
        discovery_page(&page.rows)
    };
    if parent.is_some() {
        // The parent's open tasks, whatever state the page was filtered by.
        let open = ListFilters {
            claimed: None,
            closed: Some(false),
            escalated: None,
            updated_since: None,
            state: None,
            candidate: None,
            sort: TaskSort::CreatedAt,
            ..filters
        };
        let open = list_tasks_snapshot(&mut client, &open, 0, 0)
            .await
            .map_err(raised)?;
        result["open_count"] = json!(open.total);
    }
    Ok(result)
}

/// The page of named tasks (`tasks/_listing.py:174-215`): `offset` counts the caller's refs,
/// and a ref that names no task is reported beside the page.
async fn listed_refs(
    client: &Client,
    context: &ToolContext,
    project: Option<&str>,
    refs: &[&str],
    (compact, limit, offset): (bool, usize, usize),
) -> Result<Value, ToolError> {
    if refs.len() > 100 {
        return Ok(error("Resolve at most 100 refs per call"));
    }
    let end = offset.saturating_add(limit);
    let (mut ids, mut positions, mut errors) = (Vec::new(), Vec::new(), Vec::new());
    for (position, reference) in refs.iter().enumerate().take(end).skip(offset) {
        match scope::task_id(client, context, reference, project).await? {
            Ok(id) => {
                ids.push(Uuid::parse_str(&id).map_err(raised)?);
                positions.push(position);
            }
            Err(error) => {
                errors.push(json!({"ref": reference, "error": error, "offset": position}));
            }
        }
    }
    let rows = hydrate(client, &ids).await.map_err(raised)?;
    let mut result = if compact {
        let total = i64::try_from(refs.len()).ok();
        let rows = compact_rows(client, &rows).await.map_err(raised)?;
        compact_page(rows, offset, Some(errors.clone()), total)
    } else {
        discovery_page(&rows)
    };
    let cut = result["next_offset"]
        .as_u64()
        .and_then(|next| positions.get(usize::try_from(next).ok()?.checked_sub(offset)?));
    if let Some(&next) = cut {
        result["next_offset"] = json!(next);
        if !errors.is_empty() {
            errors.retain(|error| error["offset"].as_u64().is_some_and(|at| at < next as u64));
            result["ref_errors"] = Value::Array(errors);
        }
        return Ok(result);
    }
    if end < refs.len() {
        result["next_offset"] = json!(end);
    }
    if !compact && !errors.is_empty() {
        result["ref_errors"] = Value::Array(errors);
    }
    Ok(result)
}

/// The sort an explicit `sort_by` names, ascending (`storage/tasks/_queries.py:163-189`).
pub(crate) fn sort(name: Option<&str>) -> Result<TaskSort, String> {
    Ok(match name {
        None => TaskSort::Default,
        Some("hierarchy") => TaskSort::Hierarchy,
        Some("updated_at") => TaskSort::UpdatedAt,
        Some("created_at") => TaskSort::CreatedAt,
        Some("closed_at") => TaskSort::ClosedAt,
        Some("priority") => TaskSort::Priority,
        Some(other) => {
            return Err(format!(
                "Unknown sort_by {}; expected one of: hierarchy, closed_at, created_at, \
                 priority, updated_at",
                python_repr(other)
            ));
        }
    })
}

/// `TASK_TYPE_CHOICES` (`tasks/task_types.py:6-17`).
pub(crate) const TASK_TYPES: [&str; 10] = [
    "task",
    "bug",
    "feature",
    "epic",
    "chore",
    "refactor",
    "simple_fix",
    "research_spike",
    "architecture_doc",
    "prd_doc",
];

/// `TASK_TYPE_ALIASES` (`tasks/task_types.py:19-27`).
pub(crate) const TASK_TYPE_ALIASES: [(&str, &str); 7] = [
    ("documentation", "chore"),
    ("docs", "chore"),
    ("fix", "simple_fix"),
    ("nit", "simple_fix"),
    ("performance", "task"),
    ("research", "research_spike"),
    ("test", "task"),
];

/// The stored values a task type filter matches: the canonical type and its aliases.
pub(crate) fn task_type_filter_values(task_type: &str) -> Result<Vec<&'static str>, String> {
    let lowered = task_type.to_lowercase();
    let raw = lowered.trim();
    let named = TASK_TYPE_ALIASES
        .iter()
        .find(|(alias, _)| *alias == raw)
        .map_or(raw, |(_, canonical)| canonical);
    let Some(canonical) = TASK_TYPES.into_iter().find(|known| *known == named) else {
        return Err(format!(
            "Invalid task_type '{task_type}'. Expected one of: {}.",
            TASK_TYPES.join(", ")
        ));
    };
    let aliases = TASK_TYPE_ALIASES
        .iter()
        .filter(|(_, target)| *target == canonical)
        .map(|(alias, _)| *alias);
    Ok(std::iter::once(canonical).chain(aliases).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Python: `len(json.dumps({"a": [1, {"b": "é"}], "c": {}, "d": []}, indent=2).encode())`
    /// is 77.
    #[test]
    fn pretty_len_matches_python_indent_two() {
        let value = json!({"a": [1, {"b": "é"}], "c": {}, "d": []});
        assert_eq!(pretty_len(&value, 0), 77);
    }
}
