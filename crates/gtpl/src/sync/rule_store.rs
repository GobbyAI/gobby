//! Database mutations for rule publication and disposition migration.

use std::collections::HashSet;

use serde_json::Value;
use tokio_postgres::{Client, Error, Transaction};

pub(super) const BUNDLED_TAG: &str = "gobby";
const PROJECT_IMPORT_TAG: &str = "project-workflow-import";

pub(super) struct RuleWrite<'a> {
    pub name: &'a str,
    pub definition: PreparedRule,
    pub project_id: Option<&'a str>,
    pub sources: Option<&'a Value>,
    pub sync_tag: &'a str,
    pub override_bundled: bool,
}

pub(super) struct PreparedRule {
    pub body: Value,
    pub description: Option<String>,
    pub enabled: bool,
    pub priority: String,
    pub tags: Vec<Value>,
}

pub(super) enum Publication {
    Created,
    Updated,
    Skipped,
}

struct ExistingRule {
    id: String,
    project_id: Option<String>,
    source: String,
    tags: Option<String>,
    deleted: bool,
}

impl ExistingRule {
    fn managed_by(&self, rule: &RuleWrite<'_>) -> bool {
        let scope = self.project_id.as_deref();
        self.source == "installed"
            && (scope.is_none() || scope == rule.project_id)
            && (has_tag(self.tags.as_deref(), rule.sync_tag)
                || (scope.is_some()
                    && scope == rule.project_id
                    && has_tag(self.tags.as_deref(), PROJECT_IMPORT_TAG)))
    }
}

fn has_tag(tags: Option<&str>, tag: &str) -> bool {
    tags.and_then(|tags| serde_json::from_str::<Vec<Value>>(tags).ok())
        .is_some_and(|tags| tags.iter().any(|value| value.as_str() == Some(tag)))
}

pub(super) async fn bundled_collision(
    client: &Client,
    name: &str,
    tag: &str,
) -> Result<bool, Error> {
    if tag == BUNDLED_TAG {
        return Ok(false);
    }
    let row = client
        .query_opt(
            "SELECT tags::text FROM rule_definitions
             WHERE name = $1 AND project_id IS NULL AND deleted_at IS NULL",
            &[&name],
        )
        .await?;
    Ok(row.is_some_and(|row| has_tag(row.get::<_, Option<&str>>(0), BUNDLED_TAG)))
}

pub(super) async fn publish(
    client: &mut Client,
    mut rule: RuleWrite<'_>,
) -> Result<Publication, Error> {
    let mut txn = client.transaction().await?;
    let existing = txn
        .query_opt(
            "SELECT id::text, project_id::text, source, tags::text, deleted_at IS NOT NULL
             FROM rule_definitions
             WHERE name = $1 AND (project_id IS NULL OR project_id = $2::text::uuid)
             ORDER BY project_id NULLS LAST LIMIT 1 FOR UPDATE",
            &[&rule.name, &rule.project_id],
        )
        .await?
        .map(|row| ExistingRule {
            id: row.get(0),
            project_id: row.get(1),
            source: row.get(2),
            tags: row.get(3),
            deleted: row.get(4),
        })
        .filter(|row| !rule.override_bundled || row.project_id.as_deref() == rule.project_id);

    if let Some(existing) = &existing
        && rule.override_bundled
        && has_tag(existing.tags.as_deref(), BUNDLED_TAG)
        && !rule
            .definition
            .tags
            .iter()
            .any(|value| value.as_str() == Some(BUNDLED_TAG))
    {
        rule.definition.tags.push(Value::from(BUNDLED_TAG));
    }

    let body = rule.definition.body.to_string();
    let sources = rule.sources.map(Value::to_string);
    let tags = Value::Array(std::mem::take(&mut rule.definition.tags)).to_string();
    if let Some(existing) = existing {
        if rule.override_bundled || existing.managed_by(&rule) {
            let updated = txn
                .execute(
                    "UPDATE rule_definitions
                     SET project_id = $2::text::uuid, definition_json = $3::text::jsonb,
                         description = $4, enabled = CASE WHEN enabled_pinned THEN enabled ELSE $5 END,
                         priority = $6::text::numeric::integer, sources = $7::text::jsonb, tags = $8::text::jsonb,
                         deleted_at = NULL, updated_at = clock_timestamp()
                     WHERE id = $1::text::uuid AND (
                         deleted_at IS NOT NULL OR project_id IS DISTINCT FROM $2::text::uuid
                         OR definition_json IS DISTINCT FROM $3::text::jsonb
                         OR description IS DISTINCT FROM $4
                         OR (NOT enabled_pinned AND enabled IS DISTINCT FROM $5)
                         OR priority IS DISTINCT FROM $6::text::numeric::integer
                         OR sources IS DISTINCT FROM $7::text::jsonb
                         OR tags IS DISTINCT FROM $8::text::jsonb)",
                    &[
                        &existing.id,
                        &rule.project_id,
                        &body,
                        &rule.definition.description,
                        &rule.definition.enabled,
                        &rule.definition.priority,
                        &sources,
                        &tags,
                    ],
                )
                .await?;
            if updated == 0 {
                txn.commit().await?;
                return Ok(Publication::Skipped);
            }
            touch_rules(&txn).await?;
            txn.commit().await?;
            return Ok(Publication::Updated);
        }
        if !existing.deleted {
            txn.commit().await?;
            return Ok(Publication::Skipped);
        }
        txn.execute(
            "DELETE FROM rule_definitions WHERE id = $1::text::uuid",
            &[&existing.id],
        )
        .await?;
        touch_rules(&txn).await?;
        txn.commit().await?;
        txn = client.transaction().await?;
    }

    txn.execute(
        "INSERT INTO rule_definitions
             (id, name, project_id, definition_json, description, enabled, priority, sources, tags)
         VALUES (gen_random_uuid(), $1, $2::text::uuid, $3::text::jsonb, $4, $5, $6::text::numeric::integer,
                 $7::text::jsonb, $8::text::jsonb)",
        &[
            &rule.name,
            &rule.project_id,
            &body,
            &rule.definition.description,
            &rule.definition.enabled,
            &rule.definition.priority,
            &sources,
            &tags,
        ],
    )
    .await?;
    touch_rules(&txn).await?;
    txn.commit().await?;
    Ok(Publication::Created)
}

pub(super) async fn retire_missing(
    client: &mut Client,
    on_disk: &HashSet<(String, Option<String>)>,
    tag: &str,
    project_id: Option<&str>,
    orphaned: &mut usize,
) -> Result<(), Error> {
    let rows = client
        .query(
            "SELECT id::text, name, project_id::text, updated_at::text
             FROM rule_definitions
             WHERE deleted_at IS NULL AND source = 'installed' AND tags ? $1
                 AND (project_id IS NULL OR project_id = $2::text::uuid)
             ORDER BY name",
            &[&tag, &project_id],
        )
        .await?;
    for row in rows {
        if on_disk.contains(&(row.get(1), row.get(2))) {
            continue;
        }
        let id: &str = row.get(0);
        let stamp: &str = row.get(3);
        let txn = client.transaction().await?;
        let count = txn
            .execute(
                "UPDATE rule_definitions
                 SET deleted_at = clock_timestamp(), updated_at = clock_timestamp()
                 WHERE id = $1::text::uuid AND deleted_at IS NULL
                     AND updated_at = $2::text::timestamptz",
                &[&id, &stamp],
            )
            .await?;
        if count > 0 {
            touch_rules(&txn).await?;
        }
        txn.commit().await?;
        *orphaned += usize::from(count > 0);
    }
    Ok(())
}

pub(super) async fn touch_rules(txn: &Transaction<'_>) -> Result<(), Error> {
    let row = txn
        .query_one(
            "INSERT INTO definition_revisions (domain, revision) VALUES ('rules', 1)
             ON CONFLICT (domain) DO UPDATE
                 SET revision = definition_revisions.revision + 1, updated_at = NOW()
             RETURNING revision",
            &[],
        )
        .await?;
    let revision: i64 = row.get(0);
    txn.execute(
        "SELECT pg_notify('gobby_definition_revisions', $1)",
        &[&format!("rules:{revision}")],
    )
    .await?;
    Ok(())
}

pub(super) fn database_error(error: &Error) -> String {
    error
        .as_db_error()
        .map_or_else(|| error.to_string(), |error| error.message().to_owned())
}
