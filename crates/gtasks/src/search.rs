use gobby_core::search::keyword::{Filter, SearchError, TableSpec, search_async};
use tokio_postgres::Client;

const TASKS: TableSpec = TableSpec {
    name: "tasks",
    aliases: &[],
    columns: &["title", "description"],
    tie_break: &["id"],
    active_column: None,
};

#[derive(Default)]
pub struct SearchFilters<'a> {
    pub project: Option<&'a str>,
    pub task_type: Option<&'a str>,
    pub priority: Option<i32>,
    pub parent: Option<&'a str>,
    pub category: Option<&'a str>,
}

pub async fn search_tasks(
    client: &mut Client,
    project: &str,
    query: &str,
    limit: usize,
    min_score: f64,
) -> Result<Vec<(String, f64)>, SearchError> {
    let filters = SearchFilters {
        project: Some(project),
        ..SearchFilters::default()
    };
    search_filtered(client, &filters, query, limit, min_score).await
}

pub async fn search_filtered(
    client: &mut Client,
    filters: &SearchFilters<'_>,
    query: &str,
    limit: usize,
    min_score: f64,
) -> Result<Vec<(String, f64)>, SearchError> {
    let mut sql_filters = [
        ("project_id", filters.project),
        ("task_type", filters.task_type),
        ("parent_task_id", filters.parent),
        ("category", filters.category),
    ]
    .into_iter()
    .filter_map(|(key, value)| value.map(|value| Filter::Equals(key, value)))
    .collect::<Vec<_>>();
    if let Some(priority) = filters.priority {
        sql_filters.push(Filter::EqualsInteger("priority", priority));
    }
    let fetch_limit = if min_score > 0.0 {
        limit.saturating_mul(3)
    } else {
        limit
    };
    let fetch_limit = i64::try_from(fetch_limit).unwrap_or(i64::MAX);
    let results = search_async(client, &TASKS, query, fetch_limit, &sql_filters, None).await?;
    Ok(results
        .into_iter()
        .filter(|(_, score)| *score >= min_score)
        .take(limit)
        .collect())
}
