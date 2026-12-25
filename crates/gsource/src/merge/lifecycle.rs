use std::path::Path;

use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use serde_json::{Value, json};
use uuid::Uuid;

use super::operation::{self, Error, Owner};
use super::repository::Repository;

const CONFLICT_LIST_LIMIT: i64 = 100;

#[derive(Debug)]
enum LifecycleError {
    Missing,
    Store,
}

impl From<TransactionError> for LifecycleError {
    fn from(_: TransactionError) -> Self {
        Self::Store
    }
}

async fn lock_resolution(tx: &Transaction<'_>, id: Uuid) -> Result<Value, LifecycleError> {
    let row = tx
        .query_opt(
            "SELECT to_jsonb(r) - 'git_operation' AS resolution\n\
             FROM merge_resolutions r JOIN worktrees w ON w.id = r.worktree_id\n\
             WHERE r.id = $1 FOR UPDATE OF r",
            &[&id],
        )
        .await?
        .ok_or(LifecycleError::Missing)?;
    row.try_get("resolution").map_err(|_| LifecycleError::Store)
}

fn resolution_id(value: &str) -> Result<Uuid, Value> {
    if value.is_empty() {
        return Err(json!({"success": false, "error": "resolution_id is required"}));
    }
    Uuid::parse_str(value).map_err(|_| json!({"success": false, "error": "Invalid resolution ID"}))
}

struct LiveConflict {
    path: String,
    ours: Option<String>,
    theirs: Option<String>,
}

pub(super) fn first_hunk(text: &str) -> Option<(String, String)> {
    let mut lines = text.lines();
    lines.find(|line| labelled_marker(line, "<<<<<<<"))?;
    let mut ours = Vec::new();
    loop {
        let line = lines.next()?;
        if labelled_marker(line, "|||||||") {
            lines.find(|line| line.trim_end() == "=======")?;
            break;
        }
        if line.trim_end() == "=======" {
            break;
        }
        ours.push(line);
    }
    let mut theirs = Vec::new();
    loop {
        let line = lines.next()?;
        if labelled_marker(line, ">>>>>>>") {
            return Some((ours.join("\n"), theirs.join("\n")));
        }
        theirs.push(line);
    }
}

fn labelled_marker(line: &str, prefix: &str) -> bool {
    line.strip_prefix(prefix)
        .is_some_and(|label| label.starts_with(char::is_whitespace))
}

async fn live_conflicts(repo: &Repository) -> Result<Vec<LiveConflict>, Error> {
    let mut conflicts = Vec::new();
    for path in repo.conflict_paths().await? {
        let hunk = first_hunk(&repo.read_file(&path).await?);
        let (ours, theirs) = hunk.map_or((None, None), |(ours, theirs)| (Some(ours), Some(theirs)));
        conflicts.push(LiveConflict { path, ours, theirs });
    }
    Ok(conflicts)
}

async fn hydrate(
    tx: &Transaction<'_>,
    id: Uuid,
    conflicts: Vec<LiveConflict>,
) -> Result<(), LifecycleError> {
    let namespace = Uuid::new_v5(&Uuid::NAMESPACE_URL, b"gobby:merge_conflicts");
    for conflict in conflicts {
        let updated = tx
            .execute(
                "UPDATE merge_conflicts SET\n\
                 ours_content = coalesce(ours_content, $3),\n\
                 theirs_content = coalesce(theirs_content, $4),\n\
                 status = CASE WHEN resolved_content IS NULL THEN 'pending' ELSE status END,\n\
                 updated_at = now()\n\
             WHERE resolution_id = $1 AND file_path = $2 AND (
                 (ours_content IS NULL AND $3 IS NOT NULL) OR
                 (theirs_content IS NULL AND $4 IS NOT NULL) OR
                 (resolved_content IS NULL AND status <> 'pending')
             )",
                &[&id, &conflict.path, &conflict.ours, &conflict.theirs],
            )
            .await?;
        if updated == 0 {
            let row_id = Uuid::new_v5(&namespace, format!("{id}{}", conflict.path).as_bytes());
            tx.execute(
                "INSERT INTO merge_conflicts (id, resolution_id, file_path, ours_content, theirs_content)\n\
                 SELECT $1::uuid, $2::uuid, $3::text, $4::text, $5::text WHERE NOT EXISTS (
                     SELECT 1 FROM merge_conflicts WHERE resolution_id=$2 AND file_path=$3
                 ) ON CONFLICT (id) DO NOTHING",
                &[&row_id, &id, &conflict.path, &conflict.ours, &conflict.theirs],
            ).await?;
        }
    }
    Ok(())
}

fn redact_content(
    row: &mut serde_json::Map<String, Value>,
    content: &str,
    present: &str,
    length: &str,
) {
    let value = row.remove(content);
    let text = value.as_ref().and_then(Value::as_str);
    row.insert(present.into(), json!(text.is_some()));
    row.insert(
        length.into(),
        json!(text.map_or(0, |text| text.chars().count())),
    );
}

/// Read the resolution and reconcile its conflict rows against the selected checkout.
pub async fn merge_status(pool: &Pool, root: &Path, id: &str, include_content: bool) -> Value {
    let Ok(root) = root.canonicalize() else {
        return Error::Refused.reply("Merge status unavailable");
    };
    status(pool, &root, id, include_content, None).await
}

pub(super) async fn status(
    pool: &Pool,
    root: &Path,
    id: &str,
    include_content: bool,
    owner: Option<&Owner>,
) -> Value {
    let id = match resolution_id(id) {
        Ok(id) => id,
        Err(reply) => return reply,
    };
    let checkout = match operation::for_resolution(pool, root, id, owner).await {
        Ok(checkout) => checkout,
        Err(Error::Missing) => {
            return json!({"success":false,"error":format!("Resolution '{id}' not found")});
        }
        Err(e) => return e.reply("Merge status unavailable"),
    };
    let result = checkout.transaction(async |tx| {
        checkout.lock(tx).await?;
        let mut row = lock_resolution(tx, id).await.map_err(|_| Error::Store)?;
        let operation: Option<Value> = tx.query_one(
            "SELECT git_operation FROM merge_resolutions WHERE id=$1",
            &[&id],
        ).await?.get(0);
        let mut hydrated = false;
        match operation {
            Some(op) if op["phase"] == "active" => {
                checkout.check(tx,&op,"active").await?;
                hydrate(tx,id,live_conflicts(&checkout.repo).await?).await.map_err(|_|Error::Store)?;
                hydrated = true;
            }
            None if owner.is_none() => {
                hydrate(tx,id,live_conflicts(&checkout.repo).await?).await.map_err(|_|Error::Store)?;
                hydrated = true;
            }
            _ => {}
        }
        let stored = tx.query(
            "SELECT to_jsonb(c) AS conflict FROM merge_conflicts c\n\
             WHERE resolution_id = $1 ORDER BY created_at DESC LIMIT $2",
            &[&id, &CONFLICT_LIST_LIMIT],
        ).await?;
        let mut conflicts = Vec::with_capacity(stored.len());
        let mut pending = 0;
        let mut resolved = 0;
        for conflict in stored {
            let mut value: Value = conflict.try_get("conflict").map_err(|_| Error::Store)?;
            match value["status"].as_str() {
                Some("pending") => pending += 1,
                Some("resolved") => resolved += 1,
                _ => {}
            }
            if !include_content {
                let fields = value.as_object_mut().ok_or(Error::Store)?;
                redact_content(fields, "ours_content", "has_ours_content", "ours_content_length");
                redact_content(fields, "theirs_content", "has_theirs_content", "theirs_content_length");
                redact_content(fields, "resolved_content", "has_resolved_content", "resolved_content_length");
            }
            conflicts.push(value);
        }
        if hydrated && pending > 0 && row["status"] == "resolved" {
            let updated = tx.query_one(
                "UPDATE merge_resolutions r SET status = 'pending', updated_at = now() WHERE id = $1 RETURNING to_jsonb(r) - 'git_operation' AS resolution",
                &[&id],
            ).await?;
            row = updated.try_get("resolution").map_err(|_| Error::Store)?;
        }
        Ok(json!({"success": true, "resolution": row, "conflicts": conflicts, "pending_count": pending, "resolved_count": resolved}))
    }).await;
    result.unwrap_or_else(|error| error.reply("Merge status unavailable"))
}
