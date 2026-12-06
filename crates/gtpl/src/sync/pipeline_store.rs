//! Publication storage for bundled pipelines.

use std::collections::HashSet;

use tokio_postgres::{Client, Error};

use super::pipelines::PipelineTemplate;
use super::revisions::touch_revision;

pub(super) enum Publication {
    Created,
    Updated,
    Skipped,
}

pub(super) async fn publish(
    client: &mut Client,
    pipeline: &PipelineTemplate,
) -> Result<Publication, Error> {
    let body = pipeline.body.to_string();
    let tags = serde_json::to_string(&pipeline.tags).expect("serialize string tags");
    let mut txn = client.transaction().await?;
    let existing = txn
        .query_opt(
            "SELECT id::text, source, COALESCE(tags ? 'gobby', false),
                    deleted_at IS NOT NULL, definition_json IS DISTINCT FROM $2::text::jsonb
             FROM pipeline_definitions WHERE name = $1 AND project_id IS NULL
             LIMIT 1 FOR UPDATE",
            &[&pipeline.name, &body],
        )
        .await?;
    let Some(existing) = existing else {
        txn.execute(
            "INSERT INTO pipeline_definitions
                (id, name, description, enabled, version, definition_json, tags)
             VALUES (gen_random_uuid(), $1, $2, $3, $4, $5::text::jsonb, $6::text::jsonb)",
            &[
                &pipeline.name,
                &pipeline.description,
                &pipeline.enabled,
                &pipeline.version,
                &body,
                &tags,
            ],
        )
        .await?;
        touch_revision(&txn, "pipelines").await?;
        txn.commit().await?;
        return Ok(Publication::Created);
    };
    let id: &str = existing.get(0);
    let source: &str = existing.get(1);
    let tagged: bool = existing.get(2);
    let deleted: bool = existing.get(3);
    let body_changed: bool = existing.get(4);
    if !tagged || !matches!(source, "installed" | "template") || (deleted && !body_changed) {
        txn.commit().await?;
        return Ok(Publication::Skipped);
    }

    // Restore and source migration are distinct registry mutations in the
    // Python writer. Their revisions and notifications remain distinct.
    if deleted {
        txn.execute(
            "UPDATE pipeline_definitions
             SET deleted_at = NULL, updated_at = clock_timestamp() WHERE id = $1::text::uuid",
            &[&id],
        )
        .await?;
        touch_revision(&txn, "pipelines").await?;
        txn.commit().await?;
        txn = client.transaction().await?;
    }
    let mut migrated = false;
    if source == "template" {
        migrated = txn
            .execute(
                "UPDATE pipeline_definitions SET source = 'installed', updated_at = clock_timestamp()
                 WHERE id = $1::text::uuid AND deleted_at IS NULL AND project_id IS NULL
                   AND source = 'template' AND tags ? 'gobby'",
                &[&id],
            )
            .await?
            > 0;
        if migrated {
            touch_revision(&txn, "pipelines").await?;
        }
        txn.commit().await?;
        txn = client.transaction().await?;
    }
    let updated = txn
        .execute(
            "UPDATE pipeline_definitions
             SET description = $2, enabled = CASE WHEN enabled_pinned THEN enabled ELSE $3 END,
                 version = $4, definition_json = $5::text::jsonb, tags = $6::text::jsonb,
                 updated_at = clock_timestamp()
             WHERE id = $1::text::uuid AND deleted_at IS NULL AND project_id IS NULL
               AND source = 'installed' AND tags ? 'gobby'
               AND (description IS DISTINCT FROM $2 OR (NOT enabled_pinned AND enabled IS DISTINCT FROM $3)
                    OR version IS DISTINCT FROM $4 OR definition_json IS DISTINCT FROM $5::text::jsonb
                    OR tags IS DISTINCT FROM $6::text::jsonb)",
            &[
                &id,
                &pipeline.description,
                &pipeline.enabled,
                &pipeline.version,
                &body,
                &tags,
            ],
        )
        .await?
        > 0;
    if updated {
        touch_revision(&txn, "pipelines").await?;
    }
    txn.commit().await?;
    Ok(if updated || deleted || migrated {
        Publication::Updated
    } else {
        Publication::Skipped
    })
}

pub(super) async fn retire_missing(
    client: &mut Client,
    names: &HashSet<String>,
    orphaned: &mut usize,
) -> Result<(), Error> {
    let rows = client
        .query(
            "SELECT id::text, name, updated_at::text FROM pipeline_definitions
             WHERE project_id IS NULL AND deleted_at IS NULL AND source = 'installed'
               AND tags ? 'gobby' ORDER BY name",
            &[],
        )
        .await?;
    for row in rows {
        if names.contains(row.get::<_, &str>(1)) {
            continue;
        }
        let id: &str = row.get(0);
        let updated_at: &str = row.get(2);
        let txn = client.transaction().await?;
        let count = txn
            .execute(
                "UPDATE pipeline_definitions SET deleted_at = statement_timestamp(), updated_at = statement_timestamp()
                 WHERE id = $1::text::uuid AND project_id IS NULL AND deleted_at IS NULL
                   AND source = 'installed' AND tags ? 'gobby' AND updated_at = $2::text::timestamptz",
                &[&id, &updated_at],
            )
            .await?;
        if count > 0 {
            touch_revision(&txn, "pipelines").await?;
        }
        txn.commit().await?;
        *orphaned += usize::from(count > 0);
    }
    Ok(())
}
