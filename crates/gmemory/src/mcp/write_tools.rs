//! Memory write and provenance tools, before gateway binding.
//!
//! Every call is held to the scope of its verified caller (`scope.rs`); no argument widens
//! it. A store fault other than a missing row or a rule's refusal is logged and answered
//! with "Internal server error", never with its message.

use gobby_core::mcp::ToolContext;
use gobby_core::route_family::BoxFut;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{
    id_resolution::{IdResolution, ambiguity_message, resolve},
    scope::ToolScope,
    write_requests::{
        AUTO_SUPERSEDE_SIMILARITY, CreateRequest, IdRequest, MoveRequest, RATIONALE_REQUIRED,
        SIMILAR_EXISTING_LIMIT, UpdateRequest, content_cap_error, create_type, is_ephemeral_note,
        normalize_rationale, normalize_supersedes, parse, qualified_seq_ref, rationale_error,
        seq_ref, update_type,
    },
};
use crate::{
    MemoryWritePolicy,
    mark_due::Scheduled,
    search::{Search, search_candidates},
    store::{MemoryStore, Result, StoreError},
    write::{
        policy::{MAX_SUPERSEDES, embedding_text},
        projection,
        store::{Change, MergeReach, NewMemory, Reach, Stale},
    },
};

pub(super) const FOREIGN_SESSION: &str = "session_id does not name the calling session";
const FOREIGN_AGENT: &str = "created_by_agent does not name the calling agent";
/// A fixed refusal; it carries nothing from the request.
const RESTRICTED_GLOBAL: &str = "Memory write policy does not permit a global memory";

#[derive(Clone, Copy)]
pub(crate) enum WriteTool {
    Create,
    Update,
    Delete,
    Restore,
    Promote,
    Demote,
    Move,
}

impl WriteTool {
    pub(crate) fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "create_memory" => Self::Create,
            "update_memory" => Self::Update,
            "delete_memory" => Self::Delete,
            "restore_memory" => Self::Restore,
            "promote_memory_to_global" => Self::Promote,
            "demote_memory_from_global" => Self::Demote,
            "move_memory" => Self::Move,
            _ => return None,
        })
    }

    pub(crate) fn supports_visible_global(self) -> bool {
        matches!(
            self,
            Self::Update | Self::Delete | Self::Promote | Self::Demote
        )
    }
}

enum Failure {
    /// A refusal or a message that is safe to return to the caller.
    Message(String),
    /// A store fault, which is logged and redacted.
    Store(StoreError),
}

impl From<StoreError> for Failure {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

type Reply = std::result::Result<Value, Failure>;

/// Name a write with its resolved target. A refusal prevents the effect.
pub type BeforeMemoryWrite<'a> = dyn Fn(Option<Uuid>) -> BoxFut<'a, bool> + Sync + 'a;

pub(crate) async fn invoke(
    store: &MemoryStore,
    tool: WriteTool,
    context: &ToolContext,
    arguments: Value,
    policy: MemoryWritePolicy,
    before_write: Option<&BeforeMemoryWrite<'_>>,
) -> Value {
    let scope = match ToolScope::of_write(context) {
        Ok(scope) => scope,
        Err(refusal) => return refusal,
    };
    if !matches!(policy, MemoryWritePolicy::Compiled) && !scope.confined {
        return json!({"success":false,"error":"Memory write policy requires a verified session or agent"});
    }
    if matches!(policy, MemoryWritePolicy::VisibleGlobal) && !tool.supports_visible_global() {
        return json!({"success":false,"error":"Memory write policy does not apply to this operation"});
    }
    let result = match tool {
        WriteTool::Create => match name_write(before_write, None).await {
            Ok(()) => create(store, &scope, arguments, policy).await,
            Err(failure) => Err(failure),
        },
        WriteTool::Update => update(store, &scope, arguments, policy, before_write).await,
        WriteTool::Delete => delete(store, &scope, arguments, policy, before_write).await,
        WriteTool::Restore => restore(store, &scope, arguments, before_write).await,
        WriteTool::Promote => promote(store, &scope, arguments, policy, before_write).await,
        WriteTool::Demote => demote(store, &scope, arguments, policy, before_write).await,
        WriteTool::Move => move_project(store, &scope, arguments, before_write).await,
    };
    match result {
        Ok(body) => body,
        Err(Failure::Message(message)) => json!({"success":false,"error":message}),
        Err(Failure::Store(error)) => {
            tracing::error!(
                error_class = super::surface::class(&error),
                "Memory MCP write failed"
            );
            json!({"success":false,"error":"Internal server error"})
        }
    }
}

/// Port of `create_memory` (memory_write.py:173-336). The refusals and provenance lookups run
/// before the similarity probe, so a refused call reads no memory. Under Restrict a create
/// is local to the caller's project and merges only into a row of that scope.
async fn create(
    store: &MemoryStore,
    scope: &ToolScope,
    arguments: Value,
    policy: MemoryWritePolicy,
) -> Reply {
    let request: CreateRequest = parse(arguments).map_err(Failure::Message)?;
    let restricted = matches!(policy, MemoryWritePolicy::Restrict);
    if restricted && request.is_global {
        return Err(Failure::Message(RESTRICTED_GLOBAL.to_owned()));
    }
    let rationale = request.rationale.as_deref();
    if let Some(error) =
        rationale_error(rationale, true).or_else(|| content_cap_error(&request.content))
    {
        return Err(Failure::Message(error));
    }
    let Some(rationale) = normalize_rationale(rationale) else {
        return Err(Failure::Message(RATIONALE_REQUIRED.to_owned()));
    };
    let mut supersedes = normalize_supersedes(request.supersedes.as_deref().unwrap_or_default())
        .map_err(Failure::Message)?;
    let tags = request.tags.unwrap_or_default();
    let memory_type_name = request.memory_type.as_deref();
    if supersedes.is_empty() && is_ephemeral_note(&request.content, memory_type_name, &tags) {
        return Ok(json!({
            "success":true,"skipped":true,"reason":"ephemeral_implementation_note"
        }));
    }
    let memory_type = create_type(memory_type_name).map_err(Failure::Message)?;
    let project = scope.project();

    let session = calling_session(store, scope, request.session_id.as_deref(), project).await?;
    let source_task_id =
        source_task(store, request.source_task_id.as_deref(), session, project).await?;
    let created_by_agent = creating_agent(store, scope, request.created_by_agent, session).await?;

    let project = project.to_string();
    let Probe { similar, mut auto } =
        probe(store, &project, &request.content, &rationale, &supersedes).await;
    let mut combined = supersedes.clone();
    for (id, _) in &auto {
        if !combined.contains(id) {
            combined.push(*id);
        }
    }
    // Python bounds the combined list in the probe's try block, whose failure drops only the
    // automatic supersessions.
    if combined.len() > MAX_SUPERSEDES {
        auto.clear();
    } else {
        supersedes = combined;
    }

    let new = NewMemory {
        content: request.content,
        project_id: project,
        is_global: request.is_global,
        memory_type,
        source_type: "agent".to_owned(),
        source_session_id: session.map(|id| id.to_string()),
        rationale: rationale.clone(),
        source_task_id: source_task_id.clone(),
        created_by_agent: created_by_agent.clone(),
        tags,
        supersedes,
    };
    let reach = if restricted {
        MergeReach::OwnScope
    } else {
        MergeReach::Visible
    };
    let created = store
        .create_reaching(&new, reach)
        .await
        .map_err(refused_or_fault)?;
    for id in &new.supersedes {
        projection::purge_hidden(store, *id).await;
    }
    let wake = store.mark_due_wake(&created.record, created.wake_outcome());
    let mut record = created.record;
    if !created.deduped {
        projection::reconcile(store, &mut record, None, false).await;
    }
    wake.and_then(Scheduled::start);
    let mut reply = json!({
        "success": true,
        "memory": {
            "id": record["id"],
            "project_id": record["project_id"],
            "is_global": record["is_global"],
            "rationale": rationale,
            "source_task_id": source_task_id,
            "created_by_agent": created_by_agent,
        },
        "similar_existing": similar,
    });
    if !auto.is_empty() {
        let auto: Vec<Value> = auto
            .iter()
            .map(|(id, similarity)| json!({"id": id.to_string(), "similarity": similarity}))
            .collect();
        reply["auto_superseded"] = json!(auto);
    }
    Ok(reply)
}

/// Port of `update_memory` (memory_write.py:347-405). A rationale is required with content.
async fn update(
    store: &MemoryStore,
    scope: &ToolScope,
    arguments: Value,
    policy: MemoryWritePolicy,
    before_write: Option<&BeforeMemoryWrite<'_>>,
) -> Reply {
    let request: UpdateRequest = parse(arguments).map_err(Failure::Message)?;
    let content = request.content.as_deref();
    if let Some(error) = rationale_error(request.rationale.as_deref(), content.is_some())
        .or_else(|| content.and_then(content_cap_error))
    {
        return Err(Failure::Message(error));
    }
    let rationale = normalize_rationale(request.rationale.as_deref());
    let memory_type = update_type(request.memory_type.as_deref()).map_err(Failure::Message)?;
    let id = resolve_id(store, scope, &request.memory_id, before_write).await?;
    let change = Change::Update {
        content: request.content,
        tags: request.tags,
        memory_type,
        rationale,
    };
    // An unconfined caller updates its project's rows or any global row, as Python's
    // update_memory_scoped(project_visible) does (memories_crud.py:616-638).
    let reach = if scope.confined {
        visible_or_owned(scope, policy)
    } else {
        Reach::Visible(scope.project())
    };
    // update_memory_scoped reports the resolved id when the row is out of reach
    // (memories_crud.py:663); resolution only ever shows the caller ids it may read.
    let record = apply(store, reach, &id.to_string(), id, &change).await?;
    Ok(json!({"success":true,"memory":{
        "id": record["id"],
        "updated_at": record["updated_at"],
        "project_id": record["project_id"],
        "is_global": record["is_global"],
        "type": record["memory_type"],
        "rationale": record["rationale"],
    }}))
}

/// Port of `delete_memory` (memory_write.py:413-442): a hard delete of an owned row, or of a
/// global row by the live project named gobby (`delete_memory_scoped`, memories_crud.py:800-828),
/// for every caller.
async fn delete(
    store: &MemoryStore,
    scope: &ToolScope,
    arguments: Value,
    policy: MemoryWritePolicy,
    before_write: Option<&BeforeMemoryWrite<'_>>,
) -> Reply {
    let request: IdRequest = parse(arguments).map_err(Failure::Message)?;
    let id = resolve_id(store, scope, &request.memory_id, before_write).await?;
    let previous = store
        .delete_reaching(id, delete_reach(scope, policy))
        .await
        .map_err(|error| store_failure(&request.memory_id, error))?;
    projection::purge_deleted(store, id, &previous).await;
    Ok(json!({"success":true}))
}

fn delete_reach(scope: &ToolScope, policy: MemoryWritePolicy) -> Reach {
    let project = scope.project();
    match policy {
        MemoryWritePolicy::Compiled => Reach::GobbyGlobals(project),
        MemoryWritePolicy::Restrict => Reach::Owner(Some(project)),
        MemoryWritePolicy::VisibleGlobal => Reach::Visible(project),
    }
}

#[test]
fn restricted_delete_selects_the_callers_project_for_the_transaction() {
    let project = Uuid::from_u128(1);
    let scope = ToolScope {
        confined: true,
        current_project: Some(project),
        session_id: Some(Uuid::from_u128(2)),
        session_exact: false,
    };
    assert!(matches!(
        delete_reach(&scope, MemoryWritePolicy::Restrict),
        Reach::Owner(Some(owner)) if owner == project
    ));
}

/// Port of `restore_memory` (memory_write.py:444-475).
async fn restore(
    store: &MemoryStore,
    scope: &ToolScope,
    arguments: Value,
    before_write: Option<&BeforeMemoryWrite<'_>>,
) -> Reply {
    let request: IdRequest = parse(arguments).map_err(Failure::Message)?;
    let id = resolve_id(store, scope, &request.memory_id, before_write).await?;
    apply(
        store,
        owned(scope),
        &request.memory_id,
        id,
        &Change::Restore,
    )
    .await?;
    Ok(json!({"success":true}))
}

/// Port of `promote_memory_to_global` (memory.py:235-264).
async fn promote(
    store: &MemoryStore,
    scope: &ToolScope,
    arguments: Value,
    policy: MemoryWritePolicy,
    before_write: Option<&BeforeMemoryWrite<'_>>,
) -> Reply {
    let request: IdRequest = parse(arguments).map_err(Failure::Message)?;
    let id = resolve_id(store, scope, &request.memory_id, before_write).await?;
    let change = Change::SetGlobal(true);
    let record = apply(
        store,
        visible_or_owned(scope, policy),
        &request.memory_id,
        id,
        &change,
    )
    .await?;
    Ok(json!({"success":true,"memory":{
        "id": record["id"],
        "project_id": record["project_id"],
        "is_global": record["is_global"],
        "updated_at": record["updated_at"],
    }}))
}

/// Port of `demote_memory_from_global` (memory.py:266-281).
async fn demote(
    store: &MemoryStore,
    scope: &ToolScope,
    arguments: Value,
    policy: MemoryWritePolicy,
    before_write: Option<&BeforeMemoryWrite<'_>>,
) -> Reply {
    let request: IdRequest = parse(arguments).map_err(Failure::Message)?;
    let id = resolve_id(store, scope, &request.memory_id, before_write).await?;
    let change = Change::SetGlobal(false);
    let record = apply(
        store,
        visible_or_owned(scope, policy),
        &request.memory_id,
        id,
        &change,
    )
    .await?;
    Ok(json!({"success":true,"memory":record}))
}

/// Port of `move_memory` (memory.py:283-298). A confined caller keeps its rows in its own
/// project (operator ruling A); a row it does not own stays concealed, whatever the target.
async fn move_project(
    store: &MemoryStore,
    scope: &ToolScope,
    arguments: Value,
    before_write: Option<&BeforeMemoryWrite<'_>>,
) -> Reply {
    let request: MoveRequest = parse(arguments).map_err(Failure::Message)?;
    let id = resolve_id(store, scope, &request.memory_id, None).await?;
    if !scope.may_target(&request.new_project_id) {
        return Err(if store.is_owned_by(id, Some(scope.project())).await? {
            Failure::Message(format!(
                "Memory {} cannot be moved outside its project",
                request.memory_id
            ))
        } else {
            not_found(&request.memory_id)
        });
    }
    name_write(before_write, Some(id)).await?;
    let change = Change::Move(request.new_project_id);
    let record = apply(store, owned(scope), &request.memory_id, id, &change).await?;
    Ok(json!({"success":true,"memory":record}))
}

/// Python's `resolve_current_memory_id`, through the shared resolver.
async fn resolve_id(
    store: &MemoryStore,
    scope: &ToolScope,
    reference: &str,
    before_write: Option<&BeforeMemoryWrite<'_>>,
) -> std::result::Result<Uuid, Failure> {
    let project = scope.current_project.map(|id| id.to_string());
    match resolve(store, reference, project.as_deref()).await? {
        IdResolution::Found(id) => {
            name_write(before_write, Some(id)).await?;
            Ok(id)
        }
        IdResolution::Missing => Err(not_found(reference)),
        IdResolution::Ambiguous(ids) => Err(Failure::Message(ambiguity_message(reference, &ids))),
    }
}

async fn name_write(
    before_write: Option<&BeforeMemoryWrite<'_>>,
    target: Option<Uuid>,
) -> std::result::Result<(), Failure> {
    if let Some(before_write) = before_write
        && !before_write(target).await
    {
        return Err(Failure::Message(
            "Memory write audit unavailable".to_owned(),
        ));
    }
    Ok(())
}

/// The rows the current project owns, as Python's `memory_owned_by_current_project` check
/// (memory_scope.py:28-33) requires of every caller of restore, promote, demote and move.
fn owned(scope: &ToolScope) -> Reach {
    Reach::Owner(Some(scope.project()))
}

fn visible_or_owned(scope: &ToolScope, policy: MemoryWritePolicy) -> Reach {
    match policy {
        MemoryWritePolicy::VisibleGlobal => Reach::Visible(scope.project()),
        MemoryWritePolicy::Compiled | MemoryWritePolicy::Restrict => owned(scope),
    }
}

/// Change a row `reach` addresses, then rebuild what the change made stale.
async fn apply(
    store: &MemoryStore,
    reach: Reach,
    reference: &str,
    id: Uuid,
    change: &Change,
) -> std::result::Result<Value, Failure> {
    let changed = store
        .change_reaching(id, reach, change)
        .await
        .map_err(|error| store_failure(reference, error))?;
    let mut record = changed.record;
    match changed.stale {
        Stale::Nothing => {}
        Stale::Payload => projection::reconcile(store, &mut record, None, true).await,
        Stale::Everything => {
            projection::reconcile(store, &mut record, Some(&changed.previous), false).await;
        }
    }
    Ok(record)
}

fn not_found(reference: &str) -> Failure {
    Failure::Message(format!("Memory {reference} not found"))
}

fn store_failure(reference: &str, error: StoreError) -> Failure {
    match error {
        StoreError::NotFound => not_found(reference),
        error => refused_or_fault(error),
    }
}

fn refused_or_fault(error: StoreError) -> Failure {
    match error {
        StoreError::Rejected(message) => Failure::Message(message),
        error => Failure::Store(error),
    }
}

/// The session a create records (memory_write.py:236-252). A confined caller may name only
/// its own session; an unconfined caller's reference that names none records none.
async fn calling_session(
    store: &MemoryStore,
    scope: &ToolScope,
    reference: Option<&str>,
    project: Uuid,
) -> std::result::Result<Option<Uuid>, Failure> {
    let Some(reference) = reference.filter(|reference| !reference.is_empty()) else {
        return Ok(scope.session_id);
    };
    let named = match Uuid::parse_str(reference) {
        Ok(id) if scope.confined && Some(id) == scope.session_id => Some(id),
        // A pipeline step names only its run session; nothing else is resolved for it.
        _ if scope.session_exact => return Err(Failure::Message(FOREIGN_SESSION.to_owned())),
        _ => resolve_session(store, reference, project).await?,
    };
    if scope.confined && named != scope.session_id {
        return Err(Failure::Message(FOREIGN_SESSION.to_owned()));
    }
    Ok(named)
}

/// `resolve_session_reference` for `<project>#N`, for `#N` or `N` in the project, and for a
/// canonical UUID: the primary key wins, then an external ID unique in the project. Session id
/// and external-id prefixes wait on the Sessions owner's resolver.
pub(super) async fn resolve_session(
    store: &MemoryStore,
    reference: &str,
    project: Uuid,
) -> Result<Option<Uuid>> {
    let connection = store.pool().get().await?;
    let (project, seq_num) = match qualified_seq_ref(reference) {
        Some((project_ref, seq_num)) => {
            // Python's `_resolve_project_id` (session_resolution.py:24-35): a live project by
            // UUID, then by name. An unknown project names no session.
            let mut found = None;
            if let Ok(id) = Uuid::parse_str(project_ref) {
                found = connection
                    .query_opt(
                        "SELECT id FROM projects WHERE id = $1 AND deleted_at IS NULL",
                        &[&id],
                    )
                    .await?;
            }
            if found.is_none() {
                found = connection
                    .query_opt(
                        "SELECT id FROM projects WHERE name = $1 AND deleted_at IS NULL",
                        &[&project_ref],
                    )
                    .await?;
            }
            let Some(row) = found else {
                return Ok(None);
            };
            (row.try_get::<_, Uuid>(0)?, Some(seq_num))
        }
        None => (project, seq_ref(reference)),
    };
    if let Some(seq_num) = seq_num {
        let row = connection
            .query_opt(
                "SELECT id FROM sessions WHERE project_id = $1 AND seq_num = $2",
                &[&project, &seq_num],
            )
            .await?;
        return Ok(row.map(|row| row.try_get::<_, Uuid>(0)).transpose()?);
    }
    let Ok(id) = Uuid::parse_str(reference) else {
        return Ok(None);
    };
    if let Some(row) = connection
        .query_opt("SELECT id FROM sessions WHERE id = $1", &[&id])
        .await?
    {
        return Ok(Some(row.try_get::<_, Uuid>(0)?));
    }
    let rows = connection
        .query(
            "SELECT id FROM sessions WHERE external_id = $1 AND project_id = $2 LIMIT 2",
            &[&id.to_string(), &project],
        )
        .await?;
    Ok(match rows.as_slice() {
        [row] => Some(row.try_get::<_, Uuid>(0)?),
        _ => None,
    })
}

/// memory_write.py:118-127: an explicit `#N` or UUID names a task of the project, and a
/// miss records none; without one, the session's most recently updated open claim.
pub(super) async fn source_task(
    store: &MemoryStore,
    reference: Option<&str>,
    session: Option<Uuid>,
    project: Uuid,
) -> Result<Option<String>> {
    let connection = store.pool().get().await?;
    let row = match (reference.filter(|reference| !reference.is_empty()), session) {
        (Some(reference), _) => {
            if let Some(seq_num) = seq_ref(reference) {
                connection
                    .query_opt(
                        "SELECT id::text FROM tasks WHERE project_id = $1 AND seq_num = $2",
                        &[&project, &seq_num],
                    )
                    .await?
            } else if let Ok(id) = Uuid::parse_str(reference) {
                connection
                    .query_opt(
                        "SELECT id::text FROM tasks WHERE id = $1 AND project_id = $2",
                        &[&id, &project],
                    )
                    .await?
            } else {
                None
            }
        }
        (None, Some(session)) => {
            connection
                .query_opt(
                    "SELECT id::text FROM tasks
                     WHERE claimed_by_session_id = $1 AND closed_at IS NULL
                     ORDER BY updated_at DESC, priority ASC, created_at DESC, id ASC LIMIT 1",
                    &[&session],
                )
                .await?
        }
        (None, None) => None,
    };
    Ok(row.map(|row| row.try_get::<_, String>(0)).transpose()?)
}

/// memory_write.py:128-144. An unconfined caller's override stands; a confined caller's must
/// name the agent derived from its own session.
async fn creating_agent(
    store: &MemoryStore,
    scope: &ToolScope,
    named: Option<String>,
    session: Option<Uuid>,
) -> std::result::Result<Option<String>, Failure> {
    let overridden = named.as_deref().is_some_and(|name| !name.is_empty());
    if !scope.confined && (overridden || session.is_none()) {
        return Ok(named);
    }
    let derived = match session {
        Some(session) => derived_agent(store, session).await?,
        None => None,
    };
    if overridden && named != derived {
        return Err(Failure::Message(FOREIGN_AGENT.to_owned()));
    }
    Ok(derived)
}

/// The session's newest active agent run's name, else the session's CLI source.
async fn derived_agent(store: &MemoryStore, session: Uuid) -> Result<Option<String>> {
    let connection = store.pool().get().await?;
    let run = connection
        .query_opt(
            "SELECT agent_name FROM agent_runs
             WHERE child_session_id = $1 AND status IN ('queued', 'running', 'pending')
             ORDER BY created_at DESC LIMIT 1",
            &[&session],
        )
        .await?;
    let name = run
        .map(|row| row.try_get::<_, Option<String>>(0))
        .transpose()?
        .flatten()
        .filter(|name| !name.is_empty());
    if name.is_some() {
        return Ok(name);
    }
    let source = connection
        .query_opt("SELECT source FROM sessions WHERE id = $1", &[&session])
        .await?;
    Ok(source
        .map(|row| row.try_get::<_, String>(0))
        .transpose()?
        .filter(|source| !source.is_empty()))
}

#[derive(Default)]
struct Probe {
    similar: Vec<Value>,
    /// Near-duplicates to supersede, with their raw cosine.
    auto: Vec<(Uuid, f64)>,
}

/// The write-time similarity probe (memory_write.py:254-298). It embeds what the stored row
/// will embed and records no surfacing. A failed search reports nothing.
async fn probe(
    store: &MemoryStore,
    project: &str,
    content: &str,
    rationale: &str,
    supersedes: &[Uuid],
) -> Probe {
    let embedding = embedding_text(content, Some(rationale));
    let search = Search {
        query: content,
        embed_text: Some(&embedding),
        project_id: Some(project),
        include_global: true,
        memory_type: None,
        limit: SIMILAR_EXISTING_LIMIT,
        min_score: 0.0,
        tags_all: &[],
        tags_any: &[],
        tags_none: &[],
    };
    let rows = match search_candidates(store, &search).await {
        Ok(rows) => rows,
        Err(error) => {
            tracing::debug!(
                error_class = super::surface::class(&error),
                "Similarity search failed during memory creation"
            );
            return Probe::default();
        }
    };
    let mut probe = Probe::default();
    for row in rows {
        let raw = row["raw_semantic_score"].as_f64();
        let id = row["id"].as_str().and_then(|id| Uuid::parse_str(id).ok());
        if let (Some(raw), Some(id)) = (raw, id)
            && raw >= AUTO_SUPERSEDE_SIMILARITY
            && !supersedes.contains(&id)
        {
            probe.auto.push((id, raw));
        }
        probe.similar.push(json!({
            "id": row["id"],
            "content": row["content"],
            "rationale": row["rationale"],
            "similarity": row["undecayed_similarity"],
            "raw_semantic_score": row["raw_semantic_score"],
        }));
    }
    probe
}
