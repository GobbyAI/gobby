//! `prepare_closure`'s capture in the caller's transaction
//! (`src/gobby/tasks/closure_snapshot.py:138-267`), with the descendant projection of
//! `capture_subtree_facts` (`src/gobby/tasks/subtree_snapshot.py:22-66`). Locks follow Python's
//! order and are held until the enclosing transaction ends.

use std::collections::BTreeSet;

use gobby_core::json::{CANONICAL, Json, dumps};
use gobby_core::postgres_pool::Transaction;
use gobby_core::session_variables::SessionVariableTransfer;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::definition::{self, Session};
use super::{CloseRefusal, CloseRequest, PreparedClosure, row_error, rules};
use crate::closure::ClosureSnapshot;
use crate::detail::{ATTESTATIONS, ReadError, attestation_rows};
use crate::write::{WriteError, task_json};

const NO_TASK: &str = "closure task does not exist";
const NO_SESSION: &str = "task policy requires an authenticated session";
const BAD_HISTORY: &str = "stored attestation history is invalid";
const DESCENDANTS: &str = "WITH RECURSIVE subtree(id) AS (
        SELECT id FROM tasks WHERE parent_task_id = $1::text::uuid
        UNION
        SELECT child.id FROM tasks child JOIN subtree parent ON child.parent_task_id = parent.id
     )
     SELECT id::text FROM subtree";

/// One capture's inputs: the request, the caller facts it carries, and whether a session
/// definition bound by task protections is checked first (an explicit close only).
pub(super) struct Capture<'a> {
    pub request: &'a CloseRequest,
    pub facts: &'a Map<String, Value>,
    pub check_protections: bool,
    pub evidence: Option<&'a super::envelope::GitEvidence>,
    /// Hold an assigned-only close scope's assignment until the close commits: the final
    /// replay of an explicit close only.
    pub fence: bool,
    /// Capture for `task_land`, whose caller was already admitted to a task of another project.
    pub landing: bool,
}

impl<'a> Capture<'a> {
    pub(super) fn preview(
        request: &'a CloseRequest,
        evidence: Option<&'a super::envelope::GitEvidence>,
    ) -> Self {
        Self {
            request,
            facts: &request.facts,
            check_protections: evidence.is_some(),
            evidence,
            fence: false,
            landing: false,
        }
    }
}

pub(super) async fn capture(
    tx: &Transaction<'_>,
    capture: &Capture<'_>,
) -> Result<PreparedClosure, CloseRefusal> {
    let request = capture.request;
    let task_id = request.task_id.as_str();
    let task_row = tx
        .query_opt(
            "SELECT project_id, claimed_by_session_id FROM tasks
             WHERE id = $1::text::uuid FOR NO KEY UPDATE",
            &[&task_id],
        )
        .await?
        .ok_or(CloseRefusal::SnapshotUnavailable(NO_TASK))?;
    let task_project: Uuid = task_row.try_get(0).map_err(row_error)?;
    let claimant: Option<Uuid> = task_row.try_get(1).map_err(row_error)?;
    let session_id = request
        .session_id
        .as_deref()
        .map(Uuid::parse_str)
        .transpose()
        .map_err(|_| CloseRefusal::SnapshotUnavailable(NO_SESSION))?;
    let mut sessions: Vec<_> = session_id.into_iter().collect();
    if capture.evidence.is_some() {
        sessions.extend(claimant);
        let ledger = SessionVariableTransfer::new(sessions.iter().copied());
        // Claim transfers and ledger writers share these ordered keys, even before a row exists.
        if !ledger.session_ids().is_empty() {
            tx.acquire_lock(&ledger).await?;
        }
    }
    if !sessions.is_empty() {
        tx.query(
            "SELECT id FROM sessions WHERE id = ANY($1) ORDER BY id FOR SHARE",
            &[&sessions],
        )
        .await?;
        tx.query(
            "SELECT session_id FROM session_variables WHERE session_id = ANY($1)
             ORDER BY session_id FOR SHARE",
            &[&sessions],
        )
        .await?;
    }
    // A row lock cannot hold off a new project override; these shared table locks also
    // serialize enable, disable and overrides against the capture.
    tx.execute(
        "LOCK TABLE agent_definitions, rule_definitions IN SHARE MODE",
        &[],
    )
    .await?;
    let session = match session_id {
        Some(id) => Some(
            Session::read(tx, id)
                .await?
                .ok_or(CloseRefusal::SnapshotUnavailable(NO_SESSION))?,
        ),
        None => None,
    };
    let task_project_text = task_project.to_string();
    if !capture.landing
        && let Some(session) = &session
        && session.project_id.as_deref() != Some(task_project_text.as_str())
    {
        return Err(CloseRefusal::CrossProject);
    }
    let resolved = definition::resolve(tx, session.as_ref(), task_project).await?;
    if capture
        .evidence
        .is_some_and(|evidence| evidence.enforce_close_scope)
        && let Some(message) = definition::close_scope_refusal(
            tx,
            Uuid::parse_str(task_id).map_err(|_| CloseRefusal::NotFound(task_id.into()))?,
            session_id,
            capture.fence,
        )
        .await?
    {
        return Err(CloseRefusal::ScopeForbidden(message));
    }
    if capture.check_protections
        && resolved.respects_protections
        && let Some(session) = &session
    {
        protection(tx, task_id, session).await?;
    }
    let children = children(tx, task_id).await?;
    let mut task = task_json(tx, task_id).await.map_err(write_error)?;
    let receipts = match capture.evidence {
        Some(evidence) => evidence.check(tx, task_id).await?,
        None => rules::landing_receipts(tx, task_id).await?,
    };
    if let Some(commits) = &request.prospective_commits {
        task["commits"] = json!(commits);
    }
    let rows = rules::all(tx, task_project).await?;
    let effective = rules::effective(&rows, &task_project_text);
    let project_policy = rules::installed_project_policy(&effective, &rows);
    let attestations = attestations(tx, task_id).await?;
    let mut facts = Map::new();
    facts.insert("closure_intent".to_owned(), json!("explicit"));
    facts.extend(capture.facts.clone());
    if let Some(evidence) = capture.evidence {
        evidence
            .integration
            .capture(project_policy.as_ref(), &evidence.raw_receipts, &mut facts)
            .await?;
    }
    facts.extend(subtree_facts(tx, task_id).await?);
    let children_closed = children.iter().all(|child| child["closed"] == true);
    facts.insert("children".to_owned(), Value::Array(children));
    facts.insert("children_closed".to_owned(), json!(children_closed));
    facts.insert("claimants".to_owned(), json!(claimants(tx, task_id).await?));
    facts.insert(
        "project_policy_available".to_owned(),
        json!(project_policy.is_some()),
    );
    facts.insert(
        "project_policy".to_owned(),
        Value::Object(project_policy.unwrap_or_default()),
    );
    facts.insert("landing_receipts".to_owned(), Value::Array(receipts));
    let caller = json!({
        "session_id": request.session_id,
        "definition": resolved.name,
        "definition_hash": resolved.digest,
        "capabilities": resolved.capabilities,
        "project_id": session.as_ref().and_then(|session| session.project_id.clone()),
        "machine_id": session.as_ref().and_then(|session| session.machine_id.clone()),
    });
    let snapshot = ClosureSnapshot {
        event: if capture.landing {
            "task_land"
        } else {
            "task_close"
        }
        .to_owned(),
        task: object(task),
        caller: object(caller),
        reason: request.reason.clone(),
        attestations,
        facts,
    };
    Ok(PreparedClosure {
        snapshot,
        agent: resolved.agent,
        rules: effective
            .into_iter()
            .map(|rule| rule.value().clone())
            .collect(),
    })
}

/// `task_protection_refusal` for a session whose definition respects task protections
/// (`_lifecycle_close.py:97-105`). The refusal names no candidate commit (D63).
async fn protection(
    tx: &Transaction<'_>,
    task_id: &str,
    session: &Session,
) -> Result<(), CloseRefusal> {
    let machine = session.machine_id.as_deref().unwrap_or_default();
    match crate::policy::refusal_in(tx, task_id, &session.id.to_string(), machine).await {
        Ok(None) => Ok(()),
        Ok(Some(refusal)) => Err(CloseRefusal::Protected(refusal)),
        Err(WriteError::Transaction(error)) => Err(CloseRefusal::Transaction(error)),
        Err(WriteError::PolicyUnavailable(cause)) => {
            Err(CloseRefusal::ProtectionPolicyUnavailable(cause))
        }
        Err(other) => Err(CloseRefusal::ProtectionPolicyUnavailable(other.to_string())),
    }
}

/// The task's direct children, each locked without waiting. A child already closing toward
/// this parent holds its row; its absence asks the caller to retry.
async fn children(tx: &Transaction<'_>, task_id: &str) -> Result<Vec<Value>, CloseRefusal> {
    let ids = tx
        .query(
            "SELECT id::text FROM tasks WHERE parent_task_id = $1::text::uuid",
            &[&task_id],
        )
        .await?
        .iter()
        .map(|row| row.try_get::<_, String>(0))
        .collect::<Result<BTreeSet<_>, _>>()
        .map_err(row_error)?;
    let rows = tx
        .query(
            "SELECT t.id::text, t.title, t.closed_at IS NOT NULL FROM tasks t
             WHERE t.parent_task_id = $1::text::uuid ORDER BY t.id FOR SHARE SKIP LOCKED",
            &[&task_id],
        )
        .await?;
    let mut locked = BTreeSet::new();
    let mut children = Vec::with_capacity(rows.len());
    for row in &rows {
        let id: String = row.try_get(0).map_err(row_error)?;
        let title: Option<String> = row.try_get(1).map_err(row_error)?;
        let closed: bool = row.try_get(2).map_err(row_error)?;
        locked.insert(id.clone());
        children.push(json!({"id": id, "title": title, "closed": closed}));
    }
    if locked != ids {
        return Err(CloseRefusal::Stale(task_id.to_owned()));
    }
    Ok(children)
}

/// `capture_subtree_facts`: every descendant locked without waiting, its task and attestation
/// records, and the revision digest over them.
async fn subtree_facts(
    tx: &Transaction<'_>,
    task_id: &str,
) -> Result<Map<String, Value>, CloseRefusal> {
    let ids = descendant_ids(tx, task_id).await?;
    let locked = if ids.is_empty() {
        Vec::new()
    } else {
        let wanted: Vec<&str> = ids.iter().map(String::as_str).collect();
        tx.query(
            "SELECT t.id::text FROM tasks t WHERE t.id = ANY($1::text[]::uuid[])
             ORDER BY t.id FOR NO KEY UPDATE SKIP LOCKED",
            &[&wanted],
        )
        .await?
        .iter()
        .map(|row| row.try_get::<_, String>(0))
        .collect::<Result<Vec<_>, _>>()
        .map_err(row_error)?
    };
    let stale = || CloseRefusal::Stale(task_id.to_owned());
    if locked.iter().cloned().collect::<BTreeSet<_>>() != ids {
        return Err(stale());
    }
    if descendant_ids(tx, task_id).await? != ids {
        return Err(stale());
    }
    let mut descendants = Vec::with_capacity(locked.len());
    let mut closed = true;
    for id in &locked {
        let task = task_json(tx, id).await.map_err(write_error)?;
        closed &= !task["closed_at"].is_null();
        let records = attestations(tx, id).await?;
        let superseded: BTreeSet<&str> = records
            .iter()
            .filter_map(|record| record["supersedes_id"].as_str())
            .collect();
        let current: Vec<Value> = records
            .iter()
            .filter(|record| {
                !record["id"]
                    .as_str()
                    .is_some_and(|id| superseded.contains(id))
            })
            .cloned()
            .collect();
        descendants.push(json!({
            "task": task,
            "attestations": current,
            "all_attestations": records,
        }));
    }
    let descendants = Value::Array(descendants);
    let revision = dumps(&Json::from(&descendants), CANONICAL)
        .map_err(|_| CloseRefusal::SnapshotUnavailable(BAD_HISTORY))?;
    let revision: String = Sha256::digest(revision.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let mut facts = Map::new();
    facts.insert("descendants".to_owned(), descendants);
    facts.insert("descendants_closed".to_owned(), json!(closed));
    facts.insert("subtree_revision".to_owned(), json!(revision));
    Ok(facts)
}

async fn descendant_ids(
    tx: &Transaction<'_>,
    task_id: &str,
) -> Result<BTreeSet<String>, CloseRefusal> {
    tx.query(DESCENDANTS, &[&task_id])
        .await?
        .iter()
        .map(|row| row.try_get::<_, String>(0))
        .collect::<Result<_, _>>()
        .map_err(row_error)
}

/// `sorted(claimant_sessions(...))`: every session that ever claimed the task, in code-point
/// order.
async fn claimants(tx: &Transaction<'_>, task_id: &str) -> Result<Vec<String>, CloseRefusal> {
    let sessions: BTreeSet<String> = tx
        .query(
            "SELECT session_id::text FROM session_tasks
             WHERE task_id = $1::text::uuid AND action = 'claimed'",
            &[&task_id],
        )
        .await?
        .iter()
        .map(|row| row.try_get::<_, String>(0))
        .collect::<Result<_, _>>()
        .map_err(row_error)?;
    Ok(sessions.into_iter().collect())
}

/// `list_attestations` in this transaction.
async fn attestations(tx: &Transaction<'_>, task_id: &str) -> Result<Vec<Value>, CloseRefusal> {
    let rows = tx.query(ATTESTATIONS, &[&task_id]).await?;
    attestation_rows(task_id, &rows).map_err(|error| match error {
        ReadError::Database(error) => row_error(error),
        ReadError::Integrity(_) | ReadError::UnsupportedSessionRef(_) => {
            CloseRefusal::SnapshotUnavailable(BAD_HISTORY)
        }
    })
}

fn write_error(error: WriteError) -> CloseRefusal {
    match error {
        WriteError::NotFound(task_id) => CloseRefusal::NotFound(task_id),
        WriteError::Transaction(error) => CloseRefusal::Transaction(error),
        _ => CloseRefusal::SnapshotUnavailable(NO_TASK),
    }
}

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(fields) => fields,
        _ => Map::new(),
    }
}
