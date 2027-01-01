//! Authoritative memory transactions. Each one appends its projection change before it commits.

use std::{
    collections::{BTreeSet, HashMap},
    convert::Infallible,
    sync::Arc,
};

use gobby_core::{
    embedding_generation::{EmbeddingGenerationState, ProjectionSourceKind},
    postgres_pool::{LockTarget, Pool, Transaction},
};
use serde_json::{Value, json};
use uuid::Uuid;

use super::policy::{PROJECTION_FENCE, lock_key, memory_id, py_strip};
use crate::{
    model::normalize_timestamps,
    store::{MemoryStore, MemoryType, RECORD, Result, StoreError, decode},
};

#[derive(Clone, Copy)]
pub(crate) struct RestoreScope {
    pub(crate) project: Uuid,
    pub(crate) allow_global: bool,
}

impl RestoreScope {
    fn check(self, project: Option<Uuid>, global: bool) -> Result<()> {
        if project != Some(self.project) {
            return Err(StoreError::RestoreScope(
                "Memory restore project is outside the verified scope",
            ));
        }
        if global && !self.allow_global {
            return Err(StoreError::RestoreScope(
                "Memory restore requires an operator for global rows",
            ));
        }
        Ok(())
    }
}

pub(crate) struct NewMemory {
    pub content: String,
    pub project_id: String,
    pub is_global: bool,
    pub memory_type: MemoryType,
    pub source_type: String,
    pub source_session_id: Option<String>,
    pub rationale: String,
    pub source_task_id: Option<String>,
    pub created_by_agent: Option<String>,
    pub tags: Vec<String>,
    /// Canonical and without duplicates.
    pub supersedes: Vec<Uuid>,
}

/// The existing rows a create may merge into when its content is already stored.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum MergeReach {
    /// Python's scope: a live global row, or one of the new memory's own project.
    Visible,
    /// Only a row of the new memory's own project and globality, checked again under lock.
    OwnScope,
}

pub(crate) struct Created {
    pub record: Value,
    /// The content already had a live row, whose projections stay as they are.
    pub deduped: bool,
    /// The content's row was hidden and this write brought it back.
    pub reactivated: bool,
}

/// What a winning restore did to its row, as Python's `MemoryWriteOutcome` names it
/// (memories_crud.py:433-442).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Restored {
    Created,
    Reactivated,
    Updated,
}

impl Restored {
    /// Only a created or reactivated row wakes older related memories.
    pub(crate) fn wake_outcome(self) -> Option<crate::mark_due::Outcome> {
        match self {
            Self::Created => Some(crate::mark_due::Outcome::Created),
            Self::Reactivated => Some(crate::mark_due::Outcome::Reactivated),
            Self::Updated => None,
        }
    }
}

impl Created {
    /// Python's write outcome when it is one that wakes older related memories.
    pub(crate) fn wake_outcome(&self) -> Option<crate::mark_due::Outcome> {
        match (self.deduped, self.reactivated) {
            (true, _) => None,
            (false, true) => Some(crate::mark_due::Outcome::Reactivated),
            (false, false) => Some(crate::mark_due::Outcome::Created),
        }
    }
}

pub(crate) enum Change {
    Update {
        content: Option<String>,
        tags: Option<Vec<String>>,
        memory_type: Option<MemoryType>,
        /// Stored as given. The vector embeds content and rationale together, so a changed
        /// rationale stales it as changed content does (memories_crud.py:690-697,
        /// lifecycle.py:567-575).
        rationale: Option<String>,
    },
    Move(String),
    SetGlobal(bool),
    Restore,
}

/// The rows a change or delete may address.
#[derive(Clone, Copy)]
pub(crate) enum Reach {
    /// Any row, or with an owner only that project's rows. The HTTP routes use only this.
    Owner(Option<Uuid>),
    /// Python's `project_visible` scope (memories_scope.py:79-82): the project's rows or any
    /// global row. MCP writes use it for unconfined updates or an explicit visible-global policy.
    Visible(Uuid),
    /// Python's `delete_memory_scoped` (memories_crud.py:800-828): the project's rows, or a
    /// global row when the project is the live one named `gobby` (`GOBBY_PROJECT_NAME`,
    /// memories_crud.py:28). Only the MCP delete passes it.
    GobbyGlobals(Uuid),
}

impl Reach {
    /// The predicate over `$2`, and the value bound to `$2`.
    fn predicate(self) -> (&'static str, Option<Uuid>) {
        match self {
            Self::Owner(owner) => ("($2::uuid IS NULL OR project_id = $2)", owner),
            Self::Visible(project) => ("(project_id = $2 OR is_global IS TRUE)", Some(project)),
            Self::GobbyGlobals(project) => (
                "(project_id = $2 OR (is_global IS TRUE AND EXISTS (
                     SELECT 1 FROM projects
                     WHERE id = $2 AND name = 'gobby' AND deleted_at IS NULL
                 )))",
                Some(project),
            ),
        }
    }
}

/// The visibility a memory's graph node was written under.
#[derive(Clone)]
pub(crate) struct Scope {
    pub project_id: String,
    pub is_global: bool,
}

/// The projections a committed change made stale.
pub(crate) enum Stale {
    Nothing,
    Payload,
    Everything,
}

pub(crate) struct Changed {
    pub record: Value,
    pub previous: Scope,
    pub stale: Stale,
}

impl MemoryStore {
    /// Port of `create_memory_with_outcome` without restore metadata.
    pub(crate) async fn create(&self, new: &NewMemory) -> Result<Created> {
        self.create_reaching(new, MergeReach::Visible).await
    }

    /// [`create`](Self::create), merging only into the rows `reach` allows.
    pub(crate) async fn create_reaching(
        &self,
        new: &NewMemory,
        reach: MergeReach,
    ) -> Result<Created> {
        match self
            .create_guarded(new, reach, None, async |_| Ok(None::<Infallible>))
            .await?
        {
            Ok(created) => Ok(created),
            Err(never) => match never {},
        }
    }

    /// [`create`](Self::create) in one transaction that first takes `lock` and runs `guard`.
    /// A reply from `guard` is returned in place of the write, which then never happens.
    pub(crate) async fn create_guarded<T>(
        &self,
        new: &NewMemory,
        reach: MergeReach,
        lock: Option<&dyn LockTarget>,
        guard: impl AsyncFnOnce(&Transaction<'_>) -> Result<Option<T>>,
    ) -> Result<std::result::Result<Created, T>> {
        let content = py_strip(&new.content);
        if content.is_empty() {
            return Err(StoreError::Rejected(EMPTY_CONTENT.into()));
        }
        let derived_id = memory_id(content, &new.project_id, new.is_global, None);
        let final_id = self.resolve_id(new, reach, content, derived_id).await?;
        let state = EmbeddingGenerationState::new(self.shared_pool());
        self.pool()
            .transaction(lock, async |tx| {
                if let Some(reply) = guard(tx).await? {
                    return Ok(Err(reply));
                }
                create_in(tx, &state, new, reach, content, derived_id, final_id)
                    .await
                    .map(Ok)
            })
            .await
    }

    /// The row this content belongs to: a live duplicate, the derived ID, or its alternate when
    /// a row with other content holds the derived one.
    async fn resolve_id(
        &self,
        new: &NewMemory,
        reach: MergeReach,
        content: &str,
        derived_id: Uuid,
    ) -> Result<Uuid> {
        let connection = self.pool().get().await?;
        let own_scope = reach == MergeReach::OwnScope;
        let duplicate = connection
            .query_opt(
                "SELECT id FROM memories
                 WHERE content = $1 AND deleted_at IS NULL
                   AND CASE WHEN $4
                       THEN project_id = $3::text::uuid AND is_global = $2
                       ELSE is_global IS TRUE OR (NOT $2 AND project_id = $3::text::uuid) END
                 ORDER BY is_global, created_at, id LIMIT 1",
                &[&content, &new.is_global, &new.project_id, &own_scope],
            )
            .await?;
        if let Some(row) = duplicate {
            return Ok(row.try_get("id")?);
        }
        if let Some(session) = new.source_session_id.as_deref().filter(|id| !id.is_empty()) {
            let recent = connection
                .query_opt(
                    "SELECT id, content FROM memories
                     WHERE source_session_id = $1::text::uuid AND project_id = $2::text::uuid
                       AND is_global = $3 AND deleted_at IS NULL
                       AND created_at >= now() - interval '60 seconds'
                     ORDER BY created_at DESC, id DESC LIMIT 1",
                    &[&session, &new.project_id, &new.is_global],
                )
                .await?;
            if let Some(row) = recent
                && py_strip(row.try_get("content")?) == content
            {
                return Ok(row.try_get("id")?);
            }
        }
        let alternate_id = memory_id(content, &new.project_id, new.is_global, Some(derived_id));
        for id in [derived_id, alternate_id] {
            let holder = connection
                .query_opt("SELECT content FROM memories WHERE id = $1", &[&id])
                .await?;
            match holder {
                Some(row) if py_strip(row.try_get("content")?) != content => {}
                _ => return Ok(id),
            }
        }
        Err(StoreError::Rejected("Memory ID collision".into()))
    }

    /// Change one memory. With an owner, a memory of any other project is not found.
    pub(crate) async fn change(
        &self,
        id: Uuid,
        owner: Option<Uuid>,
        change: &Change,
    ) -> Result<Changed> {
        self.change_reaching(id, Reach::Owner(owner), change).await
    }

    /// Change one memory that `reach` addresses; any other is not found.
    pub(crate) async fn change_reaching(
        &self,
        id: Uuid,
        reach: Reach,
        change: &Change,
    ) -> Result<Changed> {
        let state = EmbeddingGenerationState::new(self.shared_pool());
        self.pool()
            .transaction(None, async |tx| {
                change_in(tx, &state, id, reach, change).await
            })
            .await
    }

    /// Changes that commit together or not at all, as [`change_reaching`](Self::change_reaching)
    /// makes each one, in one transaction that first takes `lock`. `plan` reads under the lock
    /// which rows to change and how; `after` runs once they are changed, before the commit,
    /// with the lock still held.
    pub(crate) async fn change_all_guarded<T>(
        &self,
        lock: &dyn LockTarget,
        reach: Reach,
        plan: impl AsyncFnOnce(&Transaction<'_>) -> Result<Vec<(Uuid, Change)>>,
        after: impl AsyncFnOnce() -> Result<T>,
    ) -> Result<(Vec<Changed>, T)> {
        let state = EmbeddingGenerationState::new(self.shared_pool());
        self.pool()
            .transaction(Some(lock), async |tx| {
                let mut changed = Vec::new();
                for (id, change) in plan(tx).await? {
                    changed.push(change_in(tx, &state, id, reach, &change).await?);
                }
                Ok((changed, after().await?))
            })
            .await
    }

    /// Delete one memory and return the visibility it had.
    pub(crate) async fn delete(&self, id: Uuid, owner: Option<Uuid>) -> Result<Scope> {
        self.delete_reaching(id, Reach::Owner(owner)).await
    }

    /// Delete one memory that `reach` addresses and return the visibility it had.
    pub(crate) async fn delete_reaching(&self, id: Uuid, reach: Reach) -> Result<Scope> {
        let state = EmbeddingGenerationState::new(self.shared_pool());
        let (predicate, owner) = reach.predicate();
        let sql = format!(
            "DELETE FROM memories
                         WHERE id = $1 AND {predicate}
                         RETURNING project_id::text AS project_id, is_global"
        );
        self.pool()
            .transaction(None, async |tx| {
                let row = tx
                    .query_opt(&sql, &[&id, &owner])
                    .await?
                    .ok_or(StoreError::NotFound)?;
                append(tx, &state, id, true).await?;
                Ok(Scope {
                    project_id: row.try_get("project_id")?,
                    is_global: row.try_get("is_global")?,
                })
            })
            .await
    }

    /// Restore validated backup records, newest write winning, and return Python's count.
    pub(crate) async fn restore_records(&self, records: &[Value]) -> Result<usize> {
        let (count, _) = self.restore_records_with_outcomes(records, None).await?;
        Ok(count)
    }

    /// Return the pre-read count and only the IDs whose upsert actually won, each with what it
    /// did. Both are returned after the transaction commits; no projection runs inside it.
    pub(crate) async fn restore_records_with_outcomes(
        &self,
        records: &[Value],
        scope: Option<RestoreScope>,
    ) -> Result<(usize, Vec<(Uuid, Restored)>)> {
        restore_backup_records(self.shared_pool(), records, scope).await
    }
}

const EMPTY_CONTENT: &str = "Memory content cannot be empty";

async fn create_in(
    tx: &Transaction<'_>,
    state: &EmbeddingGenerationState,
    new: &NewMemory,
    reach: MergeReach,
    content: &str,
    derived_id: Uuid,
    final_id: Uuid,
) -> Result<Created> {
    lock_memories(
        tx,
        new.supersedes.iter().copied().chain([derived_id, final_id]),
    )
    .await?;

    let mut ids = new.supersedes.clone();
    ids.push(final_id);
    let rows = tx
        .query(
            "SELECT id, project_id::text AS project_id, is_global, deleted_at IS NOT NULL AS hidden,
                    COALESCE(tags, '[]'::jsonb)::text AS tags
             FROM memories WHERE id = ANY($1) ORDER BY id FOR UPDATE",
            &[&ids],
        )
        .await?;
    let find = |id: Uuid| rows.iter().find(|row| row.get::<_, Uuid>("id") == id);

    let existing = find(final_id);
    // Read under the row lock: a target that is no longer the new memory's own is refused.
    if reach == MergeReach::OwnScope
        && existing.is_some_and(|row| {
            row.get::<_, &str>("project_id") != new.project_id
                || row.get::<_, bool>("is_global") != new.is_global
        })
    {
        return Err(StoreError::Rejected("Memory ID collision".into()));
    }
    let existing_tags: Vec<String> = match existing {
        Some(row) => serde_json::from_str(row.try_get("tags")?)?,
        None => Vec::new(),
    };
    let provenance = new.supersedes.iter().map(|id| format!("supersedes:{id}"));
    let tags = merge_tags(&existing_tags, new.tags.iter().cloned().chain(provenance));

    let mut hide = Vec::new();
    for &id in &new.supersedes {
        let superseded = find(id)
            .filter(|_| id != final_id)
            .filter(|row| {
                row.get::<_, &str>("project_id") == new.project_id
                    && row.get::<_, bool>("is_global") == new.is_global
            })
            .ok_or_else(|| cannot_supersede(id))?;
        if !superseded.get::<_, bool>("hidden") {
            hide.push(id);
        } else if !existing_tags.contains(&format!("supersedes:{id}")) {
            return Err(cannot_supersede(id));
        }
    }

    // A conflict reactivates a hidden row and keeps a live one. Both take the merged tags.
    let sql = format!(
        "INSERT INTO memories AS m (
             id, project_id, is_global, memory_type, content, source_type, source_session_id,
             rationale, source_task_id, created_by_agent, access_count, surfaced_count, tags,
             vector_needs_reindex
         ) VALUES ($1, $2::text::uuid, $3, $4, $5, $6, $7::text::uuid, $8, $9::text::uuid, $10,
                   0, 0, $11::text::jsonb, TRUE)
         ON CONFLICT (id) DO UPDATE SET
             deleted_at = NULL, dream_action = NULL, last_dreamed_at = NULL,
             tags = excluded.tags,
             vector_needs_reindex = m.deleted_at IS NOT NULL OR m.vector_needs_reindex,
             updated_at = CASE WHEN m.deleted_at IS NOT NULL THEN excluded.updated_at
                               ELSE m.updated_at END
         WHERE NOT $12 OR (m.project_id IS NOT DISTINCT FROM excluded.project_id
                           AND m.is_global IS NOT DISTINCT FROM excluded.is_global)
         RETURNING ({RECORD})::text AS record"
    );
    // Own scope: a conflicting row of another project or globality is never updated.
    let row = tx
        .query_opt(
            &sql,
            &[
                &final_id,
                &new.project_id,
                &new.is_global,
                &new.memory_type.as_str(),
                &content,
                &new.source_type,
                &new.source_session_id,
                &new.rationale,
                &new.source_task_id,
                &new.created_by_agent,
                &tags_json(&tags),
                &(reach == MergeReach::OwnScope),
            ],
        )
        .await?
        .ok_or_else(|| StoreError::Rejected("Memory ID collision".into()))?;
    tx.execute(
        "UPDATE memories SET last_dreamed_at = now(), deleted_at = now(), dream_action = 'delete'
         WHERE id = ANY($1)",
        &[&hide],
    )
    .await?;

    let deduped = existing.is_some_and(|row| !row.get::<_, bool>("hidden"));
    let reactivated = existing.is_some_and(|row| row.get::<_, bool>("hidden"));
    if !deduped || existing_tags != tags || !hide.is_empty() {
        append(tx, state, final_id, false).await?;
        for id in hide {
            append(tx, state, id, true).await?;
        }
    }
    Ok(Created {
        record: record(&row)?,
        deduped,
        reactivated,
    })
}

async fn change_in(
    tx: &Transaction<'_>,
    state: &EmbeddingGenerationState,
    id: Uuid,
    reach: Reach,
    change: &Change,
) -> Result<Changed> {
    let (predicate, owner) = reach.predicate();
    let sql = format!(
        "SELECT project_id::text AS project_id, is_global, content, memory_type, rationale,
                    vector_needs_reindex
             FROM memories WHERE id = $1 AND {predicate} FOR UPDATE"
    );
    let before = tx
        .query_opt(&sql, &[&id, &owner])
        .await?
        .ok_or(StoreError::NotFound)?;
    let previous = Scope {
        project_id: before.try_get("project_id")?,
        is_global: before.try_get("is_global")?,
    };
    let returning = format!("WHERE m.id = $1 RETURNING ({RECORD})::text AS record");

    let (row, stale) = match change {
        Change::Update {
            content: None,
            tags: None,
            memory_type: None,
            rationale: None,
        } => {
            let sql =
                format!("SELECT ({RECORD})::text AS record FROM memories AS m WHERE m.id = $1");
            return Ok(Changed {
                record: record(&tx.query_one(&sql, &[&id]).await?)?,
                previous,
                stale: Stale::Nothing,
            });
        }
        Change::Update {
            content,
            tags,
            memory_type,
            rationale,
        } => {
            let content = content.as_deref().map(py_strip);
            if let Some(content) = content {
                require_unique_content(tx, id, content, &previous).await?;
            }
            let memory_type = memory_type.map(MemoryType::as_str);
            let new_content =
                content.is_some_and(|content| content != before.get::<_, &str>("content"));
            let new_rationale = rationale.as_deref().is_some_and(|rationale| {
                Some(rationale) != before.get::<_, Option<&str>>("rationale")
            });
            let new_type =
                memory_type.is_some_and(|kind| kind != before.get::<_, &str>("memory_type"));
            let sql = format!(
                "UPDATE memories AS m SET
                     content = COALESCE($2, m.content),
                     tags = COALESCE($3::text::jsonb, m.tags),
                     memory_type = COALESCE($4, m.memory_type),
                     rationale = COALESCE($6, m.rationale),
                     vector_needs_reindex = m.vector_needs_reindex OR $5,
                     updated_at = now()
                 {returning}"
            );
            let tags = tags.as_ref().map(|tags| json!(tags).to_string());
            let row = tx
                .query_one(
                    &sql,
                    &[
                        &id,
                        &content,
                        &tags,
                        &memory_type,
                        &(new_content || new_rationale || new_type),
                        rationale,
                    ],
                )
                .await?;
            let stale = match (new_content || new_rationale, new_type) {
                (true, _) => Stale::Everything,
                (false, true) => Stale::Payload,
                (false, false) => Stale::Nothing,
            };
            (row, stale)
        }
        Change::Move(project_id) => {
            let found = tx
                .query_opt(
                    "SELECT 1 FROM projects WHERE id = $1::text::uuid",
                    &[project_id],
                )
                .await?;
            if found.is_none() {
                return Err(StoreError::Rejected(format!(
                    "Project {project_id} not found"
                )));
            }
            let sql = format!(
                "UPDATE memories AS m
                 SET project_id = $2::text::uuid, vector_needs_reindex = TRUE {returning}"
            );
            let row = tx.query_one(&sql, &[&id, project_id]).await?;
            (row, Stale::Everything)
        }
        Change::SetGlobal(is_global) => {
            let sql = format!(
                "UPDATE memories AS m
                 SET is_global = $2, vector_needs_reindex = TRUE {returning}"
            );
            let row = tx.query_one(&sql, &[&id, is_global]).await?;
            (row, Stale::Everything)
        }
        Change::Restore => {
            if before.try_get("vector_needs_reindex")? {
                tx.execute(
                    "DELETE FROM memory_crossrefs WHERE source_id = $1 OR target_id = $1",
                    &[&id],
                )
                .await?;
            }
            let sql = format!(
                "UPDATE memories AS m
                 SET deleted_at = NULL, dream_action = NULL, last_dreamed_at = now(),
                     vector_needs_reindex = TRUE, graph_processed = FALSE, graph_attempts = 0,
                     graph_status = 'pending' {returning}"
            );
            (tx.query_one(&sql, &[&id]).await?, Stale::Everything)
        }
    };
    append(tx, state, id, false).await?;
    Ok(Changed {
        record: record(&row)?,
        previous,
        stale,
    })
}

/// Hidden rows count as duplicates here, unlike on create.
async fn require_unique_content(
    tx: &Transaction<'_>,
    id: Uuid,
    content: &str,
    scope: &Scope,
) -> Result<()> {
    if content.is_empty() {
        return Err(StoreError::Rejected(EMPTY_CONTENT.into()));
    }
    let duplicate = tx
        .query_opt(
            "SELECT 1 FROM memories
             WHERE content = $1 AND project_id = $2::text::uuid AND is_global = $3 AND id <> $4
             LIMIT 1",
            &[&content, &scope.project_id, &scope.is_global, &id],
        )
        .await?;
    if duplicate.is_some() {
        return Err(StoreError::Rejected(
            "Memory content already exists in this project/global scope".into(),
        ));
    }
    Ok(())
}

struct Incoming<'a> {
    id: Uuid,
    record: &'a Value,
}

impl<'a> Incoming<'a> {
    fn new(record: &'a Value) -> Result<Self> {
        let id = record["id"]
            .as_str()
            .and_then(|id| Uuid::parse_str(id).ok())
            .ok_or_else(|| StoreError::Rejected("Invalid memory backup ID".into()))?;
        Ok(Self { id, record })
    }

    fn text(&self, field: &str) -> Option<&'a str> {
        self.record[field].as_str()
    }
}

pub(crate) async fn restore_backup_records(
    pool: Arc<Pool>,
    records: &[Value],
    scope: Option<RestoreScope>,
) -> Result<(usize, Vec<(Uuid, Restored)>)> {
    let state = EmbeddingGenerationState::new(Arc::clone(&pool));
    pool.fenced_transaction(None, async |tx| {
        restore_in(tx, &state, records, scope).await
    })
    .await
}

async fn restore_in(
    tx: &Transaction<'_>,
    state: &EmbeddingGenerationState,
    records: &[Value],
    scope: Option<RestoreScope>,
) -> Result<(usize, Vec<(Uuid, Restored)>)> {
    let incoming = records
        .iter()
        .map(Incoming::new)
        .collect::<Result<Vec<_>>>()?;
    if let Some(scope) = scope {
        let ids: Vec<Uuid> = incoming.iter().map(|memory| memory.id).collect();
        for memory in &incoming {
            scope.check(
                memory
                    .text("project_id")
                    .and_then(|id| Uuid::parse_str(id).ok()),
                memory.record["is_global"].as_bool().unwrap_or_default(),
            )?;
        }
        lock_memories(tx, ids.iter().copied()).await?;
        for row in tx
            .query(
                "SELECT project_id, COALESCE(is_global, FALSE) AS is_global
             FROM memories WHERE id = ANY($1) ORDER BY id FOR UPDATE",
                &[&ids],
            )
            .await?
        {
            scope.check(row.try_get("project_id")?, row.try_get("is_global")?)?;
        }
    }
    // The unscoped importer retains Python's pre-lock count and skip semantics.
    let mut counted = Vec::new();
    for memory in incoming {
        let row = tx
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM projects WHERE id = $2::text::uuid) AS owned,
                        m.id IS NOT NULL AS present, m.project_id,
                        COALESCE(m.is_global, FALSE) AS is_global,
                        COALESCE(m.updated_at >= $3::text::timestamptz, FALSE) AS kept
                 FROM (SELECT 1) AS input LEFT JOIN memories m ON m.id = $1",
                &[
                    &memory.id,
                    &memory.text("project_id"),
                    &memory.text("updated_at"),
                ],
            )
            .await?;
        if let Some(scope) = scope
            && row.try_get::<_, bool>("present")?
        {
            scope.check(row.try_get("project_id")?, row.try_get("is_global")?)?;
        }
        if !row.try_get::<_, bool>("owned")? {
            return Err(StoreError::Rejected(format!(
                "Memory {}: owner project does not exist",
                memory.id
            )));
        }
        if !row.try_get::<_, bool>("kept")? {
            counted.push(memory);
        }
    }
    if counted.is_empty() {
        return Ok((0, Vec::new()));
    }

    let ids: Vec<Uuid> = counted.iter().map(|memory| memory.id).collect();
    if scope.is_none() {
        lock_memories(tx, ids.iter().copied()).await?;
    }
    // Each row's tags and whether it is hidden, read under the lock before any write.
    let mut existing = HashMap::new();
    for row in tx
        .query(
            "SELECT id, COALESCE(tags, '[]'::jsonb)::text AS tags,
                    deleted_at IS NOT NULL AS hidden
             FROM memories WHERE id = ANY($1) ORDER BY id FOR UPDATE",
            &[&ids],
        )
        .await?
    {
        let tags: Vec<String> = serde_json::from_str(row.try_get("tags")?)?;
        let hidden: bool = row.try_get("hidden")?;
        existing.insert(row.try_get::<_, Uuid>("id")?, (tags, hidden));
    }
    let mut winners = Vec::with_capacity(counted.len());
    for memory in &counted {
        let prior = existing.get(&memory.id);
        if restore_one(tx, state, memory, prior.map(|(tags, _)| tags), scope).await? {
            let outcome = match prior {
                None => Restored::Created,
                Some((_, true)) => Restored::Reactivated,
                Some((_, false)) => Restored::Updated,
            };
            winners.push((memory.id, outcome));
        }
    }
    Ok((counted.len(), winners))
}

async fn restore_one(
    tx: &Transaction<'_>,
    state: &EmbeddingGenerationState,
    memory: &Incoming<'_>,
    existing_tags: Option<&Vec<String>>,
    scope: Option<RestoreScope>,
) -> Result<bool> {
    let content = py_strip(memory.text("content").unwrap_or_default());
    if content.is_empty() {
        return Err(StoreError::Rejected(EMPTY_CONTENT.into()));
    }
    let incoming_tags: Vec<String> = match &memory.record["tags"] {
        Value::Null => Vec::new(),
        tags => serde_json::from_value(tags.clone())?,
    };
    let current_tags = existing_tags.map_or(&[][..], Vec::as_slice);
    let tags = merge_tags(current_tags, incoming_tags);

    // The guard keeps a row that a writer updated after it was counted.
    let written = tx
        .query_opt(
            "INSERT INTO memories AS m (
                 id, project_id, is_global, memory_type, content, source_type, source_session_id,
                 rationale, source_task_id, created_by_agent, access_count, surfaced_count, tags,
                 vector_needs_reindex, created_at, updated_at
             ) VALUES ($1, $2::text::uuid, $3, $4, $5, $6,
                       (SELECT id FROM sessions WHERE id = $7::text::uuid), $8,
                       (SELECT id FROM tasks WHERE id = $9::text::uuid), $10, 0, 0,
                       $11::text::jsonb, TRUE, $12::text::timestamptz, $13::text::timestamptz)
             ON CONFLICT (id) DO UPDATE SET
                 project_id = excluded.project_id, is_global = excluded.is_global,
                 memory_type = excluded.memory_type, content = excluded.content,
                 source_type = excluded.source_type,
                 source_session_id = excluded.source_session_id,
                 rationale = excluded.rationale, source_task_id = excluded.source_task_id,
                 created_by_agent = excluded.created_by_agent, tags = excluded.tags,
                 updated_at = excluded.updated_at, vector_needs_reindex = TRUE,
                 deleted_at = NULL, dream_action = NULL,
                 last_dreamed_at = CASE WHEN m.deleted_at IS NOT NULL THEN NULL
                                        ELSE m.last_dreamed_at END
             WHERE excluded.updated_at > m.updated_at
             AND ($14::uuid IS NULL OR (m.project_id = $14 AND ($15 OR NOT COALESCE(m.is_global, FALSE))))
             RETURNING 1",
            &[
                &memory.id,
                &memory.text("project_id"),
                &memory.record["is_global"].as_bool().unwrap_or_default(),
                &memory.text("type"),
                &content,
                &memory.text("source").unwrap_or("agent"),
                &memory.text("source_id"),
                &memory.text("rationale"),
                &memory.text("source_task_id"),
                &memory.text("created_by_agent"),
                &tags_json(&tags),
                &memory.text("created_at"),
                &memory.text("updated_at"),
                &scope.map(|scope| scope.project),
                &scope.is_none_or(|scope| scope.allow_global),
            ],
        )
        .await?;
    // A writer outside the advisory-lock protocol can insert a missing ID before our upsert.
    if let Some(scope) = scope
        && written.is_none()
    {
        let row = tx.query_one(
            "SELECT project_id, COALESCE(is_global, FALSE) AS is_global FROM memories WHERE id = $1",
            &[&memory.id],
        ).await?;
        scope.check(row.try_get("project_id")?, row.try_get("is_global")?)?;
    }
    if written.is_some() || current_tags != tags {
        append(tx, state, memory.id, false).await?;
    }
    Ok(written.is_some())
}

/// Take the shared fence, then each memory's key in ascending order, as Python does.
pub(crate) async fn lock_memories(
    tx: &Transaction<'_>,
    ids: impl Iterator<Item = Uuid>,
) -> Result<()> {
    let keys: BTreeSet<i64> = ids.map(lock_key).collect();
    for key in [PROJECTION_FENCE].into_iter().chain(keys) {
        tx.execute("SELECT pg_advisory_xact_lock($1)", &[&key])
            .await?;
    }
    Ok(())
}

pub(crate) async fn append(
    tx: &Transaction<'_>,
    state: &EmbeddingGenerationState,
    id: Uuid,
    is_tombstone: bool,
) -> Result<()> {
    state
        .append_change(
            tx,
            ProjectionSourceKind::Memory,
            &id.to_string(),
            is_tombstone,
        )
        .await?;
    Ok(())
}

fn merge_tags(existing: &[String], added: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut tags: Vec<String> = Vec::new();
    for tag in existing.iter().cloned().chain(added) {
        if !tags.contains(&tag) {
            tags.push(tag);
        }
    }
    tags
}

fn tags_json(tags: &[String]) -> Option<String> {
    (!tags.is_empty()).then(|| json!(tags).to_string())
}

fn cannot_supersede(id: Uuid) -> StoreError {
    StoreError::Rejected(format!("Memory {id} cannot be superseded by this memory"))
}

fn record(row: &tokio_postgres::Row) -> Result<Value> {
    let mut record = decode(row, "record")?;
    normalize_timestamps(&mut record)?;
    Ok(record)
}
