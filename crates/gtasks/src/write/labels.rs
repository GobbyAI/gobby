//! Task label writes and their rules: the tools' claim, live-session and security-review rules
//! (src/gobby/mcp_proxy/tools/tasks/_lifecycle_labels.py:22-90,
//! src/gobby/mcp_proxy/tools/tasks/_live_session_label.py:26-76) and storage's security-review
//! removal rule (src/gobby/storage/tasks/_label_policy.py:37-73), each read inside the write's
//! transaction under the task row lock.
//!
//! Python's tool rule also admits a live-session change only once the session has loaded a
//! named instruction reference. That gate names bundled content, which native code may not
//! (AGENTS.md rule 16), so it is not ported (coordinator ruling c09988f7, a documented
//! difference); every other condition is.

use gobby_core::postgres_pool::{Pool, Transaction};
use gobby_templates::{FencedReadError, read_enabled_agent_definition_fenced};
use serde_json::Value;
use uuid::Uuid;

use super::annotations::{ClaimedWrite, ClaimedWriteError};
use super::claims::{
    ClaimAuthorityRefusal, ClaimedTransition, require_claim_authority_locked, session_role,
};
use super::update::OPERATOR_DEFINITION;
use super::{WriteError, column};

/// The label a task keeps until the operator or a granted seat removes it.
pub const SECURITY_REVIEW: &str = "security-review";
/// The label only an unspawned terminal session may add or remove.
pub const LIVE_SESSION: &str = "live-session";
/// The capability that lets a definition remove [`SECURITY_REVIEW`].
const REMOVE_SECURITY_REVIEW: &str = "remove_security_review_label";

const REVIEW_SESSIONLESS: &str =
    "Removing security-review requires an authenticated operator or policy owner.";
const REVIEW_OWNER: &str =
    "Removing security-review requires the operator or authorized policy owner.";

/// Why a label write wrote nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LabelRefusal {
    /// Python's `require_claim_authority`: `owner` claims the task (`task_ref`), and the call
    /// either has no session (`sessionless`) or one without authority over that claim.
    Claim {
        owner: Uuid,
        task_ref: String,
        sessionless: bool,
    },
    /// The tool's live-session or security-review rule; the text is Python's answer.
    Rule(String),
    /// Storage's security-review removal rule; the text is Python's `ValueError`.
    Storage(String),
    /// The tool's security-review rule met a caller session that does not resolve: Python's
    /// `resolve_session_id` raises its `ValueError`, uncaught by the tools.
    Unresolved(String),
}

impl LabelRefusal {
    pub(crate) fn claim(refusal: ClaimAuthorityRefusal, task_ref: String) -> Self {
        match refusal {
            ClaimAuthorityRefusal::SessionRequired { owner } => Self::Claim {
                owner,
                task_ref,
                sessionless: true,
            },
            ClaimAuthorityRefusal::ClaimedByOther { owner } => Self::Claim {
                owner,
                task_ref,
                sessionless: false,
            },
        }
    }

    /// The text Python answers or raises.
    pub fn message(&self, action: &str) -> String {
        match self {
            Self::Claim {
                owner,
                task_ref,
                sessionless: true,
            } => format!(
                "Cannot {action}: task {task_ref} is claimed by session '{owner}' and no session \
                 context is available."
            ),
            Self::Claim {
                owner, task_ref, ..
            } => format!("Cannot {action}: task {task_ref} is claimed by session '{owner}'."),
            Self::Rule(message) | Self::Storage(message) | Self::Unresolved(message) => {
                message.clone()
            }
        }
    }
}

/// Who storage's security-review rule judges.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LabelActor {
    /// Python's request principal `None` (`operator_label_changes`): an admitted HTTP caller
    /// other than a managed agent.
    Operator,
    /// The calling session, or no session.
    Session(Option<Uuid>),
}

/// A task's labels as stored; NULL is none.
pub(crate) fn stored_labels(value: Option<Value>) -> Vec<String> {
    value
        .as_ref()
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn removes_review(previous: &[String], next: &[String]) -> bool {
    previous.iter().any(|label| label == SECURITY_REVIEW)
        && !next.iter().any(|label| label == SECURITY_REVIEW)
}

/// The session columns the label rules read.
struct SessionFacts {
    project: Option<Uuid>,
    terminal: bool,
    spawned: bool,
}

async fn session_facts(
    tx: &Transaction<'_>,
    session: Uuid,
) -> Result<Option<SessionFacts>, WriteError> {
    let Some(row) = tx
        .query_opt(
            "SELECT project_id, COALESCE(session_type = 'terminal', FALSE),
                    NULLIF(agent_run_id::text, '') IS NOT NULL OR COALESCE(agent_depth, 0) <> 0
             FROM sessions WHERE id = $1 FOR SHARE",
            &[&session],
        )
        .await?
    else {
        return Ok(None);
    };
    Ok(Some(SessionFacts {
        project: column(&row, 0)?,
        terminal: column(&row, 1)?,
        spawned: column(&row, 2)?,
    }))
}

/// The session's `_agent_type`, empty as none.
async fn role(tx: &Transaction<'_>, session: Uuid) -> Result<Option<String>, WriteError> {
    Ok(session_role(tx, session)
        .await
        .map_err(|error| WriteError::PolicyUnavailable(error.to_string()))?
        .filter(|role| !role.is_empty()))
}

/// `session_agent_definition` then `holds(remove_security_review_label)`: `None` when `role`
/// names no enabled, valid definition in `project`, else whether it holds the capability. A
/// read that meets a definition write in flight fails closed.
async fn removal_grant(
    tx: &Transaction<'_>,
    role: &str,
    project: Uuid,
) -> Result<Option<bool>, WriteError> {
    match read_enabled_agent_definition_fenced(tx, role, Some(project)).await {
        Ok(definition) => {
            Ok(definition.map(|definition| definition.body.holds(REMOVE_SECURITY_REVIEW)))
        }
        Err(FencedReadError::Invalid) => Ok(None),
        Err(error) => Err(WriteError::PolicyUnavailable(error.to_string())),
    }
}

/// `is_operator_session`: an unspawned session whose role is none or the operator's.
fn operator(facts: &SessionFacts, role: Option<&str>) -> bool {
    !facts.spawned && role.is_none_or(|role| role == OPERATOR_DEFINITION)
}

/// `live_session_label_change_error` (`_live_session_label.py:26-76`) for the caller's
/// `session`, without the instruction-loaded gate: Python's answer when `previous` to `next`
/// drops security-review or changes live-session and the caller may not.
pub(crate) async fn tool_rule(
    tx: &Transaction<'_>,
    session: Option<Uuid>,
    previous: &[String],
    next: &[String],
) -> Result<Option<LabelRefusal>, WriteError> {
    let rule = |text: &str| Ok(Some(LabelRefusal::Rule(text.to_owned())));
    if removes_review(previous, next) {
        let Some(session) = session else {
            return rule(REVIEW_SESSIONLESS);
        };
        // `resolve_session_id` here is outside the tool's `try`, so an unknown session raises
        // `Session '{ref}' not found` (`session_resolution.py:160-161`).
        let Some(facts) = session_facts(tx, session).await? else {
            return Ok(Some(LabelRefusal::Unresolved(format!(
                "Session '{session}' not found"
            ))));
        };
        // The tool names the role by the session's resolved definition, so a role that names
        // none counts as no role.
        let resolved = match (role(tx, session).await?, facts.project) {
            (Some(role), Some(project)) => removal_grant(tx, &role, project)
                .await?
                .map(|holds| (role, holds)),
            _ => None,
        };
        let granted = resolved.as_ref().is_some_and(|(_, holds)| *holds);
        if !operator(&facts, resolved.as_ref().map(|(role, _)| role.as_str())) && !granted {
            return rule(REVIEW_OWNER);
        }
    }
    let live = |labels: &[String]| labels.iter().any(|label| label == LIVE_SESSION);
    if live(previous) == live(next) {
        return Ok(None);
    }
    let Some(session) = session else {
        return rule("Changing the live-session label requires an active session context.");
    };
    // Here the tool catches the resolver's `ValueError` and answers it.
    let Some(facts) = session_facts(tx, session).await? else {
        return rule("Changing the live-session label requires a resolvable session.");
    };
    if !facts.terminal {
        return rule("Changing the live-session label requires an interactive terminal session.");
    }
    if facts.spawned {
        return rule("Spawned and automated sessions cannot change the live-session label.");
    }
    Ok(None)
}

async fn facts_of(
    tx: &Transaction<'_>,
    session: Option<Uuid>,
) -> Result<Option<(Uuid, SessionFacts)>, WriteError> {
    let Some(session) = session else {
        return Ok(None);
    };
    Ok(session_facts(tx, session)
        .await?
        .map(|facts| (session, facts)))
}

/// `authorize_label_removal` (`_label_policy.py:37-73`) on a task of `project`: Python's
/// `ValueError` text when `previous` to `next` drops security-review and `actor` is neither the
/// operator nor a session of `project` that is the operator by its `_agent_type` or runs a
/// definition granted the removal.
pub(crate) async fn storage_rule(
    tx: &Transaction<'_>,
    project: Uuid,
    actor: LabelActor,
    previous: &[String],
    next: &[String],
) -> Result<Option<String>, WriteError> {
    if !removes_review(previous, next) {
        return Ok(None);
    }
    let session = match actor {
        LabelActor::Operator => return Ok(None),
        LabelActor::Session(session) => session,
    };
    if let Some((session, facts)) = facts_of(tx, session).await?
        && facts.project == Some(project)
    {
        let role = role(tx, session).await?;
        if operator(&facts, role.as_deref()) {
            return Ok(None);
        }
        if let Some(role) = role
            && removal_grant(tx, &role, project).await? == Some(true)
        {
            return Ok(None);
        }
    }
    Ok(Some(REVIEW_OWNER.to_owned()))
}

/// `add_label` or `remove_label` (`_lifecycle_labels.py:22-90`, `_lifecycle.py:235-269`) of
/// `label` by `write`'s caller, in one transaction: the claim authority check behind its locks and
/// the caller's session row, the tool's rules, storage's removal rule for a removal, then the
/// write. Adding a label the task has, or removing one it lacks, changes nothing, `updated_at`
/// included.
pub(crate) async fn change_label(
    pool: &Pool,
    write: &ClaimedWrite,
    label: &str,
    add: bool,
) -> Result<Result<(), LabelRefusal>, ClaimedWriteError> {
    pool.transaction(None, async |tx| {
        // The authority check may hold the caller's session variables, and the rules below lock
        // the caller's session row. An edit record locks the session before its variables, so the
        // session row is locked first here too, after the transition lock and the task row as
        // `update_checked` orders them.
        if let Some(caller) = write.caller {
            tx.acquire_lock(&ClaimedTransition).await?;
            tx.query_opt(
                "SELECT 1 FROM tasks WHERE id = $1 FOR UPDATE",
                &[&write.task_id],
            )
            .await?;
            tx.query_opt("SELECT 1 FROM sessions WHERE id = $1 FOR SHARE", &[&caller])
                .await?;
        }
        require_claim_authority_locked(
            tx,
            write.project_id,
            write.task_id,
            write.caller,
            write.current_machine,
        )
        .await?
        .map_err(ClaimedWriteError::Refused)?;
        let row = tx
            .query_one(
                "SELECT labels, project_id FROM tasks WHERE id = $1",
                &[&write.task_id],
            )
            .await?;
        let previous = stored_labels(column(&row, 0)?);
        let project: Uuid = column(&row, 1)?;
        let next: Vec<String> = if add {
            previous.iter().cloned().chain([label.to_owned()]).collect()
        } else {
            previous
                .iter()
                .filter(|item| *item != label)
                .cloned()
                .collect()
        };
        if let Some(refusal) = tool_rule(tx, write.caller, &previous, &next).await? {
            return Ok(Err(refusal));
        }
        if !add
            && let Some(message) = storage_rule(
                tx,
                project,
                LabelActor::Session(write.caller),
                &previous,
                &next,
            )
            .await?
        {
            return Ok(Err(LabelRefusal::Storage(message)));
        }
        let statement = if add {
            "UPDATE tasks
                SET labels = COALESCE(labels, '[]'::jsonb) || jsonb_build_array($2::text),
                    updated_at = now()
              WHERE id = $1 AND NOT COALESCE(labels, '[]'::jsonb) @> jsonb_build_array($2::text)"
        } else {
            "UPDATE tasks
                SET labels = COALESCE(labels, '[]'::jsonb) - $2::text, updated_at = now()
              WHERE id = $1 AND COALESCE(labels, '[]'::jsonb) @> jsonb_build_array($2::text)"
        };
        tx.execute(statement, &[&write.task_id, &label]).await?;
        Ok(Ok(()))
    })
    .await
}
