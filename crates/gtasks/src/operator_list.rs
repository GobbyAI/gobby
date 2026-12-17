//! Dormant operator task reads.

use std::collections::HashMap;

use axum::http::StatusCode;
use gobby_core::admission::{Admission, Caller, Refusal};
use serde::Serialize;
use serde_json::{Value, json};
use tokio_postgres::{Client, Error, GenericClient, IsolationLevel};
use uuid::Uuid;

use crate::query::{
    ListFilters, PageLimit, QueueFilters, TaskQueue, hydrate, list_page, queue_on_snapshot,
};

mod http;
pub use http::router;

pub fn authorize(admission: &Admission) -> Result<(), Refusal> {
    match admission {
        Admission::Admitted(Caller::ApiKey { .. } | Caller::BreakGlass) => Ok(()),
        Admission::Admitted(
            Caller::Browser { .. }
            | Caller::BrowserConfined(_)
            | Caller::Agent(_)
            | Caller::AgentRenewal(_)
            | Caller::RuntimeGrant(_)
            | Caller::Internal { .. }
            | Caller::DaemonOwned { .. },
        ) => Err(Refusal::new(
            StatusCode::FORBIDDEN,
            Some("route_not_permitted"),
        )),
        Admission::Rejected(refusal) => Err(refusal.clone()),
        Admission::Unauthenticated => {
            Err(Refusal::new(StatusCode::UNAUTHORIZED, Some("missing_auth")))
        }
    }
}

#[derive(Serialize)]
pub struct Listing {
    pub rows: Vec<Value>,
    pub ancestors: Vec<Value>,
    pub projects: HashMap<String, String>,
    pub sessions: HashMap<String, String>,
}

pub async fn list(
    client: &mut Client,
    filters: &ListFilters<'_>,
    limit: usize,
    include_ancestors: bool,
) -> Result<Listing, Error> {
    snapshot(
        client,
        filters,
        Selection::List(PageLimit::Count(limit)),
        include_ancestors,
        false,
    )
    .await
}

enum Selection {
    List(PageLimit),
    Queue(TaskQueue, i64),
}

async fn snapshot(
    client: &mut Client,
    filters: &ListFilters<'_>,
    selection: Selection,
    include_ancestors: bool,
    include_display: bool,
) -> Result<Listing, Error> {
    let transaction = client
        .build_transaction()
        .isolation_level(IsolationLevel::RepeatableRead)
        .read_only(true)
        .start()
        .await?;
    let page = match selection {
        Selection::List(limit) => list_page(&transaction, filters, limit, 0).await?,
        Selection::Queue(queue, limit) => {
            let queue_filters = QueueFilters {
                project: filters.project,
                priority: filters.priority,
                task_type: filters
                    .task_types
                    .and_then(|task_types| task_types.first().copied()),
                ..QueueFilters::default()
            };
            queue_on_snapshot(&transaction, queue, &queue_filters, limit, 0).await?
        }
    };
    let rows: Vec<_> = page.rows.into_iter().map(|(full, _)| full).collect();
    let ancestors = if include_ancestors && !rows.is_empty() {
        ancestors(&transaction, filters.project, &rows).await?
    } else {
        Vec::new()
    };
    let (projects, sessions) = if include_display && !rows.is_empty() {
        let project_ids = field_values(&rows, &ancestors, |row| &row["project_id"]);
        let projects = project_names(&transaction, &project_ids).await?;
        let session_ids = field_values(&rows, &ancestors, |row| &row["state"]["owner_session_id"]);
        let sessions = crate::http::session_refs(&transaction, session_ids)
            .await?
            .into_iter()
            .map(|(id, (reference, _))| (id, reference))
            .collect();
        (projects, sessions)
    } else {
        (HashMap::new(), HashMap::new())
    };
    transaction.commit().await?;
    Ok(Listing {
        rows,
        ancestors,
        projects,
        sessions,
    })
}

fn field_values(
    rows: &[Value],
    ancestors: &[Value],
    field: impl Fn(&Value) -> &Value,
) -> Vec<String> {
    let mut values: Vec<_> = rows
        .iter()
        .chain(ancestors)
        .filter_map(|row| field(row).as_str().map(str::to_owned))
        .collect();
    values.sort_unstable();
    values.dedup();
    values
}

async fn project_names(
    client: &impl GenericClient,
    ids: &[String],
) -> Result<HashMap<String, String>, Error> {
    client
        .query(
            "SELECT id::text, name FROM projects WHERE id::text = ANY($1)",
            &[&ids],
        )
        .await?
        .iter()
        .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
        .collect()
}

async fn ancestors(
    client: &impl GenericClient,
    project: Option<&str>,
    rows: &[Value],
) -> Result<Vec<Value>, Error> {
    let primary: Vec<_> = rows
        .iter()
        .filter_map(|row| row["id"].as_str())
        .filter_map(|id| Uuid::parse_str(id).ok())
        .collect();
    let ids = client
        .query(
            "WITH RECURSIVE lineage(id, parent_task_id) AS (
            SELECT p.id, p.parent_task_id FROM tasks t JOIN tasks p ON p.id = t.parent_task_id
            WHERE t.id = ANY($1) AND ($2::text IS NULL OR p.project_id = $2::text::uuid)
            UNION
            SELECT p.id, p.parent_task_id FROM lineage l JOIN tasks p ON p.id = l.parent_task_id
            WHERE $2::text IS NULL OR p.project_id = $2::text::uuid
         )
         SELECT id FROM lineage WHERE NOT (id = ANY($1)) ORDER BY id",
            &[&primary, &project],
        )
        .await?
        .iter()
        .map(|row| row.try_get(0))
        .collect::<Result<Vec<Uuid>, _>>()?;
    Ok(hydrate(client, &ids)
        .await?
        .into_iter()
        .map(|(full, _)| full)
        .collect())
}

#[derive(Serialize)]
pub struct PrefixMatches {
    pub count: i64,
    pub matches: Vec<Value>,
}

pub async fn resolve_prefix(client: &Client, prefix: &str) -> Result<PrefixMatches, Error> {
    let prefix = prefix.trim();
    if prefix.is_empty() || prefix.contains('\0') {
        return Ok(PrefixMatches {
            count: 0,
            matches: Vec::new(),
        });
    }
    let pattern = prefix
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
        + "%";
    let rows = client
        .query(
            "SELECT id::text, title, count(*) OVER () FROM tasks
         WHERE id::text LIKE $1 ESCAPE E'\\\\' ORDER BY id LIMIT 5",
            &[&pattern],
        )
        .await?;
    let count = rows
        .first()
        .map(|row| row.try_get(2))
        .transpose()?
        .unwrap_or(0);
    let matches = rows
        .iter()
        .map(|row| {
            let id: &str = row.try_get(0)?;
            let title: &str = row.try_get(1)?;
            Ok(json!({"id": id, "title": title}))
        })
        .collect::<Result<_, Error>>()?;
    Ok(PrefixMatches { count, matches })
}
