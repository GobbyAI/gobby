//! Session registration, ported from Python's `SessionManager.register`.

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use gobby_core::checkout_admission::{self, Error as CheckoutError};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::hub_identity::{system_session_external_id, system_session_id};
use gobby_core::postgres_pool::{Pool, RowError, Transaction, TransactionError};
use gobby_core::process_identity::recorded_process_is_alive;
use gobby_core::project::PERSONAL_PROJECT_ID;
use gobby_core::session_variables::SessionVariableMutation;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::events::StatusEffects;
use crate::hook_rows::HookMutationScope;
use crate::hook_rows::run_hook::{RunConversation, VerifiedRun, may_register};
use crate::http::truthy;
use crate::model::{SessionRow, terminal_context};
use crate::mutate::{
    CONTESTED_TERMINAL_EXPIRY, SessionLock, StatusSink, allocate_sequence, move_to_project,
    status_transition,
};
use crate::ports::TerminalBinding;
use crate::store::{SELECT_SESSIONS, session_row};

/// The session type for terminal registration.
const TERMINAL: &str = "terminal";
const MAX_PARENT_CHAIN_DEPTH: usize = 1000;

/// Optional metadata supplied by an admitted machine.
pub struct MachineIngressMetadata<'a> {
    pub hostname: Option<&'a str>,
    pub os: Option<&'a str>,
    pub label: Option<&'a str>,
    pub tailscale_name: Option<&'a str>,
}

/// Refresh a known machine while preserving ownership and omitted metadata.
pub async fn refresh_machine_ingress(
    pool: &Pool,
    machine_id: Uuid,
    metadata: MachineIngressMetadata<'_>,
) -> Result<(), TransactionError> {
    pool.transaction(None, async |tx| {
        tx.execute(
            "UPDATE machines
             SET hostname = COALESCE($2, hostname),
                 os = COALESCE($3, os),
                 label = COALESCE($4, label),
                 tailscale_name = COALESCE($5, tailscale_name),
                 last_seen = CASE
                     WHEN statement_timestamp() >= last_seen + INTERVAL '5 minutes'
                     THEN statement_timestamp()
                     ELSE last_seen
                 END
             WHERE id = $1
               AND (statement_timestamp() >= last_seen + INTERVAL '5 minutes'
                 OR COALESCE($2, hostname) IS DISTINCT FROM hostname
                 OR COALESCE($3, os) IS DISTINCT FROM os
                 OR COALESCE($4, label) IS DISTINCT FROM label
                 OR COALESCE($5, tailscale_name) IS DISTINCT FROM tailscale_name)",
            &[
                &machine_id,
                &metadata.hostname,
                &metadata.os,
                &metadata.label,
                &metadata.tailscale_name,
            ],
        )
        .await?;
        Ok(())
    })
    .await
}

/// The variable that keeps a parked seat's claims for an operator.
const OPERATOR_CLAIM_HOLD: &str = "operator_claim_hold";

/// Python's `LIVE_SESSION_STATUSES`.
pub const LIVE_STATUSES: [&str; 8] = [
    "active",
    "paused",
    "waiting",
    "idle",
    "interrupted",
    "awaiting_input",
    "awaiting_approval",
    "awaiting_handoff",
];

pub struct Registration<'a> {
    pub external_id: &'a str,
    pub source: &'a str,
    pub machine_id: Uuid,
    pub project_id: Uuid,
    pub transcript_path: Option<&'a str>,
    pub git_branch: Option<&'a str>,
    pub parent_session_id: Option<Uuid>,
    pub agent_run_id: Option<Uuid>,
    pub agent_depth: i32,
    pub sandbox_enabled: Option<bool>,
    pub sandbox_policy_hash: Option<&'a str>,
}

/// What a missing transcript path does to an existing row.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum MissingTranscript {
    /// HTTP always sends the field, so a missing value clears it.
    Clear,
    /// MCP and child registration have no such field, so the stored path stays.
    Keep,
}

#[derive(Default)]
pub(crate) struct RegistrationDetails<'a> {
    pub bound_session: Option<Uuid>,
    pub reuse_any_project: bool,
    pub set_parent: bool,
    pub terminal_context: Option<&'a Map<String, Value>>,
    pub workflow_name: Option<&'a str>,
    pub workspace_path: Option<&'a str>,
    pub refused_workspace: Option<&'a str>,
    /// The verified run whose hook registers, which may register only its own conversation.
    pub run: Option<VerifiedRun>,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum RegisterError {
    #[error("Machine {0} is not registered; run authenticated enrollment first")]
    MachineNotRegistered(Uuid),
    #[error("Session {session_id} belongs to machine {owner}, not current machine {current}")]
    MachineOwnership {
        session_id: Uuid,
        owner: Uuid,
        current: Uuid,
    },
    #[error("the session row disappeared during registration")]
    Disappeared,
    #[error("the bound hook session changed before registration")]
    BindingChanged,
    #[error("the run may not register that conversation")]
    RunRefused,
    #[error(transparent)]
    Checkout(#[from] CheckoutError),
    #[error("the terminal workspace could not be admitted")]
    ReviveCheckout {
        path: String,
        #[source]
        error: CheckoutError,
    },
    #[error(transparent)]
    Storage(#[from] TransactionError),
}

impl RegisterError {
    /// Python's `MachineOwnershipMismatchError.to_dict()`, for that error only.
    pub(crate) fn ownership_envelope(&self) -> Option<Value> {
        let Self::MachineOwnership {
            session_id,
            owner,
            current,
        } = self
        else {
            return None;
        };
        Some(machine_ownership_envelope(
            &session_id.to_string(),
            &owner.to_string(),
            &current.to_string(),
        ))
    }
}

/// `MachineOwnershipMismatchError.to_dict()` for a session named by its ID, or by its external
/// ID when the caller asked for another machine before any row was read.
pub(crate) fn machine_ownership_envelope(session: &str, owner: &str, current: &str) -> Value {
    json!({
        "success": false,
        "error": format!(
            "Session {session} belongs to machine {owner}, not current machine {current}"
        ),
        "error_code": "machine_ownership_mismatch",
        "resource_kind": "session",
        "resource_id": session,
        "owner_machine_id": owner,
        "current_machine_id": current,
    })
}

impl From<RegisterError> for DomainError {
    fn from(error: RegisterError) -> Self {
        match error {
            RegisterError::MachineNotRegistered(_) | RegisterError::MachineOwnership { .. } => {
                DomainError::new(DomainErrorClass::Conflict, error.to_string())
            }
            error => DomainError::internal(error),
        }
    }
}

pub(crate) struct Registered {
    pub row: SessionRow,
    /// The session change event Python publishes for this outcome.
    pub event: &'static str,
}

/// Register a resolved session in the caller's transaction.
///
/// HTTP and MCP resolve their own caller and project rules before reaching this
/// storage interface. A caller creating a sandboxed child can supply its policy hash.
pub async fn register_session_in(
    transaction: &Transaction<'_>,
    registration: &Registration<'_>,
) -> Result<SessionRow, DomainError> {
    Ok(
        register_in(transaction, registration, MissingTranscript::Keep)
            .await?
            .row,
    )
}

/// The fields of a fresh browser conversation, before its provider attaches a runtime.
pub struct WebChatRegistration<'a> {
    pub machine_id: Uuid,
    pub project_id: Uuid,
    pub source: &'a str,
    pub model: Option<&'a str>,
    pub is_local: bool,
    pub sandbox_policy_hash: &'a str,
}

/// Allocate the project sequence and insert a fresh web-chat session in the caller's transaction.
pub async fn register_web_chat_in(
    tx: &Transaction<'_>,
    registration: WebChatRegistration<'_>,
) -> Result<Uuid, TransactionError> {
    let sequence = allocate_sequence(tx, registration.project_id).await?;
    let id = Uuid::new_v4();
    let external = format!("web-chat-bootstrap:{}", Uuid::new_v4());
    tx.execute(
        "INSERT INTO sessions (id, external_id, machine_id, project_id, source, model,
             is_local, sandbox_enabled, sandbox_policy_hash, seq_num, session_type, status,
             agent_depth, had_edits, message_count, turn_count, tool_call_count)
         VALUES ($1, $2, $3, $4, $5, $6, $7, FALSE, $8, $9, 'web_chat', 'active', 0, FALSE, 0, 0, 0)",
        &[&id, &external, &registration.machine_id, &registration.project_id,
          &registration.source, &registration.model, &registration.is_local,
          &registration.sandbox_policy_hash, &sequence],
    ).await?;
    Ok(id)
}

/// [`register_session_in`], with `None` for an identity that another machine owns. Only that
/// refusal is permanent; an unregistered machine or a storage failure can pass, and is an error.
pub async fn register_local_session_in(
    transaction: &Transaction<'_>,
    registration: &Registration<'_>,
) -> Result<Option<SessionRow>, DomainError> {
    match register_in(transaction, registration, MissingTranscript::Keep).await {
        Ok(registered) => Ok(Some(registered.row)),
        Err(RegisterError::MachineOwnership { .. }) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Run a registration's whole transaction once more when its session row went while it waited
/// for the variable lock. That lock is the last in the order, so only a new transaction can
/// look for the identity again.
pub(crate) async fn retry_disappeared<T, F>(register: impl Fn() -> F) -> Result<T, RegisterError>
where
    F: Future<Output = Result<T, RegisterError>>,
{
    match register().await {
        Err(RegisterError::Disappeared) => register().await,
        answer => answer,
    }
}

/// Create the session, or reuse the row that already holds its external identity. A row
/// found in another project moves to the requested one and keeps its ID.
pub(crate) async fn register_in(
    tx: &Transaction<'_>,
    registration: &Registration<'_>,
    missing_transcript: MissingTranscript,
) -> Result<Registered, RegisterError> {
    register_with_details(
        tx,
        registration,
        missing_transcript,
        &RegistrationDetails::default(),
    )
    .await
}

pub(crate) async fn register_with_details(
    tx: &Transaction<'_>,
    registration: &Registration<'_>,
    missing_transcript: MissingTranscript,
    details: &RegistrationDetails<'_>,
) -> Result<Registered, RegisterError> {
    let now = Utc::now();
    let lock = SessionLock::Registration {
        external_id: registration.external_id,
        source: registration.source,
        session_type: TERMINAL,
    };
    if let Some(path) = details.workspace_path {
        checkout_admission::admit_path(tx, registration.machine_id, registration.project_id, path)
            .await
            .map_err(|error| match error {
                CheckoutError::Transaction(error) => RegisterError::Storage(error),
                error => RegisterError::Checkout(error),
            })?;
    }
    if let Some(session) = details.bound_session {
        tx.acquire_lock(&lock).await?;
        let statement = format!(
            "{SELECT_SESSIONS} WHERE s.id = $1 AND s.machine_id = $2 AND s.project_id = $3
             AND s.external_id = $4 AND s.source = $5 AND s.session_type = $6 FOR UPDATE OF s"
        );
        let row: SessionRow = tx
            .query_opt_as(
                &statement,
                &[
                    &session,
                    &registration.machine_id,
                    &registration.project_id,
                    &registration.external_id,
                    &registration.source,
                    &TERMINAL,
                ],
            )
            .await?
            .ok_or(RegisterError::BindingChanged)?;
        let row = if row.transcript_path.is_none()
            && let Some(transcript) = registration.transcript_path
            && !row
                .status
                .as_deref()
                .is_some_and(|status| crate::lineage::TERMINAL_STATUSES.contains(&status))
        {
            tx.execute(
                "UPDATE sessions SET transcript_path = $2, updated_at = $3 WHERE id = $1",
                &[&row.id, &transcript, &now],
            )
            .await?;
            session_row(tx, row.id)
                .await?
                .ok_or(RegisterError::Disappeared)?
        } else {
            row
        };
        return Ok(Registered {
            row,
            event: "session_updated",
        });
    }
    let known = tx
        .query_opt(
            "SELECT 1 FROM machines WHERE id = $1",
            &[&registration.machine_id],
        )
        .await?;
    if known.is_none() {
        return Err(RegisterError::MachineNotRegistered(registration.machine_id));
    }
    tx.execute(
        "UPDATE machines SET last_seen = $2
         WHERE id = $1 AND $2 >= last_seen + INTERVAL '5 minutes'",
        &[&registration.machine_id, &now],
    )
    .await?;
    if registration.parent_session_id == Some(system_session_id(registration.machine_id)) {
        restore_system_session(tx, registration.machine_id).await?;
    }
    tx.acquire_lock(&lock).await?;
    refuse_foreign_owner(tx, registration).await?;

    let mut existing = find(tx, registration, Some(registration.project_id)).await?;
    if existing.is_none() && details.reuse_any_project {
        existing = find(tx, registration, None).await?;
    } else if existing.is_none() {
        tx.acquire_lock(&SessionLock::Recovery(registration.project_id))
            .await?;
        if let Some(elsewhere) = newest(tx, registration, None).await? {
            // The move takes the sequence lock, which comes before the variable lock.
            tx.acquire_lock(&SessionLock::Sequence(registration.project_id))
                .await?;
            tx.acquire_lock(&SessionVariableMutation {
                session_id: elsewhere,
            })
            .await?;
            identified(tx, registration, elsewhere, None).await?;
            existing = move_to_project(tx, elsewhere, registration.project_id).await?;
            if existing.is_none() {
                return Err(RegisterError::Disappeared);
            }
        }
    }
    if let Some(existing) = existing {
        refuse_foreign_run(tx, registration, details.run).await?;
        return reuse(tx, registration, existing, missing_transcript, details, now).await;
    }

    let id = Uuid::new_v4();
    let parent = sanitized_parent(tx, id, registration.parent_session_id).await?;
    let sequence = allocate_sequence(tx, registration.project_id).await?;
    refuse_foreign_run(tx, registration, details.run).await?;
    // A writer outside the registration lock can take the identity first. The insert then
    // writes nothing and the winning row is reused, but never by a run's hook.
    let inserted = tx
        .execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id,
                 transcript_path, git_branch, parent_session_id, agent_run_id, agent_depth,
                 session_type, is_local, sandbox_enabled, sandbox_policy_hash,
                 workspace_generation, status, seq_num, had_edits, message_count, turn_count,
                 tool_call_count, terminal_context, workflow_name, workspace_path)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, FALSE, $12, $13,
                 CASE WHEN $17::text <> '' THEN 1 ELSE 0 END, 'active', $14, FALSE, 0, 0, 0,
                 $15, $16, $17)
             ON CONFLICT DO NOTHING",
            &[
                &id,
                &registration.external_id,
                &registration.machine_id,
                &registration.source,
                &registration.project_id,
                &registration.transcript_path,
                &registration.git_branch,
                &parent,
                &registration.agent_run_id,
                &registration.agent_depth,
                &TERMINAL,
                &registration.sandbox_enabled,
                &registration.sandbox_policy_hash,
                &sequence,
                &details.terminal_context.map(|context| json!(context)),
                &details.workflow_name,
                &details.workspace_path,
            ],
        )
        .await?;
    if inserted == 0 {
        if details.run.is_some() {
            return Err(RegisterError::RunRefused);
        }
        let winner = find(tx, registration, Some(registration.project_id))
            .await?
            .ok_or(RegisterError::Disappeared)?;
        return reuse(tx, registration, winner, missing_transcript, details, now).await;
    }
    Ok(Registered {
        row: session_row(tx, id)
            .await?
            .ok_or(RegisterError::Disappeared)?,
        event: "session_created",
    })
}

/// Recreate this machine's system session when a child names it and its row is gone. The
/// daemon's start creates it, so this normally writes nothing.
///
/// The machine row is locked first, as a fresh child locks it before it may restore the
/// same row, so two restores never wait on each other's uncommitted insert out of order.
async fn restore_system_session(
    tx: &Transaction<'_>,
    machine_id: Uuid,
) -> Result<(), TransactionError> {
    tx.execute(
        "SELECT 1 FROM machines WHERE id = $1 FOR NO KEY UPDATE",
        &[&machine_id],
    )
    .await?;
    tx.execute(
        "INSERT INTO sessions
             (id, external_id, machine_id, source, project_id, status, agent_depth)
         VALUES ($1, $2, $3, 'system', $4::text::uuid, 'active', 0)
         ON CONFLICT (id) DO NOTHING",
        &[
            &system_session_id(machine_id),
            &system_session_external_id(machine_id),
            &machine_id,
            &PERSONAL_PROJECT_ID,
        ],
    )
    .await?;
    Ok(())
}

/// Refuse an identity that another machine holds in any project.
async fn refuse_foreign_owner(
    tx: &Transaction<'_>,
    registration: &Registration<'_>,
) -> Result<(), RegisterError> {
    let foreign = tx
        .query_opt(
            "SELECT id, machine_id FROM sessions
             WHERE external_id = $1 AND source = $2 AND session_type = $3
               AND status <> 'deleted' AND machine_id <> $4
             LIMIT 1",
            &[
                &registration.external_id,
                &registration.source,
                &TERMINAL,
                &registration.machine_id,
            ],
        )
        .await?;
    match foreign {
        Some(row) => Err(RegisterError::MachineOwnership {
            session_id: row.try_get(0).map_err(storage)?,
            owner: row.try_get(1).map_err(storage)?,
            current: registration.machine_id,
        }),
        None => Ok(()),
    }
}

/// Refuse a verified run's hook a conversation that is not its run's. Its row can have moved
/// since the hook was admitted.
async fn refuse_foreign_run(
    tx: &Transaction<'_>,
    registration: &Registration<'_>,
    run: Option<VerifiedRun>,
) -> Result<(), RegisterError> {
    let Some(by) = run else {
        return Ok(());
    };
    let reported = RunConversation {
        by,
        source: registration.source,
        conversation: registration.external_id,
    };
    if may_register(tx, &reported).await? {
        Ok(())
    } else {
        Err(RegisterError::RunRefused)
    }
}

/// The row holding this external identity in `project`, or the most recently updated one
/// in any project.
///
/// It stays locked until the transaction ends, so `reuse` decides on a status that no other
/// writer can change. `reuse` can bring an ended session back, so the session's variable lock
/// comes before its row.
async fn find(
    tx: &Transaction<'_>,
    registration: &Registration<'_>,
    project: Option<Uuid>,
) -> Result<Option<SessionRow>, RegisterError> {
    let Some(session_id) = newest(tx, registration, project).await? else {
        return Ok(None);
    };
    tx.acquire_lock(&SessionVariableMutation { session_id })
        .await?;
    identified(tx, registration, session_id, project)
        .await
        .map(Some)
}

/// Lock the row that [`newest`] named, if it still holds this external identity. It can have
/// changed while this transaction waited for the session's variable lock.
async fn identified(
    tx: &Transaction<'_>,
    registration: &Registration<'_>,
    session_id: Uuid,
    project: Option<Uuid>,
) -> Result<SessionRow, RegisterError> {
    let statement = format!(
        "{SELECT_SESSIONS} WHERE s.id = $1 AND s.external_id = $2 AND s.source = $3
         AND s.session_type = $4 AND ($5::uuid IS NULL OR s.project_id = $5) FOR UPDATE OF s"
    );
    let row = tx
        .query_opt_as(
            &statement,
            &[
                &session_id,
                &registration.external_id,
                &registration.source,
                &TERMINAL,
                &project,
            ],
        )
        .await?;
    row.ok_or(RegisterError::Disappeared)
}

/// The ID of the row that [`identified`] locks, read without a lock.
async fn newest(
    tx: &Transaction<'_>,
    registration: &Registration<'_>,
    project: Option<Uuid>,
) -> Result<Option<Uuid>, TransactionError> {
    let row = tx
        .query_opt(
            "SELECT id FROM sessions WHERE external_id = $1 AND source = $2 AND session_type = $3
             AND ($4::uuid IS NULL OR project_id = $4) ORDER BY updated_at DESC LIMIT 1",
            &[
                &registration.external_id,
                &registration.source,
                &TERMINAL,
                &project,
            ],
        )
        .await?;
    Ok(row.map(|row| row.try_get(0)).transpose()?)
}

/// Python's `update_existing_session`. An expired terminal session is returned untouched,
/// because only its own caller may revive it.
async fn reuse(
    tx: &Transaction<'_>,
    registration: &Registration<'_>,
    existing: SessionRow,
    missing_transcript: MissingTranscript,
    details: &RegistrationDetails<'_>,
    now: DateTime<Utc>,
) -> Result<Registered, RegisterError> {
    let event = "session_updated";
    if existing.machine_id != registration.machine_id {
        return Err(RegisterError::MachineOwnership {
            session_id: existing.id,
            owner: existing.machine_id,
            current: registration.machine_id,
        });
    }
    if existing.parent_session_id == Some(existing.id) {
        tx.execute(
            "UPDATE sessions SET parent_session_id = NULL, updated_at = $2
             WHERE id = $1 AND parent_session_id = id",
            &[&existing.id, &now],
        )
        .await?;
    }
    if existing.status.as_deref() == Some("expired") {
        let row = session_row(tx, existing.id)
            .await?
            .ok_or(RegisterError::Disappeared)?;
        return Ok(Registered { row, event });
    }
    // A requested parent is written even when the guard turned it into none.
    let parent = sanitized_parent(tx, existing.id, registration.parent_session_id).await?;
    let terminal_update = details.terminal_context.map(|context| {
        Value::Object(
            context
                .iter()
                .filter(|(_, value)| !value.is_null())
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
        )
    });
    let workspace = details.workspace_path.filter(|path| !path.is_empty());
    tx.execute(
        "UPDATE sessions SET
             transcript_path = CASE WHEN $2 THEN transcript_path ELSE $3 END,
             git_branch = $4,
             parent_session_id = CASE WHEN $5 THEN $6 ELSE parent_session_id END,
             agent_run_id = COALESCE($7, agent_run_id),
             sandbox_enabled = COALESCE($8, sandbox_enabled),
             sandbox_policy_hash = COALESCE($9, sandbox_policy_hash),
             terminal_context = CASE
                 WHEN $11::jsonb IS NULL THEN terminal_context
                 WHEN $11 ->> 'gobby_codex_clear_origin' IS NOT NULL
                      AND terminal_context ->> 'gobby_codex_clear_origin' IS NOT NULL
                      AND NOT (
                          terminal_context ->> 'gobby_codex_clear_origin' = 'pending'
                          AND terminal_context ->> 'parent_pid' IS NULL
                      ) THEN terminal_context
                 ELSE COALESCE(terminal_context, '{}'::jsonb) || $11
             END,
             workflow_name = COALESCE($12, workflow_name),
             workspace_generation = CASE
                 WHEN ($13::text IS NOT NULL AND workspace_path IS DISTINCT FROM $13)
                   OR workspace_path = $14::text THEN workspace_generation + 1
                 ELSE workspace_generation
             END,
             workspace_path = CASE WHEN workspace_path = $14::text THEN NULL
                                   ELSE COALESCE($13, workspace_path) END,
             status = CASE WHEN status = 'deleted' THEN status ELSE 'active' END,
             updated_at = $10,
             last_activity = $10
         WHERE id = $1",
        &[
            &existing.id,
            &(registration.transcript_path.is_none()
                && missing_transcript == MissingTranscript::Keep),
            &registration.transcript_path,
            &registration.git_branch,
            &(details.set_parent || registration.parent_session_id.is_some()),
            &parent,
            &registration.agent_run_id,
            &registration.sandbox_enabled,
            &registration.sandbox_policy_hash,
            &now,
            &terminal_update,
            &details.workflow_name,
            &workspace,
            &details.refused_workspace,
        ],
    )
    .await?;
    Ok(Registered {
        row: session_row(tx, existing.id)
            .await?
            .ok_or(RegisterError::Disappeared)?,
        event,
    })
}

/// `parent`, or none when its chain is cyclic, too deep, or leads back to `child`.
async fn sanitized_parent(
    tx: &Transaction<'_>,
    child: Uuid,
    parent: Option<Uuid>,
) -> Result<Option<Uuid>, TransactionError> {
    let mut seen = HashSet::new();
    let mut current = parent;
    while let Some(id) = current {
        if id == child || seen.len() >= MAX_PARENT_CHAIN_DEPTH || !seen.insert(id) {
            return Ok(None);
        }
        current = match tx
            .query_opt(
                "SELECT parent_session_id FROM sessions WHERE id = $1",
                &[&id],
            )
            .await?
        {
            Some(row) => row.try_get(0)?,
            None => None,
        };
    }
    Ok(parent)
}

fn storage(error: tokio_postgres::Error) -> TransactionError {
    TransactionError::from(RowError::from(error))
}

/// Reactivate an expired terminal row that its own session registered again. A
/// registration from another session, or from none, leaves it expired.
///
/// Returns the row as it stands afterwards, still expired when ownership refuses it.
///
/// Revival binds no pane. The stored context's pane id is not proof the session still runs
/// there (Python binds it, _terminal_revival.py:197-201); the next attested hook binds the pane
/// it proves.
pub(crate) async fn revive_registered(
    pool: &Pool,
    session: SessionRow,
    caller_session_id: Option<Uuid>,
    sink: StatusSink,
) -> Result<SessionRow, RegisterError> {
    if session.session_type != TERMINAL
        || session.status.as_deref() != Some("expired")
        || caller_session_id != Some(session.id)
    {
        return Ok(session);
    }
    revive_terminal(pool, session, false, None, &sink).await
}

/// Whether an expired terminal is too old for automatic revival.
pub fn past_revival_horizon(session: &SessionRow, now: DateTime<Utc>) -> bool {
    session.session_type == TERMINAL
        && session.status.as_deref() == Some("expired")
        && session.updated_at < now - chrono::Duration::hours(24)
}

pub(crate) async fn revive_terminal(
    pool: &Pool,
    session: SessionRow,
    from_activity: bool,
    terminals: Option<&dyn TerminalBinding>,
    sink: &StatusSink,
) -> Result<SessionRow, RegisterError> {
    if session.session_type != TERMINAL || session.status.as_deref() != Some("expired") {
        return Ok(session);
    }
    Ok(
        revive_terminal_row(pool, session.id, None, from_activity, terminals, sink)
            .await?
            .map_or(session, |(row, _)| row),
    )
}

/// Returns the row as it stands afterwards, and whether this call brought it back.
pub(crate) async fn revive_terminal_row(
    pool: &Pool,
    id: Uuid,
    scope: Option<HookMutationScope>,
    from_activity: bool,
    terminals: Option<&dyn TerminalBinding>,
    sink: &StatusSink,
) -> Result<Option<(SessionRow, bool)>, RegisterError> {
    let now = Utc::now();
    let lock = SessionVariableMutation { session_id: id };
    let attempt = async |detach: Option<&str>| {
        pool.transaction(Some(&lock), async |tx| -> Result<_, RegisterError> {
            tx.query_opt("SELECT 1 FROM sessions WHERE id = $1 FOR UPDATE", &[&id])
                .await?;
            let Some(current) = session_row(tx, id).await? else {
                return Ok(None);
            };
            if scope.is_some_and(|scope| !scope.matches(&current)) {
                return Ok(None);
            }
            if current.session_type != TERMINAL
                || current.status.as_deref() != Some("expired")
                || refuses_revival(tx, &current).await?
                || (from_activity
                    && (past_revival_horizon(&current, now)
                        || live_cli_holder(tx, &current).await?))
            {
                return Ok(Some((current, false)));
            }
            let path = current.workspace_path.as_deref();
            let clear = path.is_some() && path == detach;
            if let Some(path) = path.filter(|_| !clear)
                && let Err(error) =
                    checkout_admission::admit_path(tx, current.machine_id, current.project_id, path)
                        .await
            {
                return Err(match error {
                    CheckoutError::Transaction(error) => RegisterError::Storage(error),
                    error => RegisterError::ReviveCheckout {
                        path: path.to_owned(),
                        error,
                    },
                });
            }
            tx.execute(
                "UPDATE sessions SET status = 'active', transcript_processed = FALSE,
                     workspace_path = CASE WHEN $3 THEN NULL ELSE workspace_path END,
                     workspace_generation = workspace_generation + CASE WHEN $3 THEN 1 ELSE 0 END,
                     updated_at = $2, last_activity = $2
                 WHERE id = $1",
                &[&id, &now, &clear],
            )
            .await?;
            // The parked seat is back, so a guess about its expiry and an operator's hold
            // on its claims are both settled.
            tx.execute(
                "UPDATE session_variables
                 SET variables = variables - $2::text - $3::text, updated_at = $4
                 WHERE session_id = $1 AND (jsonb_exists(variables, $2::text)
                     OR jsonb_exists(variables, $3::text))",
                &[&id, &CONTESTED_TERMINAL_EXPIRY, &OPERATOR_CLAIM_HOLD, &now],
            )
            .await?;
            Ok(session_row(tx, id).await?.map(|row| (row, true)))
        })
        .await
    };
    let revived = match attempt(None).await {
        Err(RegisterError::ReviveCheckout {
            path,
            error: CheckoutError::Busy | CheckoutError::Stale,
        }) => attempt(Some(&path)).await?,
        result => result?,
    };
    let Some((row, changed)) = revived else {
        return Ok(None);
    };
    if changed {
        // Expiry released the pane, and a surviving CLI sends no start event to bind it
        // again.
        let context = terminal_context(row.terminal_context.as_ref());
        if let Some(terminals) = terminals
            && let Some(terminal) = context
                .as_ref()
                .and_then(|context| context.get("gobby_terminal_id"))
                .and_then(Value::as_str)
                .filter(|terminal| !terminal.is_empty())
        {
            terminals.bind_session(terminal, id, row.project_id).await;
        }
        sink(StatusEffects {
            session_id: id,
            project_id: row.project_id,
            event: "session_updated",
            transition: Some(status_transition(&row, "active", now)),
        });
    }
    Ok(Some((row, changed)))
}

async fn live_cli_holder(
    tx: &Transaction<'_>,
    session: &SessionRow,
) -> Result<bool, TransactionError> {
    let Some(Value::Object(context)) = terminal_context(session.terminal_context.as_ref()) else {
        return Ok(false);
    };
    let pid = match context.get("parent_pid") {
        Some(Value::Number(pid)) => pid.to_string(),
        Some(Value::String(pid)) if !pid.is_empty() => pid.clone(),
        _ => return Ok(false),
    };
    let rows = tx
        .query(
            "SELECT terminal_context FROM sessions WHERE machine_id = $1 AND id <> $2
         AND session_type = 'terminal' AND status = ANY($3)
         AND terminal_context ->> 'parent_pid' = $4",
            &[
                &session.machine_id,
                &session.id,
                &LIVE_STATUSES.as_slice(),
                &pid,
            ],
        )
        .await?;
    for row in rows {
        let stored: Option<Value> = row.try_get(0)?;
        if let Some(Value::Object(stored)) = terminal_context(stored.as_ref())
            && same_process(&context, &stored)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether the row is finished: retired for a fresh session, succeeded through a clear, or
/// recorded by a CLI process that exited.
async fn refuses_revival(
    tx: &Transaction<'_>,
    session: &SessionRow,
) -> Result<bool, TransactionError> {
    let variables = tx
        .query_opt(
            "SELECT variables -> 'fresh_session_retired',
                    variables -> 'clear_attempt' -> 'consumed_by'
             FROM session_variables WHERE session_id = $1",
            &[&session.id],
        )
        .await?;
    if let Some(variables) = variables {
        let retired: Option<Value> = variables.try_get(0)?;
        let consumed_by: Option<Value> = variables.try_get(1)?;
        if retired == Some(Value::Bool(true))
            || consumed_by
                .as_ref()
                .and_then(Value::as_str)
                .is_some_and(|by| !by.is_empty() && by != session.id.to_string())
        {
            return Ok(true);
        }
    }
    let Some(Value::Object(context)) = terminal_context(session.terminal_context.as_ref()) else {
        return Ok(false);
    };
    // A native clear leaves no marker: its successor is a live child row of the same CLI
    // process.
    let children = tx
        .query(
            "SELECT terminal_context FROM sessions
             WHERE parent_session_id = $1 AND id <> $1 AND source = $2
               AND session_type = 'terminal' AND status = ANY($3)",
            &[&session.id, &session.source, &LIVE_STATUSES.as_slice()],
        )
        .await?;
    for child in &children {
        let stored: Option<Value> = child.try_get(0)?;
        if let Some(Value::Object(child)) = terminal_context(stored.as_ref())
            && same_process(&child, &context)
        {
            return Ok(true);
        }
    }
    Ok(recorded_process_runs(&context) == Some(false))
}

/// Python's `terminal_process_contexts_match`.
pub(crate) fn same_process(first: &Map<String, Value>, second: &Map<String, Value>) -> bool {
    let same_terminal = ["gobby_terminal_id", "tty", "parent_pid"]
        .into_iter()
        .any(|field| truthy(first.get(field)) && first.get(field) == second.get(field));
    let same_number = |field: &str| {
        let number = first.get(field).and_then(number_or_text);
        number.is_some_and(|number| number > 0.0)
            && number == second.get(field).and_then(number_or_text)
    };
    same_terminal && same_number("parent_pid") && same_number("parent_create_time")
}

/// Whether the CLI process that the context names still runs. A context without a full
/// process identity proves nothing.
pub(crate) fn recorded_process_runs(context: &Map<String, Value>) -> Option<bool> {
    let pid = match context.get("parent_pid") {
        Some(Value::Number(pid)) => pid.as_u64(),
        Some(Value::String(pid)) if pid.bytes().all(|byte| byte.is_ascii_digit()) => {
            pid.parse().ok()
        }
        _ => None,
    };
    let started = context
        .get("parent_create_time")
        .and_then(number_or_text)
        .filter(|started| started.is_finite() && *started > 0.0);
    let (pid, started) = (pid.filter(|&pid| pid > 0)?, started?);
    Some(u32::try_from(pid).is_ok_and(|pid| recorded_process_is_alive(pid, started)))
}

/// A recorded number, or a string holding one.
fn number_or_text(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}
