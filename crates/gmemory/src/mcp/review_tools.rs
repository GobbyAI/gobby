//! Dormant reads for the review-learning tool server.

use std::collections::BTreeSet;

use futures_util::{TryStreamExt, pin_mut};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_postgres::types::ToSql;

use super::descriptors::MemoryToolDescriptor;
use crate::{
    model::normalize_timestamps,
    store::{self, MemoryStore, RECORD},
};

pub(crate) const LIST_CHECK_KEYS: &str = "list_check_keys";

/// Public metadata for the review-learning read-only check-key enumeration.
pub fn list_check_keys_descriptor() -> MemoryToolDescriptor {
    MemoryToolDescriptor {
        name: LIST_CHECK_KEYS,
        brief: "List all check-key identities recorded for a review-lesson class. Requires: lesson_domain, lesson_type",
        description: "List all check-key identities recorded for a review-lesson class.",
        input_schema: json!({
            "type": "object",
            "properties": {
                "lesson_domain": {"type": "string"},
                "lesson_type": {"type": "string"},
                "category": {"type": "string"}
            },
            "required": ["lesson_domain", "lesson_type"]
        }),
    }
}

#[derive(Deserialize)]
struct CheckKeyRequest {
    lesson_domain: String,
    lesson_type: String,
    category: Option<String>,
}

pub(crate) async fn list_check_keys(
    store: &MemoryStore,
    project_id: &str,
    arguments: Value,
) -> Value {
    let Ok(request) = serde_json::from_value::<CheckKeyRequest>(arguments) else {
        return error("Invalid arguments");
    };
    if !matches!(request.lesson_domain.as_str(), "code" | "plan") {
        return error("lesson_domain must be one of: code, plan");
    }
    if request.lesson_type.trim_matches(python_space).is_empty() {
        return error("lesson_types must contain non-empty strings");
    }
    if request
        .category
        .as_deref()
        .is_some_and(|category| category.trim_matches(python_space).is_empty())
    {
        return error("category must be a non-empty string");
    }

    match check_keys(store, project_id, &request).await {
        Ok(keys) => json!({"success": true, "count": keys.len(), "check_keys": keys}),
        Err(failure) => {
            log::warn!("Review-learning check-key read failed: {failure}");
            error("Internal server error")
        }
    }
}

fn error(message: &str) -> Value {
    json!({"success": false, "error": message})
}

fn python_space(character: char) -> bool {
    character.is_whitespace() || matches!(character, '\u{1c}'..='\u{1f}')
}

fn slug(value: &str) -> String {
    let slug = value
        .to_lowercase()
        .split(|character: char| !character.is_ascii_lowercase() && !character.is_ascii_digit())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    if slug.is_empty() {
        "unknown".to_owned()
    } else {
        slug
    }
}

async fn check_keys(
    store: &MemoryStore,
    project_id: &str,
    request: &CheckKeyRequest,
) -> store::Result<BTreeSet<String>> {
    let lesson_slug = slug(&request.lesson_type);
    let category_slug = request.category.as_deref().map(slug);
    let lesson_bytes = request.lesson_type.as_bytes();
    let category_bytes = request.category.as_deref().map(str::as_bytes);
    // Stream one project-only snapshot. The slug suffix hashes the original
    // UTF-8 value when the normalized tag would exceed Python's length limit.
    let sql = format!(
        "WITH class_tags AS (
            SELECT array_agg(prefix || CASE WHEN length(normalized) > max_length THEN
                COALESCE(NULLIF(btrim(left(normalized, max_length - 13), '-'), ''), 'value')
                    || '-' || left(encode(sha256(original), 'hex'), 12)
                ELSE normalized END) AS tags
            FROM (VALUES
                ('lesson-type:', $3::bytea, $4::text, 40),
                ('category:', $5::bytea, $6::text, 48)
            ) AS requested(prefix, original, normalized, max_length)
            WHERE normalized IS NOT NULL
        )
        SELECT {RECORD}::text AS record
        FROM memories AS m CROSS JOIN class_tags
        WHERE m.project_id = $1::text::uuid AND m.is_global IS FALSE
          AND m.deleted_at IS NULL AND m.memory_type = 'pattern'
          AND m.tags ?& (class_tags.tags || ARRAY['review-lesson', 'confirmed', $2::text])"
    );
    let domain_tag = format!("lesson-domain:{}", request.lesson_domain);
    let parameters: [&(dyn ToSql + Sync); 6] = [
        &project_id,
        &domain_tag,
        &lesson_bytes,
        &lesson_slug,
        &category_bytes,
        &category_slug,
    ];
    let connection = store.pool().get().await?;
    let rows = connection.query_raw(sql.as_str(), parameters).await?;
    pin_mut!(rows);
    let mut keys = BTreeSet::new();
    while let Some(row) = rows.try_next().await? {
        let mut record: Value = serde_json::from_str(row.try_get("record")?)?;
        normalize_timestamps(&mut record)?;
        let key = record["tags"].as_array().and_then(|tags| {
            tags.iter()
                .filter_map(Value::as_str)
                .find_map(|tag| tag.strip_prefix("check-key:"))
        });
        if let Some(key) = key.filter(|key| !key.is_empty()) {
            keys.insert(key.to_owned());
        }
    }
    Ok(keys)
}
