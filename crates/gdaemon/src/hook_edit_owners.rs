//! Dormant owners for admitted hook edits.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, ensure};
use gobby_core::git_child::GitExit;
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres_pool::{BoundedScope, Pool, Transaction, TransactionError};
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
use diagnostic::{CreditReason, CreditRejection};
use ledger::{CALLS, EDIT_KEYS};

pub(crate) use claim::ClaimSpent;
pub(crate) use ledger::{checkout_task, edit_call_key};

mod claim;
mod diagnostic;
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
/// How long one recording keeps trying to hold its claimed task rows, and the pause between tries.
/// With less than one pause left the budget is spent.
const CLAIM_BUDGET: Duration = Duration::from_millis(250);
const CLAIM_RETRY: Duration = Duration::from_millis(25);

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
        }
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
        scope: HookEditScope,
        event: &HookEvent,
        is_canonical_edit: bool,
    ) -> (CreditReason, anyhow::Result<()>) {
        if let Err(error) = self
            .pool
            .read_snapshot(async |tx| admitted_workspace(tx, scope, event, false).await)
            .await
        {
            return (CreditReason::ProofUnavailable, Err(error));
        }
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
        let edited_at = ledger::epoch(event.timestamp);
        let lock = SessionVariableMutation {
            session_id: scope.session,
        };
        // Each root's content as the first attempt read it. A rerun records only paths that
        // still read the same, so it never credits bytes written after the first attempt.
        let first = Mutex::new(BTreeMap::<String, Map<String, Value>>::new());
        // `rerun` is the first attempt's reads, after its claim budget ran out: the edit is
        // then recorded unclaimed, with no task row read and the session's flag left as it is.
        let attempt = async |rerun: Option<&BTreeMap<String, Map<String, Value>>>| {
            self.pool.transaction_until(scope.deadline.into(), Some(&lock), async |tx| -> anyhow::Result<CreditReason> {
                admitted_workspace(tx, scope, event, true).await.map_err(CreditRejection::Proof)?;
                let variables = full_layered_variables(tx, scope.session).await?;
                let started = ledger::tool_start(&variables, event).filter(|_| rerun.is_none());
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
                    let task = match started.and_then(|time| ledger::checkout_task(&variables, root, time)) {
                        Some(task) if claim_is_current(tx, scope.session, scope.project, task).await? => Some(task),
                        _ => None,
                    };
                    let mut eligible = Vec::new();
                    if let Some(task) = task {
                        for path in &paths {
                            if ledger::already_attributed(&variables, task, root, path)
                                || !committed_after(&reads, root, path, edited_at).await
                            {
                                eligible.push(path.clone());
                            }
                        }
                    }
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
                    match rerun {
                        None => {
                            first.lock().unwrap_or_else(PoisonError::into_inner).insert(root.clone(), digests.clone());
                        }
                        Some(reads) => {
                            let before = reads.get(root);
                            paths.retain(|path| before.and_then(|before| before.get(path)).is_some_and(|read| digests.get(path) == Some(read)));
                            digests.retain(|path, _| paths.contains(path));
                        }
                    }
                    observed.push((root, named, task, paths, eligible, digests));
                }
                // The write below needs this lock. Waiting for it while holding a task row could
                // deadlock with a task move, which can hold the table and then wait for that row.
                tx.execute("LOCK TABLE session_variables IN ROW EXCLUSIVE MODE", &[]).await?;
                // Hold the claims only now, so that no writer of a task waits for the reads above.
                let until = scope.deadline.min(Instant::now() + CLAIM_BUDGET);
                // Under the hook's own deadline the budget is not what ran out.
                let owned = until < scope.deadline;
                let edits = tx.bounded_scope(until.into(), async |claims| -> anyhow::Result<_> {
                    let mut edits = Vec::new();
                    for (root, named, task, paths, eligible, digests) in observed {
                        let task = match task {
                            Some(task) if hold_claim(claims, scope.session, scope.project, task, until, owned).await? => Some(task),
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
                if rerun.is_none() {
                    mark_had_edits(tx, scope.session, scope.project).await?;
                }
                Ok(if credited { CreditReason::Credited } else { CreditReason::no_credit(unavailable) })
            }).await
        };
        let outcome = match attempt(None).await {
            // The first attempt rolled back, so it held and wrote nothing.
            Err(error) if error.is::<ClaimSpent>() => {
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
                return match error.downcast::<CreditRejection>() {
                    Ok(CreditRejection::Proof(error)) => {
                        (CreditReason::ProofUnavailable, Err(error))
                    }
                    Ok(CreditRejection::Refused(reason)) => {
                        (CreditReason::NoEligibleEdit, Err(anyhow::anyhow!(reason)))
                    }
                    Err(error) => (CreditReason::PersistenceFailed, Err(error)),
                };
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

const CLAIM: &str = "SELECT id FROM tasks WHERE id = $1 AND project_id = $2
     AND claimed_by_session_id = $3 AND closed_at IS NULL";

/// An unlocked read: the claim can end at any time after it.
async fn claim_is_current(
    tx: &Transaction<'_>,
    session: Uuid,
    project: Uuid,
    task: &str,
) -> anyhow::Result<bool> {
    let Ok(task) = Uuid::parse_str(task) else {
        return Ok(false);
    };
    Ok(tx
        .query_opt(CLAIM, &[&task, &project, &session])
        .await?
        .is_some())
}

#[derive(Clone, Copy)]
enum ClaimLimit {
    ClaimBudget,
    DirectDelivery,
    ShellDelivery,
}

async fn hold_claim(
    claims: &BoundedScope<'_, '_>,
    session: Uuid,
    project: Uuid,
    task: &str,
    until: Instant,
    owned: bool,
) -> anyhow::Result<bool> {
    let limit = if owned {
        ClaimLimit::ClaimBudget
    } else {
        ClaimLimit::DirectDelivery
    };
    hold_claim_with_limit(claims, session, project, task, until, limit).await
}

/// Whether `session` claims `task`, its row then locked until `tx` ends. False when the claim is
/// gone, or when `until` is spent between tries, for example while another writer holds the row.
/// A try that `until` ends fails, so `tx` rolls back: with [`ClaimSpent`] when `owned` says
/// `until` is the claim budget and the budget is what ended it, else with the try's own error.
///
/// The row lock is never waited for: a claim release locks the task row before the
/// session-variable lock that the caller holds, so a wait could deadlock. Each try must see
/// what has committed since the last, so `tx` must be READ COMMITTED. At a stricter level the
/// claim is refused or the transaction fails.
async fn hold_claim_with_limit(
    claims: &BoundedScope<'_, '_>,
    session: Uuid,
    project: Uuid,
    task: &str,
    until: Instant,
    limit: ClaimLimit,
) -> anyhow::Result<bool> {
    let Ok(id) = Uuid::parse_str(task) else {
        return Ok(false);
    };
    let hold = format!("{CLAIM} FOR SHARE SKIP LOCKED");
    #[cfg(not(test))]
    let spent = || until.saturating_duration_since(Instant::now()) < CLAIM_RETRY;
    #[cfg(test)]
    let spent = || until.saturating_duration_since(claim_retry_probe::now()) < CLAIM_RETRY;
    let fails = |error| claim::claim_error(error, matches!(limit, ClaimLimit::ClaimBudget));
    while !spent() {
        if claims
            .query_opt(&hold, &[&id, &project, &session])
            .await
            .map_err(fails)?
            .is_some()
        {
            return Ok(true);
        }
        if spent() {
            break;
        }
        if claims
            .query_opt(CLAIM, &[&id, &project, &session])
            .await
            .map_err(fails)?
            .is_none()
        {
            return Ok(false);
        }
        #[cfg(test)]
        claim_retry_probe::selected();
        if spent() {
            break;
        }
        tokio::time::sleep(CLAIM_RETRY).await;
    }
    #[cfg(test)]
    claim_retry_probe::last_window();
    if matches!(limit, ClaimLimit::ShellDelivery) {
        // The selected task may still be claimed. An exhausted delivery cannot downgrade it.
        return Err(TransactionError::DeadlinePassed.into());
    }
    tracing::warn!(session_id = %session, task_id = %id, "no time left to hold the claimed task row; recording the edit as unclaimed");
    Ok(false)
}

async fn committed_after(reads: &dyn FactReads, root: &str, path: &str, event_time: f64) -> bool {
    let args = [
        "--literal-pathspecs",
        "log",
        "-1",
        "--format=%ct",
        "--",
        path,
    ];
    let Ok(result) = reads.git(root, &args, GIT_BUDGET).await else {
        return false;
    };
    result.status == GitExit::Code(0)
        && std::str::from_utf8(&result.stdout)
            .ok()
            .and_then(|timestamp| timestamp.trim().parse::<f64>().ok())
            .is_some_and(|timestamp| timestamp > event_time)
}

#[cfg(test)]
mod tests;
