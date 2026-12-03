//! Storage reconciliation for bundled variable defaults.

use std::collections::HashSet;

use serde_json::{Number, Value};
use tokio_postgres::{Client, Error, Row};

use super::BUNDLED_TAG;
use super::python_value::value_repr;
use super::revisions::touch_revision;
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
    fn from_row(row: &Row) -> Self {
        let source: &str = row.get(1);
        let tags = decoded_tags(row.get(7));
        Self {
            id: row.get(0),
            managed: source == "installed" && has_bundled_tag(&tags),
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
    client: &mut Client,
    variable: &VariableTemplate<'_>,
) -> Result<Publication, Error> {
    let value = (!variable.default_value.is_null()).then(|| variable.default_value.to_string());
    let tags = variable.tags.to_string();
    let mut txn = client.transaction().await?;
    let Some(row) = txn.query_opt(LOCK_GLOBAL, &[&variable.name]).await? else {
        txn.execute(
            "INSERT INTO session_variable_defaults (id, name, description, enabled, default_value, tags)
             VALUES (gen_random_uuid(), $1, $2, $3, $4::text::jsonb, $5::text::jsonb)",
            &[&variable.name, &variable.description, &variable.enabled, &value, &tags],
        ).await?;
        touch_revision(&txn, DOMAIN).await?;
        txn.commit().await?;
        return Ok(Publication::Created);
    };
    let mut existing = Existing::from_row(&row);
    if !existing.managed {
        txn.commit().await?;
        return Ok(Publication::Skipped);
    }

    // Python records restoration and any following refresh as distinct revisions.
    let restored = existing.deleted;
    if restored {
        txn.execute(
            "UPDATE session_variable_defaults SET deleted_at = NULL, updated_at = clock_timestamp()
             WHERE id = $1::text::uuid AND project_id IS NULL",
            &[&existing.id],
        )
        .await?;
        touch_revision(&txn, DOMAIN).await?;
        txn.commit().await?;
        txn = client.transaction().await?;

        let Some(row) = txn.query_opt(LOCK_GLOBAL, &[&variable.name]).await? else {
            return Ok(Publication::Updated);
        };
        let current = Existing::from_row(&row);
        if current.id != existing.id || !current.managed || current.deleted {
            return Ok(Publication::Updated);
        }
        existing = current;
    }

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
                &value,
                &variable.description,
                &variable.enabled,
                &tags_changed,
                &tags,
            ],
        )
        .await?;
        touch_revision(&txn, DOMAIN).await?;
    }
    txn.commit().await?;
    Ok(if updated || restored {
        Publication::Updated
    } else {
        Publication::Skipped
    })
}

pub(super) async fn retire_missing(
    client: &mut Client,
    on_disk: &HashSet<String>,
    orphaned: &mut usize,
) -> Result<(), Error> {
    let candidates = client
        .query(
            "SELECT id::text, name, tags::text FROM session_variable_defaults
         WHERE project_id IS NULL AND source = 'installed' AND deleted_at IS NULL ORDER BY name",
            &[],
        )
        .await?;
    for row in candidates {
        let name: &str = row.get(1);
        let tags: Option<&str> = row.get(2);
        if on_disk.contains(name) || !has_bundled_tag(&decoded_tags(tags)) {
            continue;
        }
        let id: &str = row.get(0);
        let txn = client.transaction().await?;
        let changed = txn.execute(
            "UPDATE session_variable_defaults SET deleted_at = clock_timestamp(), updated_at = clock_timestamp()
             WHERE id = $1::text::uuid AND project_id IS NULL AND source = 'installed'
               AND deleted_at IS NULL AND name = $2 AND tags IS NOT DISTINCT FROM $3::text::jsonb",
            &[&id, &name, &tags],
        ).await? > 0;
        if changed {
            touch_revision(&txn, DOMAIN).await?;
        }
        txn.commit().await?;
        *orphaned += usize::from(changed);
    }
    Ok(())
}

fn has_bundled_tag(tags: &Value) -> bool {
    tags.as_array()
        .is_some_and(|tags| tags.iter().any(|tag| tag == BUNDLED_TAG))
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

fn values_equal(left: &Value, right: &Value) -> bool {
    if left == right {
        return true;
    }
    match (left, right) {
        (Value::Number(left), Value::Number(right)) => numbers_equal(left, right),
        (Value::Bool(value), Value::Number(number))
        | (Value::Number(number), Value::Bool(value)) => {
            numbers_equal(&Number::from(u8::from(*value)), number)
        }
        (Value::Array(left), Value::Array(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .zip(right)
                    .all(|(left, right)| values_equal(left, right))
        }
        (Value::Object(left), Value::Object(right)) => {
            left.len() == right.len()
                && left.iter().all(|(name, left)| {
                    right
                        .get(name)
                        .is_some_and(|right| values_equal(left, right))
                })
        }
        _ => false,
    }
}

fn numbers_equal(left: &Number, right: &Number) -> bool {
    let integer = |value: &Number| {
        value
            .as_i64()
            .map(i128::from)
            .or_else(|| value.as_u64().map(i128::from))
    };
    match (integer(left), integer(right)) {
        (Some(left), Some(right)) => left == right,
        (None, None) => left.as_f64() == right.as_f64(),
        (Some(value), None) => right
            .as_f64()
            .is_some_and(|float| float.fract() == 0.0 && float as i128 == value),
        (None, Some(value)) => left
            .as_f64()
            .is_some_and(|float| float.fract() == 0.0 && float as i128 == value),
    }
}
