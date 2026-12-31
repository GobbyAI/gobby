//! Storage reconciliation for bundled variable defaults.

use std::collections::HashSet;

use gobby_core::postgres_pool::{Transaction, TransactionError};
use serde_json::Value;
use tokio_postgres::Row;

use super::python_value::{value_repr, values_equal};
use super::revisions::touch_revision_in_pool;
use super::store_handle::StoreHandle;
use super::variables::VariableTemplate;

const DOMAIN: &str = "variables";
const LOCK_GLOBAL: &str = "SELECT id::text, source, deleted_at IS NOT NULL, default_value::text,
               description, enabled, enabled_pinned, tags::text
        FROM session_variable_defaults
        WHERE project_id IS NULL AND name = $1
        LIMIT 1 FOR UPDATE";

pub(super) enum Publication {
    Created,
    Updated,
    Skipped,
}

struct Existing {
    id: String,
    managed: bool,
    deleted: bool,
    default_value: Value,
    description: Option<String>,
    enabled: bool,
    enabled_pinned: bool,
    tags: Value,
}

impl Existing {
    fn from_row(row: &Row, sync_tag: &str) -> Self {
        let source: &str = row.get(1);
        let tags = decoded_tags(row.get(7));
        Self {
            id: row.get(0),
            managed: source == "installed" && has_tag(&tags, sync_tag),
            deleted: row.get(2),
            default_value: decoded_default(row.get(3)),
            description: row.get(4),
            enabled: row.get(5),
            enabled_pinned: row.get(6),
            tags,
        }
    }
}

pub(super) async fn publish(
    store: StoreHandle<'_, '_>,
    variable: &VariableTemplate<'_>,
) -> Result<Publication, TransactionError> {
    enum FirstWrite {
        Complete(Publication),
        Restored(String),
    }

    let value = (!variable.default_value.is_null()).then(|| variable.default_value.to_string());
    let tags = variable.tags.to_string();
    let first_write = store.transaction(async |txn| {
        let Some(row) = txn.query_opt(LOCK_GLOBAL, &[&variable.name]).await? else {
            txn.execute(
                "INSERT INTO session_variable_defaults (id, name, description, enabled, default_value, tags)
                 VALUES (gen_random_uuid(), $1, $2, $3, $4::text::jsonb, $5::text::jsonb)",
                &[&variable.name, &variable.description, &variable.enabled, &value, &tags],
            ).await?;
            touch_revision_in_pool(txn, DOMAIN).await?;
            return Ok::<_, TransactionError>(FirstWrite::Complete(Publication::Created));
        };
        let existing = Existing::from_row(&row, variable.sync_tag);
        if !existing.managed {
            return Ok(FirstWrite::Complete(Publication::Skipped));
        }
        if existing.deleted {
            txn.execute(
                "UPDATE session_variable_defaults SET deleted_at = NULL, updated_at = clock_timestamp()
                 WHERE id = $1::text::uuid AND project_id IS NULL",
                &[&existing.id],
            ).await?;
            touch_revision_in_pool(txn, DOMAIN).await?;
            return Ok(FirstWrite::Restored(existing.id));
        }
        let updated = refresh(txn, &existing, variable, &value, &tags).await?;
        Ok(FirstWrite::Complete(if updated {
            Publication::Updated
        } else {
            Publication::Skipped
        }))
    }).await?;

    // A restored row is refreshed in a separate transaction and checked again.
    let restored_id = match first_write {
        FirstWrite::Complete(publication) => return Ok(publication),
        FirstWrite::Restored(id) => id,
    };
    store
        .transaction(async |txn| {
            if let Some(row) = txn.query_opt(LOCK_GLOBAL, &[&variable.name]).await? {
                let current = Existing::from_row(&row, variable.sync_tag);
                if current.id == restored_id && current.managed && !current.deleted {
                    refresh(txn, &current, variable, &value, &tags).await?;
                }
            }
            Ok(Publication::Updated)
        })
        .await
}

async fn refresh(
    txn: &Transaction<'_>,
    existing: &Existing,
    variable: &VariableTemplate<'_>,
    value: &Option<String>,
    tags: &str,
) -> Result<bool, TransactionError> {
    let value_changed = !values_equal(&existing.default_value, variable.default_value);
    let description_changed = existing.description.as_deref() != variable.description;
    let enabled_changed = !existing.enabled_pinned && existing.enabled != variable.enabled;
    let tags_changed = &existing.tags != variable.tags;
    let updated = value_changed || description_changed || enabled_changed || tags_changed;
    if updated {
        txn.execute(
            "UPDATE session_variable_defaults SET
                 default_value = CASE WHEN $2 THEN $3::text::jsonb ELSE default_value END,
                 description = $4,
                 enabled = CASE WHEN enabled_pinned THEN enabled ELSE $5 END,
                 tags = CASE WHEN $6 THEN $7::text::jsonb ELSE tags END,
                 updated_at = clock_timestamp()
             WHERE id = $1::text::uuid AND project_id IS NULL AND deleted_at IS NULL",
            &[
                &existing.id,
                &value_changed,
                value,
                &variable.description,
                &variable.enabled,
                &tags_changed,
                &tags,
            ],
        )
        .await?;
        touch_revision_in_pool(txn, DOMAIN).await?;
    }
    Ok(updated)
}

pub(super) async fn retire_missing(
    store: StoreHandle<'_, '_>,
    on_disk: &HashSet<String>,
    sync_tag: &str,
    orphaned: &mut usize,
) -> Result<(), TransactionError> {
    let candidates = store
        .transaction(async |txn| {
            txn.query(
                "SELECT id::text, name, tags::text FROM session_variable_defaults
         WHERE project_id IS NULL AND source = 'installed' AND deleted_at IS NULL ORDER BY name",
                &[],
            )
            .await
        })
        .await?;
    for row in candidates {
        let name: &str = row.get(1);
        let tags: Option<&str> = row.get(2);
        if on_disk.contains(name) || !has_tag(&decoded_tags(tags), sync_tag) {
            continue;
        }
        let id: &str = row.get(0);
        let changed = store.transaction(async |txn| {
            let changed = txn.execute(
            "UPDATE session_variable_defaults SET deleted_at = clock_timestamp(), updated_at = clock_timestamp()
             WHERE id = $1::text::uuid AND project_id IS NULL AND source = 'installed'
               AND deleted_at IS NULL AND name = $2 AND tags IS NOT DISTINCT FROM $3::text::jsonb",
            &[&id, &name, &tags],
        ).await? > 0;
            if changed {
                touch_revision_in_pool(txn, DOMAIN).await?;
            }
            Ok::<_, TransactionError>(changed)
        }).await?;
        *orphaned += usize::from(changed);
    }
    Ok(())
}

fn has_tag(tags: &Value, sync_tag: &str) -> bool {
    tags.as_array()
        .is_some_and(|tags| tags.iter().any(|tag| tag == sync_tag))
}

fn decoded_tags(raw: Option<&str>) -> Value {
    let parsed = parse_json(raw);
    let parsed = match parsed {
        Value::String(encoded) => parse_json(Some(&encoded)),
        parsed => parsed,
    };
    match parsed {
        Value::Array(tags) => Value::Array(
            tags.into_iter()
                .map(|tag| match tag {
                    Value::String(_) => tag,
                    _ => Value::String(value_repr(&tag)),
                })
                .collect(),
        ),
        _ => Value::Null,
    }
}

fn decoded_default(raw: Option<&str>) -> Value {
    let value = parse_json(raw);
    // The Python registry also decodes literal strings that resemble JSON collections.
    if let Value::String(text) = &value
        && text.starts_with(['[', '{'])
        && let Ok(parsed) = serde_json::from_str(text)
    {
        return parsed;
    }
    value
}

fn parse_json(raw: Option<&str>) -> Value {
    raw.and_then(|json| serde_json::from_str(json).ok())
        .unwrap_or(Value::Null)
}
