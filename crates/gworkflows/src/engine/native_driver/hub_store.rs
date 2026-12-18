//! The hub store behind the native rule driver.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use gobby_core::hook_ledger::EpochScope;
use gobby_core::json::{CANONICAL, Json, dumps};
use gobby_core::postgres_pool::{Pool, PoolError, Transaction, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_core::session_variables::{SessionVariableError, SessionVariableMutation, mutate_in};
use gobby_tasks::detail::{ReadError, read_rule_task};
use gobby_tasks::git::{registered_overlay, require_root};
use serde_json::{Map, Value};
use uuid::Uuid;

use super::{
    BlockAuditRow, CheckoutRoots, ClaimMerge, CleanLedgerRelease, DriverError, DriverStore,
    ProjectRecord, ReleaseBounds, ReleaseError, base_merge_authority, project, release_bounds,
};
use crate::engine::observers::{
    MalformedLiveStarts, RELEASE_KEYS, TaskRow, normalize_task_checkout_root,
    release_session_dirty_files, skill_state,
};

/// The hub store: `session_variables` and enforcement rows in `workflow_audit_log`.
pub struct HubDriverStore<'p> {
    pool: &'p Pool,
    machine_id: Option<Uuid>,
    task_commit_presence_bound: bool,
}

impl<'p> HubDriverStore<'p> {
    pub fn new(pool: &'p Pool) -> Self {
        Self {
            pool,
            machine_id: None,
            task_commit_presence_bound: false,
        }
    }

    /// Bind the task-commit read for callers that explicitly enable it.
    pub fn with_task_commit_presence(mut self) -> Self {
        self.task_commit_presence_bound = true;
        self
    }

    /// Name the machine whose checkout roots the project read returns. Without one, no project
    /// is read.
    pub fn with_machine_id(mut self, machine_id: Uuid) -> Self {
        self.machine_id = Some(machine_id);
        self
    }

    /// task_claim_projection.py:29-113: rewrite the claim keys from the task rows the session
    /// owns in its own project. The locks go in one order: task rows, the session's variable
    /// lock, then the session row, which must still be the admitted `binding`. Task rows are
    /// never locked while the variable lock is held, so a claim stored in between ends the
    /// transaction and retries with its row.
    ///
    /// Writers that lock the session row first can deadlock with this one. PostgreSQL has rolled
    /// the loser back, so one lost deadlock per merge runs the whole transaction again, with the
    /// same binding and inside the caller's deadline.
    ///
    /// With `claims.deadline` the merge is bounded by that cutoff. There is no load before the
    /// first attempt; a stored claim it misses is locked by the next attempt. No attempt starts
    /// after the cutoff, and each runs in [`Pool::transaction_until`], so its checkout and the
    /// fence's wait end by the cutoff too. After the checkout the attempt measures the time
    /// left, refuses if none is left, and sets its lock and statement timeouts to it. Those
    /// apply to each statement, so a run of waits can pass the cutoff; the cutoff is checked
    /// again before the write, and nothing is written after it. A timeout is never retried. A
    /// caller that drops the merge leaves no connection in the pool that has not settled.
    async fn merge_claims(
        &self,
        session_id: Uuid,
        changes: &Map<String, Value>,
        claims: &ClaimMerge,
    ) -> Result<(), DriverError> {
        let Some(binding) = claims
            .binding
            .as_ref()
            .filter(|binding| binding.session_id == session_id)
        else {
            return Err(DriverError::SessionBindingRefused);
        };
        let session = session_id.to_string();
        let machine = binding.machine_id.to_string();
        let project = binding.project_id.to_string();
        let mut deadlocked = false;
        let mut keys: Vec<&str> = changes.keys().map(String::as_str).collect();
        keys.extend(["claimed_tasks", "task_claimed", "task_has_commits"]);
        keys.extend(SKILL_KEYS);
        let mut task_ids = claim_ids(changes);
        if claims.deadline.is_none() {
            task_ids.extend(claim_ids(&self.load(session_id).await?));
        }
        task_ids.extend(claims.observed_claim_task_id.clone());
        loop {
            if claims
                .deadline
                .is_some_and(|cutoff| time_left(cutoff).is_none())
            {
                return Err(DriverError::DeadlineExceeded);
            }
            let locked: Vec<&String> = task_ids.iter().collect();
            let body = async |txn: &Transaction<'_>| -> Result<_, MergeFailure> {
                if let Some(cutoff) = claims.deadline {
                    let bound = time_left(cutoff).ok_or(MergeFailure::Spent)?;
                    txn.execute(SET_RELEASE_BOUNDS, &[&bound, &bound]).await?;
                }
                let rows = txn
                    .query(LOCK_CLAIMS, &[&locked, &session, &project])
                    .await?;
                let mut covered = task_ids.clone();
                let mut owned = Map::new();
                // The owned rows, locked above, in `claimed_tasks` order for the skill
                // refresh (:96).
                let mut tasks = Vec::new();
                for row in rows {
                    let id: String = row.get(0);
                    covered.insert(id.clone());
                    if row.get(2) {
                        // :60: Python reads a zero seq_num as absent.
                        let label = match row.get::<_, Option<i32>>(1) {
                            Some(seq) if seq != 0 => format!("#{seq}"),
                            _ => id[..8].to_owned(),
                        };
                        tasks.push(TaskRow {
                            id: id.clone(),
                            labels: row.get(3),
                            additional_skills: row.get(4),
                            validation_criteria: row.get(5),
                            category: row.get(6),
                            ..TaskRow::default()
                        });
                        owned.insert(id, Value::String(label));
                    }
                }
                txn.acquire_lock(&SessionVariableMutation { session_id })
                    .await?;
                let admitted = txn
                    .query_opt(
                        LOCK_SESSION,
                        &[
                            &session,
                            &machine,
                            &project,
                            &binding.source,
                            &binding.external_id,
                        ],
                    )
                    .await?;
                if admitted.is_none() {
                    return Err(MergeFailure::Refused);
                }
                mutate_in(txn, session_id, &keys, false, |variables| {
                    let current = claim_ids(variables);
                    if !current.is_subset(&covered) {
                        return (Ok(Some(current)), false);
                    }
                    if claims.keep_matching
                        && changes.is_empty()
                        && cache_matches(variables, &owned)
                    {
                        return (Ok(None), false);
                    }
                    // Every lock is held now; after the cutoff nothing is written.
                    if claims
                        .deadline
                        .is_some_and(|cutoff| Instant::now() >= cutoff)
                    {
                        return (Err(MergeFailure::Spent), false);
                    }
                    // :77-83: with no claim state, a predecessor's selection that is still
                    // owned replaces the stored one.
                    let inherited = claims.inherited_active_task_id.as_deref().filter(|id| {
                        current.is_empty()
                            && !variables.contains_key("task_selection_history")
                            && owned.contains_key(*id)
                    });
                    // :89-93: the selection survives the changes while it is still owned;
                    // with no claim state, a sole claim is the active one.
                    let mut active = inherited
                        .or_else(|| variables.get("active_task_id").and_then(Value::as_str))
                        .filter(|id| owned.contains_key(*id))
                        .map(str::to_owned);
                    if active.is_none() && owned.len() == 1 && current.is_empty() {
                        active = owned.keys().next().cloned();
                    }
                    variables.extend(changes.iter().map(|(k, v)| (k.clone(), v.clone())));
                    variables.insert("active_task_id".to_owned(), active.into());
                    variables.insert("task_claimed".to_owned(), (!owned.is_empty()).into());
                    if owned.is_empty() {
                        variables.insert("task_has_commits".to_owned(), false.into());
                    }
                    variables.insert("claimed_tasks".to_owned(), Value::Object(owned));
                    let refreshed = skill_state(&tasks, claims.tdd_skill.as_deref(), variables);
                    variables.extend(refreshed);
                    (Ok(None), true)
                })
                .await?
            };
            let attempt = match claims.deadline {
                None => self.pool.transaction(None, body).await,
                Some(cutoff) => {
                    let cutoff = tokio::time::Instant::from_std(cutoff);
                    self.pool.transaction_until(cutoff, None, body).await
                }
            };
            match attempt {
                Ok(Some(current)) => task_ids.extend(current),
                Ok(None) => return Ok(()),
                Err(MergeFailure::Refused) => return Err(DriverError::SessionBindingRefused),
                Err(MergeFailure::Spent) => return Err(DriverError::DeadlineExceeded),
                Err(MergeFailure::Store(error)) if !deadlocked && lost_deadlock(&error) => {
                    deadlocked = true;
                }
                Err(MergeFailure::Store(error)) => return Err(merge_error(error)),
            }
        }
    }
}

impl HubDriverStore<'_> {
    /// session_edit_ledger.py:163-221 for one owner. The root is normalized here, off the async
    /// thread and before the transaction (task_claim_state.py:148-155). `bounds` are set local
    /// to the transaction before `mutate_in` waits for the session variable lock.
    async fn release_owner(
        &self,
        release: &CleanLedgerRelease,
        bounds: ReleaseBounds,
    ) -> Result<(), ReleaseError> {
        let owner = &release.owner_session_id;
        let Ok(session_id) = Uuid::parse_str(owner) else {
            warn_release(owner, "not a session id");
            return Ok(());
        };
        let raw = release.checkout_root.clone();
        let Ok(root) =
            tokio::task::spawn_blocking(move || normalize_task_checkout_root(&raw)).await
        else {
            warn_release(owner, "checkout root unavailable");
            return Ok(());
        };
        let lock_timeout = format!("{}ms", bounds.lock_ms);
        let statement_timeout = format!("{}ms", bounds.statement_ms);
        let outcome = self
            .pool
            .transaction(None, async |txn| -> Result<_, SessionVariableError> {
                txn.execute(SET_RELEASE_BOUNDS, &[&lock_timeout, &statement_timeout])
                    .await?;
                mutate_in(txn, session_id, &RELEASE_KEYS, true, |variables| {
                    match release_session_dirty_files(variables, &release.paths, root.as_deref()) {
                        Ok((_, write)) => (Ok(()), write),
                        Err(malformed) => (Err(malformed), false),
                    }
                })
                .await
            })
            .await;
        match outcome {
            Ok(Ok(())) => Ok(()),
            Ok(Err(MalformedLiveStarts)) => {
                warn_release(owner, "malformed task_live_edit_starts");
                Ok(())
            }
            Err(error) => {
                let error = release_error(&error);
                warn_release(
                    owner,
                    match error {
                        ReleaseError::TimedOut => "timed out",
                        ReleaseError::Database => "database",
                    },
                );
                Err(error)
            }
        }
    }
}

/// commit_guard.py:750-754, with the error class in place of the traceback.
fn warn_release(owner: &str, class: &str) {
    tracing::warn!("Could not release stale clean ledger entries for session {owner:?}: {class}");
}

/// commit_guard.py:749: a pool acquire timeout, a lock wait past its bound (SQLSTATE 55P03) or
/// a canceled statement (SQLSTATE 57014) is a timeout; any other store error is a database
/// failure.
fn release_error(error: &SessionVariableError) -> ReleaseError {
    match error {
        SessionVariableError::Transaction(TransactionError::Pool(PoolError::AcquireTimeout)) => {
            ReleaseError::TimedOut
        }
        SessionVariableError::Transaction(TransactionError::Server(error))
            if matches!(
                error.code().map(|code| code.code()),
                Some("55P03" | "57014")
            ) =>
        {
            ReleaseError::TimedOut
        }
        _ => ReleaseError::Database,
    }
}

/// task_claim_projection.py:16-26 `_claim_ids`: a malformed id is not a claim.
fn claim_ids(variables: &Map<String, Value>) -> BTreeSet<String> {
    variables
        .get("claimed_tasks")
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(Map::keys)
        .filter_map(|id| Uuid::parse_str(id).ok())
        .map(|id| id.to_string())
        .collect()
}

/// hooks.py:62, :385-386, :864-865: a canceled statement (SQLSTATE 57014, psycopg
/// `QueryCanceled`) is a database timeout, which re-raises.
pub(super) fn statement_error(sqlstate: Option<&str>) -> DriverError {
    match sqlstate {
        Some("57014") => DriverError::DeadlineExceeded,
        _ => DriverError::SeamUnavailable,
    }
}

/// A claim merge that rolled back.
enum MergeFailure {
    /// The stored session row is not the admitted binding's.
    Refused,
    /// The merge's cutoff passed before the write.
    Spent,
    Store(SessionVariableError),
}

/// The time left until `cutoff` as a server timeout: at least 1 ms, since 0 turns the timeout
/// off. None when the cutoff has passed.
fn time_left(cutoff: Instant) -> Option<String> {
    let left = cutoff.saturating_duration_since(Instant::now());
    (!left.is_zero()).then(|| format!("{}ms", left.as_millis().max(1)))
}

impl From<SessionVariableError> for MergeFailure {
    fn from(error: SessionVariableError) -> Self {
        Self::Store(error)
    }
}

impl From<TransactionError> for MergeFailure {
    fn from(error: TransactionError) -> Self {
        Self::Store(error.into())
    }
}

/// SQLSTATE 40P01 from a statement or a refused COMMIT: PostgreSQL rolled the transaction back.
/// An unobserved COMMIT is another variant, so it never counts.
fn lost_deadlock(error: &SessionVariableError) -> bool {
    matches!(
        error,
        SessionVariableError::Transaction(TransactionError::Server(error))
            if error.code().is_some_and(|code| code.code() == "40P01")
    )
}

/// Whether the stored claim cache already names exactly the `owned` claims, so a merge that
/// sets `keep_matching` and has no changes of its own writes nothing. Other merges still
/// rewrite the derived keys. An absent or null cache names none.
fn cache_matches(variables: &Map<String, Value>, owned: &Map<String, Value>) -> bool {
    let claimed = match variables.get("claimed_tasks") {
        None | Some(Value::Null) => owned.is_empty(),
        Some(Value::Object(claimed)) => claimed == owned,
        Some(_) => false,
    };
    let flag = variables.get("task_claimed") == Some(&Value::Bool(true));
    claimed && flag != owned.is_empty()
}

/// Only a bounded merge sets a lock timeout or a deadline, so a lock timeout (55P03) or a
/// deadline spent before the body is that merge's cutoff.
fn merge_error(error: SessionVariableError) -> DriverError {
    match error {
        SessionVariableError::Transaction(TransactionError::Server(error)) => {
            match error.code().map(|code| code.code()) {
                Some("55P03") => DriverError::DeadlineExceeded,
                code => statement_error(code),
            }
        }
        SessionVariableError::Transaction(TransactionError::DeadlinePassed) => {
            DriverError::DeadlineExceeded
        }
        _ => DriverError::SeamUnavailable,
    }
}

/// `SET LOCAL lock_timeout` and `SET LOCAL statement_timeout`, with the values bound.
const SET_RELEASE_BOUNDS: &str = "SELECT set_config('lock_timeout', $1, true), \
     set_config('statement_timeout', $2, true)";
const LOAD_VARIABLES: &str =
    "SELECT variables::text FROM session_variables WHERE session_id = $1::text::uuid";
/// The keys the claimed-task extra-skill refresh writes (task_claim_projection.py:107-110).
const SKILL_KEYS: [&str; 4] = [
    "claimed_task_extra_skills",
    "unresolvable_claimed_task_extra_skills",
    "claimed_task_requires_tdd",
    "claimed_task_is_source_work",
];
/// task_claim_projection.py:53-55. `tasks.id` sorts by uuid; a bare `id` would name the text
/// output column. The skill columns feed the refresh (:96) from the locked rows. A task of a
/// project other than the session's is locked but never owned (stricter than Python).
const LOCK_CLAIMS: &str = "SELECT id::text, seq_num, \
     claimed_by_session_id IS NOT DISTINCT FROM $2::text::uuid AND closed_at IS NULL \
     AND project_id = $3::text::uuid, \
     labels, additional_skills, validation_criteria, category \
     FROM tasks WHERE id = ANY($1::text[]::uuid[]) OR claimed_by_session_id = $2::text::uuid \
     ORDER BY tasks.id FOR UPDATE";
/// The session row, only while it is still the one the delivery was admitted for.
const LOCK_SESSION: &str = "SELECT 1 FROM sessions WHERE id = $1::text::uuid \
     AND machine_id = $2::text::uuid AND project_id = $3::text::uuid AND source = $4 \
     AND external_id = $5 FOR SHARE";
const INSERT_BLOCK: &str = "INSERT INTO workflow_audit_log (session_id, step, event_type, rule_id, \
     result, tool_name, condition, reason) \
     VALUES ($1::text::uuid, $2, 'rule_eval', $3, 'block', $4, $5, $6)";
const INSERT_SUPPRESSION: &str = "INSERT INTO workflow_audit_log (session_id, step, event_type, rule_id, \
     result, tool_name, condition, reason) \
     VALUES ($1::text::uuid, $2, 'rule_eval', $3, 'allow', $4, '-', $5)";

impl DriverStore for HubDriverStore<'_> {
    fn base_merge_checkout<'a>(
        &'a self,
        session_id: Uuid,
        project_id: Uuid,
        checkout_root: &'a Path,
        origin: EpochScope,
    ) -> BoxFut<'a, Option<std::path::PathBuf>> {
        Box::pin(base_merge_authority::main_checkout(
            self.pool,
            self.machine_id,
            session_id,
            project_id,
            checkout_root,
            origin,
        ))
    }

    /// project_checkouts.py:363-423 on the admitted machine: this hub's own for a local
    /// delivery, the node's for a remote one. A missing or sentinel row answers no primary.
    fn checkout_roots<'a>(
        &'a self,
        origin: EpochScope,
        project_id: Uuid,
        overlay: Option<&'a str>,
    ) -> BoxFut<'a, Result<CheckoutRoots, DriverError>> {
        Box::pin(async move {
            let machine = match origin {
                EpochScope::Local => self.machine_id,
                EpochScope::Remote(machine) => Some(machine),
            };
            let Some(machine) = machine.map(|id| id.to_string()) else {
                return Ok(CheckoutRoots::default());
            };
            let project = project_id.to_string();
            let client = self
                .pool
                .get()
                .await
                .map_err(|_| DriverError::SeamUnavailable)?;
            let primary = require_root(&client, &project, &machine)
                .await
                .map_err(|error| statement_error(error.code().map(|code| code.code())))?
                .ok();
            let overlay = match overlay {
                Some(path) => registered_overlay(&client, &machine, &project, path)
                    .await
                    .map_err(|error| statement_error(error.code().map(|code| code.code())))?,
                None => None,
            };
            Ok(CheckoutRoots { primary, overlay })
        })
    }

    fn project(&self, project_id: Uuid) -> BoxFut<'_, Result<Option<ProjectRecord>, DriverError>> {
        Box::pin(project::read(self.pool, self.machine_id, project_id))
    }

    fn target_task_commit_presence(
        &self,
        project_id: Uuid,
        task_id: Uuid,
    ) -> BoxFut<'_, Result<Option<bool>, DriverError>> {
        Box::pin(async move {
            if !self.task_commit_presence_bound {
                return Ok(None);
            }
            let client = self
                .pool
                .get()
                .await
                .map_err(|_| DriverError::SeamUnavailable)?;
            let task = read_rule_task(&client, &task_id.to_string(), Some(project_id))
                .await
                .map_err(|error| match error {
                    ReadError::Database(error) => {
                        statement_error(error.code().map(|code| code.code()))
                    }
                    _ => DriverError::SeamUnavailable,
                })?;
            Ok(task.map(|task| task.has_linked_commits))
        })
    }

    /// commit_guard.py:731-754: one transaction per owner, in order. A failed owner is warned
    /// about as Python warns (:750-754) and the rest are still tried; the first store error is
    /// answered after the last. An owner that is no session id, or whose live starts Python
    /// would raise on, is warned about and left as stored with no store error.
    fn release_clean_ledger<'a>(
        &'a self,
        releases: &'a [CleanLedgerRelease],
        bounds: ReleaseBounds,
        deadline: Instant,
    ) -> BoxFut<'a, Result<(), ReleaseError>> {
        Box::pin(async move {
            let mut first = None;
            for release in releases {
                // An owner reached with less than a millisecond left opens no transaction.
                let outcome = match release_bounds::clamp(bounds, deadline, Instant::now()) {
                    Some(bounds) => self.release_owner(release, bounds).await,
                    None => Err(ReleaseError::TimedOut),
                };
                if let Err(error) = outcome {
                    first.get_or_insert(error);
                }
            }
            first.map_or(Ok(()), Err)
        })
    }

    fn load(&self, session_id: Uuid) -> BoxFut<'_, Result<Map<String, Value>, DriverError>> {
        Box::pin(async move {
            let client = self
                .pool
                .get()
                .await
                .map_err(|_| DriverError::SeamUnavailable)?;
            let row = client
                .query_opt(LOAD_VARIABLES, &[&session_id.to_string()])
                .await
                .map_err(|error| statement_error(error.code().map(|code| code.code())))?;
            let Some(row) = row else {
                return Ok(Map::new());
            };
            match serde_json::from_str(&row.get::<_, String>(0)) {
                Ok(Value::Object(variables)) => Ok(variables),
                Ok(_) => Ok(Map::new()),
                Err(_) => Err(DriverError::SeamUnavailable),
            }
        })
    }

    /// state_manager.py:563-574 `merge_variables`: a merge that reconciles or carries an observed
    /// claim projects the owned claims; any other is the scoped update under the session's lock.
    fn merge<'a>(
        &'a self,
        session_id: Uuid,
        changes: &'a Map<String, Value>,
        claims: &'a ClaimMerge,
    ) -> BoxFut<'a, Result<(), DriverError>> {
        Box::pin(async move {
            if claims.reconcile || claims.observed_claim_task_id.is_some() {
                return self.merge_claims(session_id, changes, claims).await;
            }
            let keys: Vec<&str> = changes.keys().map(String::as_str).collect();
            let lock = SessionVariableMutation { session_id };
            self.pool
                .transaction(Some(&lock), async |txn| {
                    mutate_in(txn, session_id, &keys, false, |variables| {
                        variables.extend(changes.iter().map(|(k, v)| (k.clone(), v.clone())));
                        ((), true)
                    })
                    .await
                })
                .await
                .map_err(merge_error)
        })
    }

    fn audit_suppression<'a>(
        &'a self,
        session_id: Uuid,
        step: &'a str,
        tool_name: &'a str,
        rule_name: &'a str,
        reason: &'a str,
    ) -> BoxFut<'a, ()> {
        Box::pin(async move {
            let written = match self.pool.get().await {
                Ok(client) => client
                    .execute(
                        INSERT_SUPPRESSION,
                        &[
                            &session_id.to_string(),
                            &step,
                            &rule_name,
                            &tool_name,
                            &reason,
                        ],
                    )
                    .await
                    .map(drop)
                    .map_err(|error| error.to_string()),
                Err(error) => Err(error.to_string()),
            };
            if let Err(error) = written {
                tracing::warn!("Workflow suppression audit failed: {error}");
            }
        })
    }

    fn audit<'a>(
        &'a self,
        session_id: Uuid,
        step: &'a str,
        tool_name: &'a str,
        rows: &'a [BlockAuditRow<'a>],
    ) -> BoxFut<'a, ()> {
        Box::pin(async move {
            let id = session_id.to_string();
            for row in rows {
                let condition = match row.condition {
                    None => "-".to_owned(),
                    Some(value) => match dumps(&Json::from(value), CANONICAL) {
                        Ok(encoded) => encoded,
                        Err(error) => {
                            tracing::warn!("Workflow audit condition encoding failed: {error:?}");
                            continue;
                        }
                    },
                };
                let written = match self.pool.get().await {
                    Ok(client) => client
                        .execute(
                            INSERT_BLOCK,
                            &[
                                &id,
                                &step,
                                &row.rule_name,
                                &tool_name,
                                &condition,
                                &row.reason,
                            ],
                        )
                        .await
                        .map(drop)
                        .map_err(|error| error.to_string()),
                    Err(error) => Err(error.to_string()),
                };
                if let Err(error) = written {
                    // block_audit.py:62-63.
                    tracing::warn!("Workflow block audit failed: {error}");
                }
            }
        })
    }
}

/// [`HubDriverStore`] over a shared pool, for a driver that outlives any borrow of it. Every
/// [`DriverStore`] method, trait defaults included, answers through the hub store that names
/// the machine `machine_id`.
pub struct OwnedHubDriverStore {
    pool: Arc<Pool>,
    machine_id: Uuid,
    task_commit_presence_bound: bool,
}

impl OwnedHubDriverStore {
    pub fn new(pool: Arc<Pool>, machine_id: Uuid) -> Self {
        Self {
            pool,
            machine_id,
            task_commit_presence_bound: false,
        }
    }

    /// Enable the admitted project's target task commit read.
    pub fn with_task_commit_presence(mut self) -> Self {
        self.task_commit_presence_bound = true;
        self
    }

    fn store(&self) -> HubDriverStore<'_> {
        let store = HubDriverStore::new(&self.pool).with_machine_id(self.machine_id);
        if self.task_commit_presence_bound {
            store.with_task_commit_presence()
        } else {
            store
        }
    }
}

impl DriverStore for OwnedHubDriverStore {
    fn base_merge_checkout<'a>(
        &'a self,
        session_id: Uuid,
        project_id: Uuid,
        checkout_root: &'a Path,
        origin: EpochScope,
    ) -> BoxFut<'a, Option<std::path::PathBuf>> {
        Box::pin(async move {
            self.store()
                .base_merge_checkout(session_id, project_id, checkout_root, origin)
                .await
        })
    }

    fn checkout_roots<'a>(
        &'a self,
        origin: EpochScope,
        project_id: Uuid,
        overlay: Option<&'a str>,
    ) -> BoxFut<'a, Result<CheckoutRoots, DriverError>> {
        Box::pin(async move {
            self.store()
                .checkout_roots(origin, project_id, overlay)
                .await
        })
    }

    fn project(&self, project_id: Uuid) -> BoxFut<'_, Result<Option<ProjectRecord>, DriverError>> {
        Box::pin(async move { self.store().project(project_id).await })
    }

    fn target_task_commit_presence(
        &self,
        project_id: Uuid,
        task_id: Uuid,
    ) -> BoxFut<'_, Result<Option<bool>, DriverError>> {
        Box::pin(async move {
            self.store()
                .target_task_commit_presence(project_id, task_id)
                .await
        })
    }

    fn release_clean_ledger<'a>(
        &'a self,
        releases: &'a [CleanLedgerRelease],
        bounds: ReleaseBounds,
        deadline: Instant,
    ) -> BoxFut<'a, Result<(), ReleaseError>> {
        Box::pin(async move {
            self.store()
                .release_clean_ledger(releases, bounds, deadline)
                .await
        })
    }

    fn load(&self, session_id: Uuid) -> BoxFut<'_, Result<Map<String, Value>, DriverError>> {
        Box::pin(async move { self.store().load(session_id).await })
    }

    fn merge<'a>(
        &'a self,
        session_id: Uuid,
        changes: &'a Map<String, Value>,
        claims: &'a ClaimMerge,
    ) -> BoxFut<'a, Result<(), DriverError>> {
        Box::pin(async move { self.store().merge(session_id, changes, claims).await })
    }

    fn audit_suppression<'a>(
        &'a self,
        session_id: Uuid,
        step: &'a str,
        tool_name: &'a str,
        rule_name: &'a str,
        reason: &'a str,
    ) -> BoxFut<'a, ()> {
        Box::pin(async move {
            self.store()
                .audit_suppression(session_id, step, tool_name, rule_name, reason)
                .await
        })
    }

    fn audit<'a>(
        &'a self,
        session_id: Uuid,
        step: &'a str,
        tool_name: &'a str,
        rows: &'a [BlockAuditRow<'a>],
    ) -> BoxFut<'a, ()> {
        Box::pin(async move { self.store().audit(session_id, step, tool_name, rows).await })
    }
}
