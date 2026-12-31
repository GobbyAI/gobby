//! Dormant owners for admitted hook edits.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, ensure};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_core::session_variables::{SessionVariableMutation, SessionVariableTransfer, mutate_in};
use gobby_sessions::hook_rows::HookMutationScope;
use gobby_sessions::variables::full_layered_variables;
use gobby_workflows::engine::FactReads;
use gobby_workflows::engine::observers::Read;
use gobby_workflows::event::HookEvent;
use gobby_workflows::normalize::is_shell_tool;
use gobby_workflows::seams::{CheckoutReads, LocalCheckout, NodeCheckoutBackend};
use serde_json::{Map, Value, json};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::hook_fact_reads::HookFactReads;
use crate::hook_handlers::shell_receipts::{CheckoutRetry, CheckoutTries, lock_checkout, overlaps};
use claim::{CLAIM_BUDGET, ClaimLimit, claim_is_current, hold_claim_with_limit};
use diagnostic::{CreditReason, CreditRejection};
use ledger::{CALLS, EDIT_KEYS};

pub(crate) use claim::{ClaimSpent, structured_claim_wait};
pub(crate) use ledger::{checkout_task, edit_call_key};

mod claim;
mod diagnostic;
mod history;
mod ledger;
#[cfg(test)]
pub(crate) mod pause;

#[cfg(test)]
pub(crate) mod claim_retry_probe {
    #[cfg(unix)]
    use std::future::Future;
    use std::{
        cell::Cell,
        time::{Duration, Instant},
    };

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum Progress {
        #[cfg(unix)]
        Entry,
        Selected,
        LastWindow,
    }

    struct Probe {
        cutoff: Instant,
        progress: Cell<Progress>,
    }

    tokio::task_local! {
        static PROBE: Probe;
    }

    #[cfg(unix)]
    pub(crate) async fn observe<T>(
        cutoff: Instant,
        work: impl Future<Output = T>,
    ) -> (T, Progress) {
        let probe = Probe {
            cutoff,
            progress: Cell::new(Progress::Entry),
        };
        PROBE
            .scope(probe, async {
                let outcome = work.await;
                (outcome, PROBE.with(|probe| probe.progress.get()))
            })
            .await
    }

    pub(super) fn now() -> Instant {
        PROBE
            .try_with(|probe| {
                let remaining = match probe.progress.get() {
                    #[cfg(unix)]
                    Progress::Entry => Duration::from_millis(238),
                    Progress::Selected | Progress::LastWindow => Duration::from_millis(1),
                };
                probe.cutoff - remaining
            })
            .unwrap_or_else(|_| Instant::now())
    }

    pub(super) fn selected() {
        let _ = PROBE.try_with(|probe| probe.progress.set(Progress::Selected));
    }

    pub(super) fn last_window() {
        let _ = PROBE.try_with(|probe| {
            if probe.progress.get() == Progress::Selected {
                probe.progress.set(Progress::LastWindow);
            }
        });
    }
}

const SEQUENCER_REFUSAL: &str = "Sequencer recovery outside the seat's own checkout is blocked.";
const GIT_BUDGET: Duration = Duration::from_secs(3);

/// The identity and checkout epoch fixed by ingress admission.
#[derive(Clone, Copy)]
pub struct HookEditScope {
    pub session: Uuid,
    pub project: Uuid,
    pub machine: Uuid,
    pub epoch: EpochScope,
    pub deadline: Instant,
}

#[derive(Debug)]
pub enum EditReservationError {
    Refused(String),
    Host(anyhow::Error),
}

impl fmt::Display for EditReservationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(reason) => formatter.write_str(reason),
            Self::Host(error) => fmt::Display::fmt(error, formatter),
        }
    }
}

impl std::error::Error for EditReservationError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Refused(_) => None,
            Self::Host(error) => Some(error.as_ref()),
        }
    }
}

impl From<anyhow::Error> for EditReservationError {
    fn from(error: anyhow::Error) -> Self {
        Self::Host(error)
    }
}

pub type IndexNotification<'a> = &'a (dyn Fn(Uuid, &str, &str) + Sync);

/// Owner API for a future hook composer.
pub struct HookEditOwner<'a, B> {
    pool: Arc<Pool>,
    open_node: Arc<dyn Fn() -> B + Send + Sync>,
    notify_index: Option<IndexNotification<'a>>,
    structured_cutoff: Option<Instant>,
    structured_claim_wait: Duration,
}

struct EditSnapshot {
    started: Option<f64>,
    task: Option<String>,
    digests: Map<String, Value>,
}

pub(crate) use ledger::is_named_edit;

impl<'a, B: NodeCheckoutBackend + Send + 'static> HookEditOwner<'a, B> {
    pub fn new(
        pool: Arc<Pool>,
        open_node: impl Fn() -> B + Send + Sync + 'static,
        notify_index: Option<IndexNotification<'a>>,
    ) -> Self {
        Self {
            pool,
            open_node: Arc::new(open_node),
            notify_index,
            structured_cutoff: None,
            structured_claim_wait: CLAIM_BUDGET,
        }
    }

    pub(crate) fn with_structured_limits(mut self, cutoff: Instant, claim_wait: Duration) -> Self {
        self.structured_cutoff = Some(cutoff);
        self.structured_claim_wait = claim_wait;
        self
    }

    pub async fn reserve_edit_path(
        &self,
        scope: HookEditScope,
        event: &HookEvent,
    ) -> Result<(), EditReservationError> {
        let workspace = self
            .pool
            .read_snapshot(async |tx| admitted_workspace(tx, scope, event, false).await)
            .await?;
        let reads = self.reads(scope);
        if let Some(sequencer) = event
            .data
            .get("canonical_git_sequencer_scope_paths")
            .and_then(Value::as_array)
        {
            let edits = ledger::canonical_paths(event);
            let cwd = event
                .cwd
                .as_deref()
                .filter(|cwd| Path::new(cwd).is_absolute());
            let own = workspace.as_deref().or(cwd).ok_or_else(sequencer_refusal)?;
            let own_root = match reads.checkout_root(own).await {
                Read::Available(root) => root,
                Read::Missing => own.to_owned(),
                _ => return Err(sequencer_refusal()),
            };
            for path in sequencer {
                if edits.is_some_and(|edits| edits.contains(path)) {
                    continue;
                }
                let raw = path.as_str().ok_or_else(sequencer_refusal)?;
                let Some((root, _)) = resolve_target(&reads, scope, raw, cwd).await else {
                    return Err(sequencer_refusal());
                };
                if root != own_root {
                    return Err(sequencer_refusal());
                }
            }
        }
        let canonical = ledger::canonical_edit(event);
        let tool = ledger::tool_name(event);
        if !ledger::is_named_edit(tool) && !canonical {
            return Ok(());
        }
        let id = ledger::execution_id(event).filter(|_| !tool.eq_ignore_ascii_case("Bash"));
        let (paths, _) = self.targets(&reads, scope, event, true).await;
        let legacy_targets =
            if id.is_some() && !canonical && ledger::canonical_paths(event).is_some() {
                Some(self.targets(&reads, scope, event, false).await.0)
            } else {
                None
            };
        let reservation_targets = legacy_targets.as_ref().unwrap_or(&paths);
        if paths.is_empty() && reservation_targets.is_empty() {
            return Ok(());
        }
        let now = ledger::epoch(OffsetDateTime::now_utc());
        let tries = CheckoutTries::new(&self.pool, Some(scope.deadline));
        let refusal = loop {
            let tried = tries.run(async |tx| {
                let roots = match id {
                    Some(_) => registered_roots(tx, scope, reservation_targets).await?,
                    None => BTreeSet::new(),
                };
                let peers = lock_calls(tx, scope, &roots, now).await?;
                admitted_workspace(tx, scope, event, true).await?;
                let variables = full_layered_variables(tx, scope.session).await?;
                let event_time = ledger::epoch(event.timestamp);
                for (root, files) in &paths {
                    let task = ledger::checkout_task(&variables, root, event_time);
                    if let Some(conflict) = ledger::conflicts(&variables, task, root, files) {
                        return Ok(Some((root, conflict)));
                    }
                }
                let Some(id) = id else { return Ok(None) };
                if !roots.is_empty() {
                    let overlaps = mark_other_calls(tx, &peers, &roots, now).await?;
                    mutate_in(tx, scope.session, &[CALLS], false, |variables| {
                        ledger::register_calls(variables, id, &roots, &overlaps, now);
                        ((), true)
                    })
                    .await?;
                }
                Ok(None)
            });
            if let Some(refusal) = tried.await? {
                break refusal;
            }
        };
        if let Some((root, conflict)) = refusal {
            let holder = scope.session.to_string();
            let message = self
                .pool
                .read_snapshot(async |tx| conflict.message_in(tx, &holder, root).await);
            let reason = match tokio::time::timeout_at(scope.deadline.into(), message).await {
                Ok(Ok(reason)) => reason,
                Ok(Err(_)) | Err(_) => conflict.to_string(),
            };
            return Err(EditReservationError::Refused(reason));
        }
        Ok(())
    }

    pub async fn release_edit_path(
        &self,
        scope: HookEditScope,
        event: &HookEvent,
    ) -> anyhow::Result<()> {
        self.release_worktree_edit_calls(scope, event).await
    }

    pub async fn release_worktree_edit_calls(
        &self,
        scope: HookEditScope,
        event: &HookEvent,
    ) -> anyhow::Result<()> {
        let Some(id) = ledger::execution_id(event) else {
            return Ok(());
        };
        let now = ledger::epoch(OffsetDateTime::now_utc());
        let tries = CheckoutTries::new(&self.pool, Some(scope.deadline));
        loop {
            let tried = tries.run(async |tx| {
                // This read only names the checkouts to lock. The one under the locks decides.
                let locked = release_roots(tx, scope, id).await?;
                let peers = lock_calls(tx, scope, &locked, now).await?;
                admitted_workspace(tx, scope, event, true).await?;
                let mut roots = release_roots(tx, scope, id).await?;
                roots.retain(|root| locked.contains(root));
                if !roots.is_empty() {
                    mark_other_calls(tx, &peers, &roots, now).await?;
                    mutate_in(tx, scope.session, &[CALLS], false, |variables| {
                        ((), ledger::remove_calls(variables, id, &roots))
                    })
                    .await?;
                }
                Ok(())
            });
            if tried.await?.is_some() {
                return Ok(());
            }
        }
    }

    pub async fn record_file_mutation(
        &self,
        scope: HookEditScope,
        event: &HookEvent,
        is_canonical_edit: bool,
    ) -> anyhow::Result<()> {
        let (completion_status, reason, outcome) =
            if event.metadata.get("is_failure") == Some(&json!(true)) {
                ("failed", CreditReason::NotCompleted, Ok(()))
            } else if event.data.get("_verification_pending") == Some(&json!(true)) {
                ("pending", CreditReason::NotCompleted, Ok(()))
            } else {
                let (reason, outcome) = self
                    .credit_file_mutation(scope, event, is_canonical_edit)
                    .await;
                ("completed", reason, outcome)
            };
        diagnostic::emit(scope.session, event, completion_status, reason);
        outcome
    }

    async fn credit_file_mutation(
        &self,
        mut scope: HookEditScope,
        event: &HookEvent,
        is_canonical_edit: bool,
    ) -> (CreditReason, anyhow::Result<()>) {
        let variables = match self
            .pool
            .read_snapshot(async |tx| credit_variables(tx, scope, event).await)
            .await
        {
            Ok(variables) => variables,
            Err(error) => return (CreditReason::ProofUnavailable, Err(error)),
        };
        let reads = self.reads(scope);
        let (targets, unavailable) = self.targets(&reads, scope, event, is_canonical_edit).await;
        if targets.is_empty() {
            if event.data.get("canonical_structured_mutation") == Some(&json!(true))
                && ledger::edit_paths(event, is_canonical_edit).is_empty()
            {
                tracing::warn!(session_id = %scope.session, "successful structured mutation had no attributable paths");
            }
            return (CreditReason::no_credit(unavailable), Ok(()));
        }
        let structured = !is_shell_tool(ledger::tool_name(event));
        if structured && let Some(cutoff) = self.structured_cutoff {
            scope.deadline = scope.deadline.min(cutoff);
        }
        let reads = self.reads(scope);
        let edited_at = ledger::epoch(event.timestamp);
        let claim_wait = if structured {
            self.structured_claim_wait
        } else {
            CLAIM_BUDGET
        };
        let lock = SessionVariableMutation {
            session_id: scope.session,
        };
        // The retry can credit only the tool-start claim and content admitted on the first try.
        // A shell retry records matching content unclaimed without reading a task row.
        let first = Mutex::new(BTreeMap::<String, EditSnapshot>::new());
        let attempt = async |rerun: Option<&BTreeMap<String, EditSnapshot>>| {
            let refreshed;
            let history = if structured || rerun.is_none() {
                let variables = if rerun.is_some() {
                    refreshed = self
                        .pool
                        .read_snapshot(async |tx| credit_variables(tx, scope, event).await)
                        .await
                        .map_err(CreditRejection::Proof)?;
                    &refreshed
                } else {
                    &variables
                };
                history::snapshot(&reads, &targets, variables, event, structured, edited_at).await
            } else {
                BTreeMap::new()
            };
            self.pool.transaction_until(scope.deadline.into(), Some(&lock), async |tx| -> anyhow::Result<CreditReason> {
                admitted_workspace(tx, scope, event, true).await.map_err(CreditRejection::Proof)?;
                let variables = full_layered_variables(tx, scope.session).await?;
                let started = ledger::tool_start(&variables, event)
                    .filter(|_| structured || rerun.is_none());
                if started.is_none() && rerun.is_none() {
                    tracing::warn!(session_id = %scope.session, "edit has no proven tool-start task binding");
                }
                let mut unavailable = unavailable;
                let mut observed = Vec::new();
                for (root, named) in &targets {
                    let mut paths = named.clone();
                    if !structured {
                        let overlap = ledger::overlap_paths(&variables, root).collect::<HashSet<_>>();
                        paths.retain(|path| !overlap.contains(path.as_str()));
                    }
                    let selected = started.and_then(|time| ledger::checkout_task(&variables, root, time));
                    let task = match selected {
                        Some(task) if claim_is_current(tx, scope.session, scope.project, task).await? => Some(task),
                        _ => None,
                    };
                    // Read the content while the same session-variable lock used for persistence is held.
                    let requested = paths.iter().cloned().collect();
                    let mut digests = reads.file_fingerprints(root, &requested).await.into_iter().filter_map(|(path, digest)| {
                        match digest {
                            Read::Available(digest) => Some((path, json!(digest))),
                            Read::Missing => Some((path, Value::Null)),
                            _ => {
                                unavailable = true;
                                None
                            }
                        }
                    }).collect::<Map<_, _>>();
                    let mut eligible = Vec::new();
                    if let Some(task) = task {
                        let snapshot = history.get(root).filter(|snapshot| {
                            snapshot.started == started && snapshot.task.as_deref() == Some(task)
                        });
                        eligible.extend(paths.iter().filter(|path| {
                            ledger::already_attributed(&variables, task, root, path)
                                || snapshot.is_some_and(|snapshot| {
                                    snapshot.digests.get(*path).is_some_and(|before| digests.get(*path) == Some(before))
                                })
                        }).cloned());
                    }
                    match rerun {
                        None => {
                            first.lock().unwrap_or_else(PoisonError::into_inner).insert(root.clone(), EditSnapshot {
                                started,
                                task: task.map(str::to_owned),
                                digests: digests.clone(),
                            });
                        }
                        Some(reads) => {
                            let Some(before) = reads.get(root) else { continue };
                            paths.retain(|path| before.digests.get(path).is_some_and(|read| digests.get(path) == Some(read)));
                            if paths.is_empty() {
                                continue;
                            }
                            digests.retain(|path, _| paths.contains(path));
                            eligible.retain(|path| paths.contains(path));
                            if structured && (before.started != started || before.task.as_deref() != selected) {
                                // A changed binding cannot replace an original, still-live claim.
                                let original_current = match before.task.as_deref() {
                                    Some(original) => claim_is_current(tx, scope.session, scope.project, original).await?,
                                    None => false,
                                };
                                if task.is_some() || original_current {
                                    return Err(ClaimSpent.into());
                                }
                            }
                        }
                    }
                    observed.push((root, named, task, paths, eligible, digests));
                }
                // The write below needs this lock. Waiting for it while holding a task row could
                // deadlock with a task move, which can hold the table and then wait for that row.
                tx.execute("LOCK TABLE session_variables IN ROW EXCLUSIVE MODE", &[]).await?;
                // Hold the claims only now, so that no writer of a task waits for the reads above.
                let now = Instant::now();
                let until = now.checked_add(claim_wait)
                    .map_or(scope.deadline, |cap| cap.min(scope.deadline));
                let limit = if structured {
                    ClaimLimit::Structured
                } else if until < scope.deadline {
                    ClaimLimit::ClaimBudget
                } else {
                    ClaimLimit::DirectDelivery
                };
                let edits = tx.bounded_scope(until.into(), async |claims| -> anyhow::Result<_> {
                    let mut edits = Vec::new();
                    for (root, named, task, paths, eligible, digests) in observed {
                        let task = match task {
                            Some(task) if hold_claim_with_limit(claims, scope.session, scope.project, task, until, limit).await? => Some(task),
                            _ => None,
                        };
                        let paths = if task.is_some() { eligible } else { paths };
                        if task.is_some()
                            && let Some(conflict) = ledger::conflicts(&variables, task, root, &paths)
                        {
                            let reason = conflict.message_in(tx, &scope.session.to_string(), root)
                                .await.unwrap_or_else(|_| conflict.to_string());
                            return Err(CreditRejection::Refused(reason).into());
                        }
                        edits.push((root, named, task, paths, digests));
                    }
                    Ok(edits)
                }).await?;
                let now = ledger::epoch(OffsetDateTime::now_utc());
                let credited = edits.iter().any(|(_, _, _, paths, _)| !paths.is_empty());
                mutate_in(tx, scope.session, EDIT_KEYS, false, |variables| {
                    let original = variables.clone();
                    for (root, named, task, paths, digests) in &edits {
                        // A rerun clears only what it records: an overlap marked on a path written
                        // since the first attempt is newer than this edit. A rerun that records
                        // nothing leaves the overlaps exactly as they are.
                        let cleared: &[String] = if rerun.is_some() { paths } else { named };
                        if structured && (rerun.is_none() || !cleared.is_empty()) {
                            ledger::clear_overlaps(variables, root, cleared);
                        }
                        if !paths.is_empty() {
                            ledger::record_paths(variables, *task, root, paths, digests, edited_at, now);
                        }
                    }
                    ((), *variables != original)
                }).await?;
                if rerun.is_none() || (structured && edits.iter().any(|(_, _, task, paths, _)| task.is_some() && !paths.is_empty())) {
                    mark_had_edits(tx, scope.session, scope.project).await?;
                }
                Ok(if credited { CreditReason::Credited } else { CreditReason::no_credit(unavailable) })
            }).await
        };
        let outcome = match attempt(None).await {
            // The first attempt rolled back, so it held and wrote nothing.
            Err(error)
                if error.is::<ClaimSpent>() && (!structured || Instant::now() < scope.deadline) =>
            {
                #[cfg(test)]
                pause::at(pause::Point::Rerun).await;
                let first =
                    std::mem::take(&mut *first.lock().unwrap_or_else(PoisonError::into_inner));
                attempt(Some(&first)).await
            }
            outcome => outcome,
        };
        let reason = match outcome {
            Ok(reason) => reason,
            Err(error) => {
                let (reason, error) = match error.downcast::<CreditRejection>() {
                    Ok(CreditRejection::Proof(error)) => (CreditReason::ProofUnavailable, error),
                    Ok(CreditRejection::Refused(reason)) => {
                        (CreditReason::Conflict, anyhow::anyhow!(reason))
                    }
                    Err(error) => (CreditReason::PersistenceFailed, error),
                };
                let error = if structured
                    && matches!(
                        error.downcast_ref::<TransactionError>(),
                        Some(TransactionError::DeadlinePassed)
                    ) {
                    ClaimSpent.into()
                } else {
                    error
                };
                return (reason, Err(error));
            }
        };
        // The paths came from this checkout epoch. Publish only after the locked
        // admission check and ledger transaction have both succeeded.
        if matches!(scope.epoch, EpochScope::Local)
            && let Some(notify) = self.notify_index
        {
            let mut seen = HashSet::new();
            for (root, paths) in &targets {
                for path in paths {
                    if seen.insert(path) {
                        notify(scope.project, root, path);
                    }
                }
            }
        }
        (reason, Ok(()))
    }

    fn reads(&self, scope: HookEditScope) -> HookFactReads<B> {
        let open_node = Arc::clone(&self.open_node);
        HookFactReads::new(
            Arc::clone(&self.pool),
            scope.epoch,
            scope.project,
            scope.session,
            matches!(scope.epoch, EpochScope::Local).then_some(scope.machine),
            scope.deadline,
            move || open_node(),
        )
    }

    async fn effective_cwd(&self, scope: HookEditScope, event: &HookEvent) -> Option<PathBuf> {
        let base = event.cwd.as_deref();
        let override_path = ledger::cwd_override(event);
        if !base
            .into_iter()
            .chain(override_path)
            .any(|cwd| cwd.starts_with('~'))
        {
            return ledger::effective_cwd(base, override_path, |_| None);
        }
        let base = base.map(str::to_owned);
        let override_path = override_path.map(str::to_owned);
        let open_node = Arc::clone(&self.open_node);
        let deadline = scope.deadline;
        let work = tokio::task::spawn_blocking(move || {
            if deadline <= Instant::now() {
                return None;
            }
            let local = LocalCheckout::default();
            let mut node = open_node();
            let origin = base.as_deref().filter(|cwd| Path::new(cwd).is_absolute());
            if matches!(scope.epoch, EpochScope::Remote(_)) && origin.is_none() {
                return None;
            }
            let mut checkout =
                CheckoutReads::new(scope.epoch, origin.unwrap_or_default(), &local, &mut node);
            ledger::effective_cwd(base.as_deref(), override_path.as_deref(), |raw| {
                checkout.resolve_tool_path(raw, None).ok().flatten()
            })
        });
        tokio::time::timeout_at(deadline.into(), work)
            .await
            .ok()?
            .ok()?
    }

    async fn targets(
        &self,
        reads: &HookFactReads<B>,
        scope: HookEditScope,
        event: &HookEvent,
        canonical: bool,
    ) -> (Vec<(String, Vec<String>)>, bool) {
        let cwd = self.effective_cwd(scope, event).await;
        let project = scope.project.to_string();
        let mut unavailable = false;
        let mut targets: Vec<(String, Vec<String>)> = Vec::new();
        for raw in ledger::edit_paths(event, canonical) {
            match reads
                .resolve_edit_target(raw, cwd.as_deref().and_then(Path::to_str), &project)
                .await
            {
                Ok(Some((root, path))) => {
                    if let Some((_, paths)) =
                        targets.iter_mut().find(|(checkout, _)| *checkout == root)
                    {
                        if !paths.contains(&path) {
                            paths.push(path);
                        }
                    } else {
                        targets.push((root, vec![path]));
                    }
                }
                Ok(None) => {}
                Err(_) => unavailable = true,
            }
        }
        (targets, unavailable)
    }
}

fn sequencer_refusal() -> EditReservationError {
    EditReservationError::Refused(SEQUENCER_REFUSAL.into())
}

async fn credit_variables(
    tx: &Transaction<'_>,
    scope: HookEditScope,
    event: &HookEvent,
) -> anyhow::Result<Map<String, Value>> {
    admitted_workspace(tx, scope, event, false).await?;
    Ok(full_layered_variables(tx, scope.session).await?)
}

async fn admitted_workspace(
    tx: &Transaction<'_>,
    scope: HookEditScope,
    event: &HookEvent,
    lock: bool,
) -> anyhow::Result<Option<String>> {
    ensure!(
        !scope.session.is_nil() && !scope.project.is_nil() && !scope.machine.is_nil(),
        "edit admission is incomplete"
    );
    ensure!(
        !matches!(scope.epoch, EpochScope::Remote(machine) if machine != scope.machine),
        "edit admission machine disagrees with checkout epoch"
    );
    let query = if lock {
        "SELECT workspace_path FROM sessions WHERE id = $1 AND project_id = $2 AND machine_id = $3 AND source = $4 FOR NO KEY UPDATE"
    } else {
        "SELECT workspace_path FROM sessions WHERE id = $1 AND project_id = $2 AND machine_id = $3 AND source = $4"
    };
    let row = tx
        .query_opt(
            query,
            &[
                &scope.session,
                &scope.project,
                &scope.machine,
                &event.source.as_str(),
            ],
        )
        .await?
        .context("edit session does not match admission")?;
    Ok(row.try_get(0)?)
}

async fn resolve_target(
    reads: &dyn FactReads,
    scope: HookEditScope,
    raw: &str,
    cwd: Option<&str>,
) -> Option<(String, String)> {
    reads
        .resolve_edit_target(raw, cwd, &scope.project.to_string())
        .await
        .ok()
        .flatten()
}

/// Locks the checkouts in path order, then this session's variables with those of each other
/// session that has a current call there. Returns those other sessions.
async fn lock_calls(
    tx: &Transaction<'_>,
    scope: HookEditScope,
    roots: &BTreeSet<String>,
    now: f64,
) -> anyhow::Result<BTreeSet<Uuid>> {
    let calls = HookMutationScope {
        machine_id: scope.machine,
        project_id: scope.project,
    };
    for root in roots {
        lock_checkout(tx, calls, root).await?;
    }
    let peers = overlapping_peers(tx, calls, scope.session, roots, now).await?;
    let sessions: Vec<_> = peers.iter().copied().chain([scope.session]).collect();
    tx.acquire_lock(&SessionVariableTransfer::new(sessions.iter().copied()))
        .await?;
    // Marker admission and edit calls take the same session rows in ID order.
    let locked: BTreeSet<Uuid> = tx
        .query(
            "SELECT id FROM sessions WHERE id = ANY($1) AND project_id = $2 AND machine_id = $3
             ORDER BY id FOR NO KEY UPDATE",
            &[&sessions, &scope.project, &scope.machine],
        )
        .await?
        .iter()
        .map(|row| row.try_get(0))
        .collect::<Result<_, _>>()?;
    ensure!(
        locked.contains(&scope.session),
        "edit session does not match admission"
    );
    if locked.len() != sessions.len()
        || overlapping_peers(tx, calls, scope.session, roots, now).await? != peers
    {
        return Err(CheckoutRetry::PeersChanged.into());
    }
    Ok(peers)
}

async fn overlapping_peers(
    tx: &Transaction<'_>,
    calls: HookMutationScope,
    actor: Uuid,
    roots: &BTreeSet<String>,
    now: f64,
) -> anyhow::Result<BTreeSet<Uuid>> {
    let mut peers = BTreeSet::new();
    for root in roots {
        peers.extend(overlaps(tx, calls, actor, root, now).await?.into_keys());
    }
    Ok(peers)
}

/// The checkouts where this session has an edit call named `id`.
async fn release_roots(
    tx: &Transaction<'_>,
    scope: HookEditScope,
    id: &str,
) -> anyhow::Result<BTreeSet<String>> {
    let variables = full_layered_variables(tx, scope.session).await?;
    Ok(ledger::release_roots(&variables, id))
}

async fn mark_other_calls(
    tx: &Transaction<'_>,
    peers: &BTreeSet<Uuid>,
    roots: &BTreeSet<String>,
    now: f64,
) -> anyhow::Result<BTreeSet<String>> {
    let mut overlaps = BTreeSet::new();
    for &session in peers {
        overlaps.extend(
            mutate_in(tx, session, &[CALLS], false, |variables| {
                ledger::mark_overlaps(variables, roots, now)
            })
            .await?,
        );
    }
    Ok(overlaps)
}

async fn registered_roots(
    tx: &Transaction<'_>,
    scope: HookEditScope,
    targets: &[(String, Vec<String>)],
) -> anyhow::Result<BTreeSet<String>> {
    let roots: Vec<_> = targets.iter().map(|(root, _)| root.as_str()).collect();
    let rows = tx.query(
        "SELECT worktree_path AS root FROM worktrees
         WHERE project_id = $1 AND machine_id = $2 AND worktree_path = ANY($3) AND status <> 'deleting'
         UNION
         SELECT clone_path AS root FROM clones
         WHERE project_id = $1 AND machine_id = $2 AND clone_path = ANY($3) AND status <> 'cleanup'",
        &[&scope.project, &scope.machine, &roots],
    ).await?;
    Ok(rows.into_iter().map(|row| row.get("root")).collect())
}

/// The paths a settled shell call changed in one checkout.
pub(crate) struct SettledEdits<'a> {
    pub(crate) session: Uuid,
    pub(crate) project: Uuid,
    pub(crate) root: &'a str,
    pub(crate) paths: &'a BTreeSet<String>,
    /// The content of each readable path, read under the session-variable lock. `None` is a
    /// deleted path.
    pub(crate) digests: &'a BTreeMap<String, Option<String>>,
    pub(crate) started_at: Option<f64>,
    pub(crate) edited_at: f64,
    pub(crate) cutoff: Option<Instant>,
    /// False for the rerun of a settlement whose claim budget ran out: the edits are then
    /// recorded unclaimed, with no task row read and the session's flag left as it is.
    pub(crate) claim: bool,
}

/// Records settled shell edits for the task selected when the call started, or as unclaimed.
/// The caller holds the session-variable lock. If another claimed task of the session edits
/// any of the paths live, nothing is recorded. The task's row stays locked until `tx` ends.
/// When the claim budget runs out inside a try, this fails with [`ClaimSpent`].
pub(crate) async fn record_settled_edits(
    tx: &Transaction<'_>,
    edits: SettledEdits<'_>,
) -> anyhow::Result<()> {
    let SettledEdits {
        session,
        project,
        root,
        ..
    } = edits;
    let variables = full_layered_variables(tx, session).await?;
    let selected = edits
        .started_at
        .filter(|_| edits.claim)
        .and_then(|time| ledger::checkout_task(&variables, root, time));
    #[cfg(not(test))]
    let claim_cap = Instant::now() + CLAIM_BUDGET;
    #[cfg(test)]
    let claim_cap = claim_retry_probe::now() + CLAIM_BUDGET;
    let (until, limit) = match edits.cutoff {
        Some(cutoff) if cutoff <= claim_cap => (cutoff, ClaimLimit::ShellDelivery),
        _ => (claim_cap, ClaimLimit::ClaimBudget),
    };
    let task = tx
        .bounded_scope(until.into(), async |claims| -> anyhow::Result<_> {
            Ok(match selected {
                Some(task)
                    if hold_claim_with_limit(claims, session, project, task, until, limit)
                        .await? =>
                {
                    Some(task)
                }
                _ => None,
            })
        })
        .await?;
    if edits.claim && edits.started_at.is_some() && task.is_none() {
        tracing::warn!(session_id = %session, "shell edit has no owned task selection at tool start");
    }
    let paths: Vec<_> = edits.paths.iter().cloned().collect();
    if task.is_some() && ledger::conflicts(&variables, task, root, &paths).is_some() {
        tracing::warn!(session_id = %session, "shell edit belongs to another claimed task; not recorded");
        return Ok(());
    }
    let digests = edits
        .digests
        .iter()
        .map(|(path, digest)| (path.clone(), json!(digest)))
        .collect();
    let now = ledger::epoch(OffsetDateTime::now_utc());
    mutate_in(tx, session, EDIT_KEYS, false, |variables| {
        ledger::record_paths(
            variables,
            task,
            root,
            &paths,
            &digests,
            edits.edited_at,
            now,
        );
        ((), true)
    })
    .await?;
    if !edits.claim {
        return Ok(());
    }
    mark_had_edits(tx, session, project).await
}

async fn mark_had_edits(tx: &Transaction<'_>, session: Uuid, project: Uuid) -> anyhow::Result<()> {
    tx.execute(
        "UPDATE sessions SET had_edits = true WHERE id = $1 AND had_edits IS DISTINCT FROM true
         AND EXISTS (SELECT 1 FROM tasks WHERE claimed_by_session_id = $1
                     AND project_id = $2 AND closed_at IS NULL)",
        &[&session, &project],
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests;
