//! The project task-protection policy (src/gobby/tasks/lifecycle_access.py:60-93,
//! src/gobby/config/tasks.py:146-172).
//!
//! A checkout-free project evaluates the default policy with no file read; a
//! project with a checkout reads `task_protection_policy` from its primary
//! checkout's project metadata under the shared metadata guard.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::PathBuf;

use gobby_core::postgres_pool::{Pool, Transaction};
use gobby_core::project_metadata::{self, MAX_LOCK_WAIT};
use serde::Deserialize;
use serde_json::Value;

use crate::git::CHECKOUT_FREE_PROJECT_IDS;
use crate::write::{WriteError, column};

/// Which predicate refused, and on which task of the chain. `subject` is
/// `task #N` for the task itself and `ancestor task #N` for an ancestor, as
/// Python words it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProtectionRefusal {
    ForeignClaim {
        subject: String,
        owner: String,
    },
    ProtectedLabels {
        subject: String,
        labels: Vec<String>,
    },
    SubtreeRoot {
        subject: String,
    },
}

impl fmt::Display for ProtectionRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ForeignClaim { subject, owner } => {
                write!(f, "{subject} is claimed by session '{owner}'")
            }
            Self::ProtectedLabels { subject, labels } => {
                write!(f, "{subject} has protected labels: {}", labels.join(", "))
            }
            Self::SubtreeRoot { subject } => write!(f, "{subject} is a protected subtree root"),
        }
    }
}

/// `TaskProtectionPolicyConfig` (src/gobby/config/tasks.py:147-158): strict types,
/// unknown keys refused, foreign claims protected by default.
#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Policy {
    foreign_claims: bool,
    labels: Vec<String>,
    subtree_roots: Vec<String>,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            foreign_claims: true,
            labels: Vec::new(),
            subtree_roots: Vec::new(),
        }
    }
}

impl Policy {
    /// `load_project_task_protection_policy` (src/gobby/config/tasks.py:161-173) over
    /// metadata already read under the guard.
    fn from_metadata(metadata: Option<&project_metadata::Metadata>) -> Result<Self, WriteError> {
        let Some(value) = metadata.and_then(|map| map.get("task_protection_policy")) else {
            return Ok(Self::default());
        };
        let mut policy = Self::deserialize(value).map_err(|_| unavailable("is malformed"))?;
        // `validate_roots`: `#N` refs stay as written, anything else must be a UUID.
        for root in &mut policy.subtree_roots {
            if !is_seq_ref(root) {
                *root = uuid::Uuid::parse_str(root)
                    .map_err(|_| unavailable("is malformed"))?
                    .to_string();
            }
        }
        Ok(policy)
    }
}

fn is_seq_ref(text: &str) -> bool {
    text.strip_prefix('#').is_some_and(|digits| {
        digits.starts_with(|c: char| ('1'..='9').contains(&c))
            && digits.bytes().all(|b| b.is_ascii_digit())
    })
}

fn unavailable(cause: &str) -> WriteError {
    WriteError::PolicyUnavailable(format!("the project's task_protection_policy {cause}"))
}

/// Evaluate the protection policy for `task_id` and each of its ancestors, each
/// against its own project's policy, for a caller bound by protections.
/// `Ok(None)` admits the mutation. A policy that cannot be read refuses with
/// `WriteError::PolicyUnavailable`.
pub async fn protection_refusal(
    pool: &Pool,
    task_id: &str,
    caller_session_id: &str,
    machine_id: &str,
) -> Result<Option<ProtectionRefusal>, WriteError> {
    pool.transaction(None, async |tx| {
        refusal_in(tx, task_id, caller_session_id, machine_id).await
    })
    .await
}

/// [`protection_refusal`] inside a caller's transaction. The walk takes no locks and
/// each statement reads its own snapshot, so a concurrent claim, relabel or reparent
/// can change the chain between this check and the guarded mutation's commit. A
/// caller whose refusal must bind locks the chain first (the D63 order, project lock
/// first); until then the refusal is advisory.
pub(crate) async fn refusal_in(
    tx: &Transaction<'_>,
    task_id: &str,
    caller_session_id: &str,
    machine_id: &str,
) -> Result<Option<ProtectionRefusal>, WriteError> {
    let mut policies: HashMap<String, Policy> = HashMap::new();
    let mut seen = HashSet::new();
    let mut node = Some(task_id.to_owned());
    while let Some(id) = node {
        if !seen.insert(id.clone()) {
            break;
        }
        let Some(row) = tx
            .query_opt(
                "SELECT project_id::text, seq_num, claimed_by_session_id::text, labels,
                        parent_task_id::text
                 FROM tasks WHERE id = $1::text::uuid",
                &[&id],
            )
            .await?
        else {
            return Err(WriteError::NotFound(id));
        };
        let project: String = column(&row, 0)?;
        if !policies.contains_key(&project) {
            let policy = load(tx, &project, machine_id).await?;
            policies.insert(project.clone(), policy);
        }
        let policy = &policies[&project];
        let reference =
            column::<Option<i32>>(&row, 1)?.map_or_else(|| id.clone(), |seq| format!("#{seq}"));
        let subject = if id == task_id {
            format!("task {reference}")
        } else {
            format!("ancestor task {reference}")
        };
        let owner: Option<String> = column(&row, 2)?;
        if let Some(owner) = owner.filter(|owner| !owner.is_empty())
            && policy.foreign_claims
            && owner != caller_session_id
        {
            return Ok(Some(ProtectionRefusal::ForeignClaim { subject, owner }));
        }
        let labels: Option<Value> = column(&row, 3)?;
        let mut protected: Vec<String> = labels
            .as_ref()
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|label| policy.labels.iter().any(|guarded| guarded == label))
            .map(str::to_owned)
            .collect();
        if !protected.is_empty() {
            protected.sort();
            protected.dedup();
            return Ok(Some(ProtectionRefusal::ProtectedLabels {
                subject,
                labels: protected,
            }));
        }
        if policy
            .subtree_roots
            .iter()
            .any(|root| *root == reference || *root == id)
        {
            return Ok(Some(ProtectionRefusal::SubtreeRoot { subject }));
        }
        node = column(&row, 4)?;
    }
    Ok(None)
}

/// One project's policy: the default for a checkout-free project, with no read;
/// otherwise its primary checkout's metadata for `machine_id`, read under the
/// shared guard within [`MAX_LOCK_WAIT`].
async fn load(tx: &Transaction<'_>, project: &str, machine_id: &str) -> Result<Policy, WriteError> {
    if CHECKOUT_FREE_PROJECT_IDS.contains(&project) {
        return Ok(Policy::default());
    }
    // `require_root` (src/gobby/storage/project_checkouts.py:363-376).
    let root: String = match tx
        .query_opt(
            "SELECT root_path FROM project_checkouts
             WHERE machine_id::text = $1 AND project_id::text = $2",
            &[&machine_id, &project],
        )
        .await?
    {
        Some(row) => column(&row, 0)?,
        None => {
            return Err(WriteError::PolicyUnavailable(
                "the project has no checkout on this machine".to_owned(),
            ));
        }
    };
    let root = PathBuf::from(root);
    let metadata =
        tokio::task::spawn_blocking(move || project_metadata::read(&root, MAX_LOCK_WAIT))
            .await
            .map_err(|_| unavailable("could not be read"))?
            .map_err(|refusal| {
                WriteError::PolicyUnavailable(format!("project metadata refused: {refusal:?}"))
            })?;
    Policy::from_metadata(metadata.as_ref())
}
