//! Memory-owned session reads.

use std::borrow::Cow;

use gobby_core::{
    domain_error::DomainError,
    postgres_pool::{Pool, RowError, TransactionError},
};
use serde_json::Value;
use uuid::Uuid;

use crate::write::policy::py_strip;

/// The session memory snippets displayed in summary context.
/// As in Python, any read or formatting failure yields an empty summary.
pub async fn summary_context(pool: &Pool, session_id: Uuid) -> String {
    let rows = pool
        .transaction(None, async |tx| {
            tx.query(
                "SELECT content, tags::text, memory_type FROM memories
                 WHERE source_session_id = $1 ORDER BY created_at DESC LIMIT 20",
                &[&session_id],
            )
            .await?
            .iter()
            .map(|row| {
                Ok((
                    row.try_get::<_, Option<String>>(0)?,
                    row.try_get::<_, Option<String>>(1)?,
                    row.try_get::<_, Option<String>>(2)?,
                ))
            })
            .collect::<Result<Vec<_>, RowError>>()
            .map_err(TransactionError::from)
        })
        .await;
    let Ok(rows) = rows else {
        log::debug!("Failed to read session memories");
        return String::new();
    };

    let mut lines = Vec::with_capacity(rows.len());
    for (content, tags, memory_type) in rows {
        let content = py_strip(content.as_deref().unwrap_or("None"));
        let content = if content.chars().count() > 200 {
            Cow::Owned(format!(
                "{}...",
                content.chars().take(197).collect::<String>()
            ))
        } else {
            Cow::Borrowed(content)
        };
        let mut tags = tags.unwrap_or_default();
        if let Ok(Value::Array(values)) = serde_json::from_str::<Value>(&tags) {
            let Some(strings) = values.iter().map(Value::as_str).collect::<Option<Vec<_>>>() else {
                log::debug!("Failed to format session memory tags");
                return String::new();
            };
            tags = strings.join(", ");
        }
        let memory_type = memory_type
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("fact");
        let mut line = format!("- [{memory_type}] {content}");
        if !tags.is_empty() {
            line.push_str(&format!(" (tags: {tags})"));
        }
        lines.push(line);
    }
    lines.join("\n")
}

/// The number of memory rows that reference a session, including deleted rows.
pub async fn memories_created(
    pool: &Pool,
    session_id: Uuid,
    project_id: Option<Uuid>,
) -> Result<i64, DomainError> {
    pool.transaction(None, async |tx| {
        let row = tx
            .query_one(
                "SELECT COUNT(*) FROM memories WHERE source_session_id = $1
                 AND ($2::uuid IS NULL OR project_id = $2)",
                &[&session_id, &project_id],
            )
            .await?;
        row.try_get(0).map_err(TransactionError::from)
    })
    .await
    .map_err(DomainError::internal)
}
