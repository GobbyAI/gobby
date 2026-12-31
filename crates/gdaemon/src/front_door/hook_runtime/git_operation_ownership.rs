//! The dormant hook owner for Git-operation reservations and completion evidence.

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gobby_core::postgres_pool::{FenceCapture, Pool};
use gobby_core::route_family::BoxFut;
use gobby_core::session_variables::{SessionVariableError, SessionVariableMutation, mutate_in};
use gobby_sessions::model::{SessionRow, TERMINAL_OWNER_STATUSES};
use gobby_sessions::store::{RowLock, SessionSelector, session_rows};
use gobby_workflows::engine::FactReads;
use gobby_workflows::engine::observers::task_bindings::{complete_archived, complete_denied};
use gobby_workflows::event::HookEvent;
use gobby_workflows::evidence::receipt::BackgroundReceipt;
use serde_json::{Map, Value, json};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::hook_edit_owners::edit_call_key;
use crate::hook_handlers::shell_receipts::{HOLD_REGISTRATION, dirty_digests};

#[cfg(test)]
mod hub_tests;
#[cfg(test)]
mod tests;

const OPERATIONS_VARIABLE: &str = "git_operation_ownership";
const BINDINGS_VARIABLE: &str = "task_tool_bindings";
const CALLS_VARIABLE: &str = "worktree_shell_calls";
const SNAPSHOTS_VARIABLE: &str = "claimed_shell_snapshots";
const ROLLBACK_TIMEOUT: Duration = Duration::from_secs(5);
/// The status limit of `worktree_shell_attribution.py:76`. It covers the file digests too.
const DIGESTS_TIMEOUT: Duration = Duration::from_secs(10);
/// The `before` of a claim whose starting state could not be read and that follows no
/// operation. It is never null, because finish, here and in Python, reads null as "no
/// operation had started" and credits the call with every later change.
const UNPROVEN_BEFORE: &str = "unavailable";

/// The stored session and machine established by hook admission.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GitOperationScope {
    pub session_id: Uuid,
    pub machine_id: Uuid,
}

#[derive(Debug, Eq, PartialEq)]
pub enum GitOperationError {
    Refused(String),
    Unavailable,
}

impl fmt::Display for GitOperationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(reason) => formatter.write_str(reason),
            Self::Unavailable => formatter.write_str("Git operation ownership is unavailable"),
        }
    }
}

impl std::error::Error for GitOperationError {}

/// Dirty paths are present even when their file digest is unavailable.
pub type DirtyHashes = BTreeMap<String, Option<String>>;

/// The host applies the change under the session variable lock and writes on success.
pub type OperationChange<'a> =
    Box<dyn FnOnce(&mut Map<String, Value>) -> Result<bool, GitOperationError> + Send + 'a>;

pub trait GitOperationHost: Send + Sync {
    fn read_entries(
        &self,
        scope: GitOperationScope,
    ) -> BoxFut<'_, Result<Map<String, Value>, GitOperationError>>;

    fn mutate_entries<'a>(
        &'a self,
        scope: GitOperationScope,
        change: OperationChange<'a>,
    ) -> BoxFut<'a, Result<(), GitOperationError>>;

    /// An owned mutation with its own deadline, independent of the hook delivery.
    fn rollback_entries(
        &self,
        scope: GitOperationScope,
        change: OperationChange<'static>,
    ) -> BoxFut<'static, Result<(), GitOperationError>>;

    /// Whether `root` is an active checkout of the stored session's project on its machine.
    /// An error is no answer, so the caller refuses; `false` means it skips the folder.
    fn registered<'a>(
        &'a self,
        scope: GitOperationScope,
        root: &'a str,
    ) -> BoxFut<'a, Result<bool, GitOperationError>>;

    fn operation_identity<'a>(
        &'a self,
        scope: GitOperationScope,
        root: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, GitOperationError>>;

    /// The changed paths of `root`, or `None` when they cannot be read. It reads this
    /// machine's files, so callers run `operation_identity` first, which refuses a session
    /// on another machine.
    fn worktree_digests<'a>(
        &'a self,
        scope: GitOperationScope,
        root: &'a str,
    ) -> BoxFut<'a, Result<Option<DirtyHashes>, GitOperationError>>;

    fn live_peer_owns<'a>(
        &'a self,
        scope: GitOperationScope,
        root: &'a str,
        identity: Option<&'a str>,
    ) -> BoxFut<'a, Result<bool, GitOperationError>>;
}

/// The hub and checkout reads for a single admitted hook delivery.
pub struct HubGitOperationHost<'a> {
    pool: Arc<Pool>,
    reads: &'a dyn FactReads,
    scope: GitOperationScope,
    deadline: Instant,
}

impl<'a> HubGitOperationHost<'a> {
    /// `reads` must be bound to the same admitted origin as `scope`.
    pub fn new(
        pool: Arc<Pool>,
        reads: &'a dyn FactReads,
        scope: GitOperationScope,
        deadline: Instant,
    ) -> Self {
        Self {
            pool,
            reads,
            scope,
            deadline,
        }
    }

    fn require_scope(&self, scope: GitOperationScope) -> Result<(), GitOperationError> {
        if self.scope != scope {
            return Err(GitOperationError::Unavailable);
        }
        Ok(())
    }
}

impl GitOperationHost for HubGitOperationHost<'_> {
    fn read_entries(
        &self,
        scope: GitOperationScope,
    ) -> BoxFut<'_, Result<Map<String, Value>, GitOperationError>> {
        Box::pin(async move {
            self.require_scope(scope)?;
            tokio::time::timeout_at(self.deadline.into(), async {
                let client = self
                    .pool
                    .get()
                    .await
                    .map_err(|_| GitOperationError::Unavailable)?;
                let row = client
                    .query_opt(
                        "SELECT v.variables -> $3::text FROM sessions AS s
                     LEFT JOIN session_variables AS v ON v.session_id = s.id
                     WHERE s.id = $1 AND s.machine_id = $2",
                        &[&scope.session_id, &scope.machine_id, &OPERATIONS_VARIABLE],
                    )
                    .await
                    .map_err(|_| GitOperationError::Unavailable)?
                    .ok_or(GitOperationError::Unavailable)?;
                let entries: Option<Value> =
                    row.try_get(0).map_err(|_| GitOperationError::Unavailable)?;
                Ok(match entries {
                    Some(Value::Object(entries)) => entries,
                    _ => Map::new(),
                })
            })
            .await
            .map_err(|_| GitOperationError::Unavailable)?
        })
    }

    fn mutate_entries<'a>(
        &'a self,
        scope: GitOperationScope,
        change: OperationChange<'a>,
    ) -> BoxFut<'a, Result<(), GitOperationError>> {
        Box::pin(async move {
            self.require_scope(scope)?;
            mutate_hub_entries(&self.pool, scope, self.deadline, change).await
        })
    }

    fn rollback_entries(
        &self,
        scope: GitOperationScope,
        change: OperationChange<'static>,
    ) -> BoxFut<'static, Result<(), GitOperationError>> {
        let admission = self.require_scope(scope);
        let pool = Arc::clone(&self.pool);
        Box::pin(async move {
            admission?;
            mutate_hub_entries(&pool, scope, Instant::now() + ROLLBACK_TIMEOUT, change).await
        })
    }

    fn registered<'a>(
        &'a self,
        scope: GitOperationScope,
        root: &'a str,
    ) -> BoxFut<'a, Result<bool, GitOperationError>> {
        Box::pin(async move {
            self.require_scope(scope)?;
            tokio::time::timeout_at(self.deadline.into(), async {
                let client = self
                    .pool
                    .get()
                    .await
                    .map_err(|_| GitOperationError::Unavailable)?;
                let project: Option<Uuid> = client
                    .query_opt(
                        "SELECT project_id FROM sessions WHERE id = $1 AND machine_id = $2",
                        &[&scope.session_id, &scope.machine_id],
                    )
                    .await
                    .map_err(|_| GitOperationError::Unavailable)?
                    .ok_or(GitOperationError::Unavailable)?
                    .try_get(0)
                    .map_err(|_| GitOperationError::Unavailable)?;
                let Some(project) = project else {
                    return Ok(false);
                };
                client
                    .query_one(HOLD_REGISTRATION, &[&scope.machine_id, &project, &root])
                    .await
                    .and_then(|row| row.try_get(0))
                    .map_err(|_| GitOperationError::Unavailable)
            })
            .await
            .map_err(|_| GitOperationError::Unavailable)?
        })
    }

    fn operation_identity<'a>(
        &'a self,
        scope: GitOperationScope,
        root: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, GitOperationError>> {
        Box::pin(async move {
            self.require_scope(scope)?;
            if !Path::new(root).is_absolute() {
                return Err(GitOperationError::Unavailable);
            }
            self.reads
                .operation_identity(root)
                .await
                .map_err(|_| GitOperationError::Unavailable)
        })
    }

    fn worktree_digests<'a>(
        &'a self,
        scope: GitOperationScope,
        root: &'a str,
    ) -> BoxFut<'a, Result<Option<DirtyHashes>, GitOperationError>> {
        Box::pin(async move {
            self.require_scope(scope)?;
            let timeout = self
                .deadline
                .saturating_duration_since(Instant::now())
                .min(DIGESTS_TIMEOUT);
            Ok(
                match tokio::time::timeout(timeout, dirty_digests(root.to_owned())).await {
                    Ok(Ok(digests)) => digests,
                    _ => None,
                },
            )
        })
    }

    fn live_peer_owns<'a>(
        &'a self,
        scope: GitOperationScope,
        root: &'a str,
        identity: Option<&'a str>,
    ) -> BoxFut<'a, Result<bool, GitOperationError>> {
        Box::pin(async move {
            self.require_scope(scope)?;
            tokio::time::timeout_at(self.deadline.into(), async {
                let client = self.pool.get().await.map_err(|_| GitOperationError::Unavailable)?;
                let row = client.query_one(
                    "SELECT EXISTS (
                         SELECT 1 FROM sessions AS s
                         JOIN session_variables AS v ON v.session_id = s.id
                         CROSS JOIN LATERAL (SELECT v.variables -> $4::text -> $5::text AS entry) AS op
                         WHERE s.machine_id = $1 AND s.id <> $2 AND s.status = ANY($3)
                           AND (op.entry -> 'pending' = 'true'::jsonb
                                OR op.entry -> 'identity' = to_jsonb($6::text))
                     )",
                    &[&scope.machine_id, &scope.session_id, &TERMINAL_OWNER_STATUSES.as_slice(),
                      &OPERATIONS_VARIABLE, &root, &identity],
                ).await.map_err(|_| GitOperationError::Unavailable)?;
                row.try_get(0).map_err(|_| GitOperationError::Unavailable)
            }).await.map_err(|_| GitOperationError::Unavailable)?
        })
    }
}

async fn mutate_hub_entries(
    pool: &Pool,
    scope: GitOperationScope,
    deadline: Instant,
    change: OperationChange<'_>,
) -> Result<(), GitOperationError> {
    mutate_hub_variables(
        pool,
        scope,
        deadline,
        &[OPERATIONS_VARIABLE],
        |_| true,
        |variables| {
            let mut entries = match variables.remove(OPERATIONS_VARIABLE) {
                Some(Value::Object(entries)) => entries,
                _ => Map::new(),
            };
            match change(&mut entries) {
                Ok(true) => {
                    variables.insert(OPERATIONS_VARIABLE.to_owned(), Value::Object(entries));
                    (Ok(()), true)
                }
                Ok(false) => (Ok(()), false),
                Err(error) => (Err(error), false),
            }
        },
    )
    .await
}

/// One locked write of the scope's session variables, and none when `change` reports no change.
async fn mutate_hub_variables(
    pool: &Pool,
    scope: GitOperationScope,
    deadline: Instant,
    keys: &[&str],
    owns_row: impl FnOnce(&SessionRow) -> bool + Send,
    change: impl FnOnce(&mut Map<String, Value>) -> (Result<(), GitOperationError>, bool) + Send,
) -> Result<(), GitOperationError> {
    let lock = SessionVariableMutation {
        session_id: scope.session_id,
    };
    tokio::time::timeout_at(
        deadline.into(),
        pool.transaction(Some(&lock), async move |tx| {
            let rows = session_rows(
                tx,
                SessionSelector::SessionIds(&[scope.session_id]),
                RowLock::ForUpdate,
            )
            .await?;
            if !rows
                .first()
                .is_some_and(|row| row.machine_id == scope.machine_id && owns_row(row))
            {
                return Ok::<_, SessionVariableError>(Err(GitOperationError::Unavailable));
            }
            mutate_in(tx, scope.session_id, keys, false, change).await
        }),
    )
    .await
    .map_err(|_| GitOperationError::Unavailable)?
    .map_err(|_| GitOperationError::Unavailable)?
}

/// Owns publication rollback until begin succeeds, including when the delivery is dropped.
struct BeginRollback<'a> {
    host: &'a dyn GitOperationHost,
    scope: GitOperationScope,
    published: Map<String, Value>,
    /// The request's write-fence capture: the rollback writes to the hub under the epoch the
    /// reservation was published under, however late `Drop` starts it.
    fence: Option<FenceCapture>,
}

impl BeginRollback<'_> {
    fn start(&mut self) -> Option<tokio::task::JoinHandle<Result<(), GitOperationError>>> {
        if self.published.is_empty() {
            return None;
        }
        let published = std::mem::take(&mut self.published);
        let cleanup = self.host.rollback_entries(
            self.scope,
            Box::new(move |entries| {
                Ok(cancel_entries(entries, |root, entry| {
                    published.get(root) == Some(entry)
                }))
            }),
        );
        let fence = self.fence.clone();
        Some(tokio::spawn(async move {
            let result = match fence {
                Some(fence) => fence.scope(cleanup).await,
                None => cleanup.await,
            };
            if result.is_err() {
                tracing::warn!("Could not roll back an incomplete Git operation reservation");
            }
            result
        }))
    }
}

impl Drop for BeginRollback<'_> {
    fn drop(&mut self) {
        // Dropping a Tokio JoinHandle detaches the bounded cleanup rather than aborting it.
        drop(self.start());
    }
}

/// Coordinates the admitted BeforeTool and AfterTool calls for one operation.
pub struct GitOperationOwnership<'a> {
    host: &'a dyn GitOperationHost,
}

impl<'a> GitOperationOwnership<'a> {
    pub fn new(host: &'a dyn GitOperationHost) -> Self {
        Self { host }
    }

    pub async fn begin_git_operation_call(
        &self,
        scope: GitOperationScope,
        execution_id: &str,
        roots: &[&str],
    ) -> Result<(), GitOperationError> {
        if roots.is_empty() {
            return Ok(());
        }
        let started_at = (OffsetDateTime::now_utc() - OffsetDateTime::UNIX_EPOCH).as_seconds_f64();
        let mut registered = Vec::with_capacity(roots.len());
        for &root in roots {
            if self.host.registered(scope, root).await? {
                registered.push(root);
            }
        }
        if registered.is_empty() {
            return Ok(());
        }
        let mut identities = Vec::with_capacity(registered.len());
        for root in registered {
            identities.push((root, self.host.operation_identity(scope, root).await?));
        }
        let mut snapshots = Vec::with_capacity(identities.len());
        for (root, identity) in identities {
            let hashes = self.host.worktree_digests(scope, root).await?;
            snapshots.push((root, identity, hashes));
        }
        let mut rollback = BeginRollback {
            host: self.host,
            scope,
            published: Map::new(),
            fence: FenceCapture::current().map(FenceCapture::apart),
        };
        self.host
            .mutate_entries(
                scope,
                Box::new(|entries| {
                    let mut changed = false;
                    for (root, identity, hashes) in &snapshots {
                        let previous = entries.get(*root).filter(|entry| entry.is_object());
                        if previous
                            .and_then(|entry| entry.get("call_id"))
                            .and_then(Value::as_str)
                            == Some(execution_id)
                        {
                            continue;
                        }
                        if previous.is_some_and(is_pending) {
                            return Err(GitOperationError::Refused(format!(
                                "A Git operation call is still running in {root}."
                            )));
                        }
                        let continuation = previous.filter(|entry| {
                            identity.as_deref().is_some_and(|identity| {
                                entry.get("identity").and_then(Value::as_str) == Some(identity)
                            })
                        });
                        let started_at = match continuation {
                            Some(entry) => entry
                                .get("started_at")
                                .filter(|value| value.is_number())
                                .cloned()
                                .ok_or(GitOperationError::Unavailable)?,
                            None => json!(started_at),
                        };
                        let before = match hashes {
                            Some(_) => identity.as_deref(),
                            None => Some(identity.as_deref().unwrap_or(UNPROVEN_BEFORE)),
                        };
                        let entry = json!({
                            "call_id": execution_id, "pending": true, "started_at": started_at,
                            "before": before,
                            "before_hashes": hashes.as_ref().unwrap_or(&DirtyHashes::new()),
                            "continuing": hashes.is_some() && continuation.is_some(),
                            "previous": continuation,
                        });
                        rollback.published.insert((*root).to_owned(), entry.clone());
                        entries.insert((*root).to_owned(), entry);
                        changed = true;
                    }
                    Ok(changed)
                }),
            )
            .await?;

        // Publish first so concurrent contenders cannot both miss each other.
        for (root, identity, _) in snapshots {
            match self
                .host
                .live_peer_owns(scope, root, identity.as_deref())
                .await
            {
                Ok(false) => {}
                result => {
                    // Past the hook's cutoff the refusal goes out and the rollback runs on.
                    if let Some(cleanup) = rollback.start()
                        && let Ok(done) = FenceCapture::cut(cleanup).await
                    {
                        done.map_err(|_| GitOperationError::Unavailable)??;
                    }
                    return match result {
                        Ok(_) => Err(GitOperationError::Refused(format!(
                            "Another live session owns the Git operation in {root}."
                        ))),
                        Err(error) => Err(error),
                    };
                }
            }
        }
        rollback.published.clear();
        Ok(())
    }

    pub async fn cancel_git_operation_call(
        &self,
        scope: GitOperationScope,
        execution_id: &str,
    ) -> Result<(), GitOperationError> {
        self.host
            .mutate_entries(scope, cancel_call(execution_id))
            .await
    }

    pub async fn defer_git_operation_call(
        &self,
        scope: GitOperationScope,
        execution_id: &str,
        receipt: &BackgroundReceipt,
        job_tree: Option<&Map<String, Value>>,
    ) -> Result<(), GitOperationError> {
        self.host
            .mutate_entries(
                scope,
                Box::new(|entries| {
                    let mut changed = false;
                    for entry in entries
                        .values_mut()
                        .filter(|entry| pending_call(entry, execution_id))
                    {
                        if let Some(entry) = entry.as_object_mut() {
                            entry.insert("output_path".into(), json!(receipt.output_path));
                            entry.insert("job_id".into(), json!(receipt.job_id));
                            entry.insert("job_tree".into(), json!(job_tree));
                            changed = true;
                        }
                    }
                    Ok(changed)
                }),
            )
            .await
    }

    pub async fn finish_git_operation_call(
        &self,
        scope: GitOperationScope,
        execution_id: &str,
    ) -> Result<(), GitOperationError> {
        for (root, entry) in self.host.read_entries(scope).await? {
            if !pending_call(&entry, execution_id) {
                continue;
            }
            // A folder that is no longer registered loses its claim, so it blocks no later call.
            let identity = if self.host.registered(scope, &root).await? {
                self.host.operation_identity(scope, &root).await?
            } else {
                None
            };
            let proven = entry.get("before").is_none_or(Value::is_null)
                || entry.get("continuing") == Some(&Value::Bool(true));
            let mut completed = None;
            if let Some(identity) = identity.filter(|_| proven)
                && let Some(mut hashes) = self.host.worktree_digests(scope, &root).await?
                && let Some(started_at) = entry.get("started_at").filter(|value| value.is_number())
            {
                retain_proven_hashes(&entry, &mut hashes);
                completed = Some(json!({
                    "call_id": execution_id, "started_at": started_at,
                    "identity": identity, "hashes": hashes,
                }));
            }
            self.host
                .mutate_entries(
                    scope,
                    Box::new(move |entries| {
                        if entries.get(&root) != Some(&entry) {
                            return Ok(false);
                        }
                        if let Some(completed) = completed {
                            entries.insert(root, completed);
                        } else {
                            entries.remove(&root);
                        }
                        Ok(true)
                    }),
                )
                .await?;
        }
        Ok(())
    }
}

fn is_pending(entry: &Value) -> bool {
    entry.get("pending") == Some(&Value::Bool(true))
}

fn pending_call(entry: &Value, execution_id: &str) -> bool {
    is_pending(entry) && entry.get("call_id").and_then(Value::as_str) == Some(execution_id)
}

/// Ends everything the session's variables hold open for one call the CLI denied: its Git
/// claim, its task binding and its shared-worktree entries. One write covers them all, so a
/// failure keeps them all. No peer is marked overlapped, because the call never ran.
pub async fn settle_hub_denied_call(
    pool: &Pool,
    scope: GitOperationScope,
    deadline: Instant,
    source: &str,
    call_id: &str,
) -> Result<(), GitOperationError> {
    let keys = [OPERATIONS_VARIABLE, BINDINGS_VARIABLE, CALLS_VARIABLE];
    mutate_hub_variables(
        pool,
        scope,
        deadline,
        &keys,
        |_| true,
        |variables| {
            let mut changed = variables
                .get_mut(OPERATIONS_VARIABLE)
                .and_then(Value::as_object_mut)
                .is_some_and(|entries| {
                    cancel_entries(entries, |_, entry| pending_call(entry, call_id))
                });
            changed |= complete_denied(variables, source, call_id);
            changed |= remove_worktree_calls(variables, call_id);
            (Ok(()), changed)
        },
    )
    .await
}

/// Ends the task binding, the Git claim and the claimed snapshot of a call whose final result
/// was archived. The match runs again inside this write, so a newer call that took the id since
/// `call_id` was read keeps everything.
pub async fn settle_hub_archived_call(
    pool: &Pool,
    scope: GitOperationScope,
    project: Uuid,
    deadline: Instant,
    event: &HookEvent,
    previously_matched: Option<&str>,
) -> Result<(), GitOperationError> {
    let keys = [OPERATIONS_VARIABLE, BINDINGS_VARIABLE, SNAPSHOTS_VARIABLE];
    mutate_hub_variables(
        pool,
        scope,
        deadline,
        &keys,
        |row| {
            row.project_id == project
                && (previously_matched.is_some()
                    || (row.source == event.source.as_str() && row.external_id == event.session_id))
        },
        |variables| {
            let Ok(Some(call_id)) = complete_archived(variables, event) else {
                return (Ok(()), false);
            };
            // Local settlement may already have released resources for one specific call.
            if previously_matched.is_some_and(|id| id != call_id) {
                return (Ok(()), false);
            }
            if let Some(entries) = variables
                .get_mut(OPERATIONS_VARIABLE)
                .and_then(Value::as_object_mut)
            {
                cancel_entries(entries, |_, entry| pending_call(entry, &call_id));
            }
            if let Some(snapshots) = variables
                .get_mut(SNAPSHOTS_VARIABLE)
                .and_then(Value::as_object_mut)
            {
                snapshots.remove(&call_id);
            }
            (Ok(()), true)
        },
    )
    .await
}

/// Removes the call's Bash entry, keyed by its id, and its edit entries, keyed by
/// [`edit_call_key`].
fn remove_worktree_calls(variables: &mut Map<String, Value>, call_id: &str) -> bool {
    let Some(calls) = variables
        .get_mut(CALLS_VARIABLE)
        .and_then(Value::as_object_mut)
    else {
        return false;
    };
    let held = calls.len();
    calls.retain(|key, call| {
        let edit = call
            .get("root")
            .and_then(Value::as_str)
            .is_some_and(|root| *key == edit_call_key(call_id, root));
        key != call_id && !edit
    });
    calls.len() != held
}

fn cancel_call(execution_id: &str) -> OperationChange<'_> {
    Box::new(move |entries| {
        Ok(cancel_entries(entries, |_, entry| {
            pending_call(entry, execution_id)
        }))
    })
}

fn cancel_entries(
    entries: &mut Map<String, Value>,
    mut matches: impl FnMut(&str, &Value) -> bool,
) -> bool {
    let mut changed = false;
    entries.retain(|root, entry| {
        if !matches(root, entry) {
            return true;
        }
        changed = true;
        if let Some(previous) = entry.get("previous").filter(|value| value.is_object()) {
            *entry = previous.clone();
            true
        } else {
            false
        }
    });
    changed
}

fn retain_proven_hashes(entry: &Value, hashes: &mut DirtyHashes) {
    let before = entry.get("before_hashes");
    let previous = entry.get("previous").and_then(|entry| entry.get("hashes"));
    hashes.retain(|path, digest| {
        let old = before.and_then(|before| before.get(path));
        let unchanged = old.is_some_and(|value| match digest {
            Some(digest) => value.as_str() == Some(digest.as_str()),
            None => value.is_null(),
        });
        !unchanged || previous.and_then(|previous| previous.get(path)) == old
    });
}
