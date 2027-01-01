use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::Context as _;
use gobby_core::{
    deployment::resolve_links,
    hook_ledger::EpochScope,
    postgres_pool::{LockTarget, Pool, Transaction, TransactionError},
    process_identity::{process_birth_identity, process_matches_record},
    shell_credit::ShellCredit,
};
use gobby_sessions::hook_rows::HookMutationScope;
use gobby_workflows::{
    engine::observers::task_bindings::checkout_map,
    event::HookEvent,
    evidence::receipt::{BackgroundReceipt, background_receipt},
    normalize::{literal_formatter_workdir, literal_shell_workdir},
};
use serde_json::{Map, Value};
use uuid::Uuid;

#[cfg(test)]
use crate::hook_edit_owners::pause;
use crate::{
    front_door::{
        hook_execution::UnboundCheckoutBackend,
        hook_runtime::git_operation_ownership::{
            GitOperationOwnership, GitOperationScope, HubGitOperationHost,
        },
    },
    hook_edit_owners::ClaimSpent,
    hook_fact_reads::HookFactReads,
};

mod checkout_calls;
mod credit;
mod formatter_proof;
mod job_tree;
mod registration;
mod store;

#[cfg(test)]
mod tests;

pub(crate) use checkout_calls::{CheckoutRetry, CheckoutTries, lock_checkout, overlaps};
pub use job_tree::JobTree;
pub(crate) use registration::HOLD_REGISTRATION;
pub use store::OwnedPath;
#[cfg(unix)]
pub(crate) use store::held_fingerprint;

/// Bounds one stopped Git call's checkout reads and write.
const GIT_SETTLE_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy)]
pub struct ShellCheckout<'a> {
    pub session: Uuid,
    pub scope: HookMutationScope,
    pub root: &'a Path,
}

pub struct ShellEdits<'a> {
    pub checkout: ShellCheckout<'a>,
    pub paths: &'a BTreeSet<String>,
    pub task_started_at: Option<f64>,
    pub edited_at: f64,
    pub cutoff: Option<Instant>,
    /// False for the rerun of a settlement whose claim budget ran out: the ledger then records
    /// the edits unclaimed, with no task row read.
    pub claim: bool,
}

/// Access the existing task edit ledger inside the shell receipt transaction.
pub trait ShellWriteLedger: Send + Sync {
    /// Reuse claims locked for this checkout in `txn`, or read them if the caller has none.
    fn claimed_paths(
        &self,
        txn: &Transaction<'_>,
        checkout: ShellCheckout<'_>,
        locked_claims: Option<&BTreeSet<String>>,
    ) -> impl Future<Output = anyhow::Result<BTreeMap<String, OwnedPath>>> + Send;

    fn held_paths(
        &self,
        txn: &Transaction<'_>,
        checkout: ShellCheckout<'_>,
        paths: &BTreeSet<String>,
    ) -> impl Future<Output = anyhow::Result<BTreeSet<String>>> + Send;

    fn record(
        &self,
        txn: &Transaction<'_>,
        edits: ShellEdits<'_>,
    ) -> impl Future<Output = anyhow::Result<()>> + Send;
}

/// Dormant owner bound to the admitted project and the actual host.
pub struct ShellReceiptOwner<L> {
    pool: Arc<Pool>,
    ledger: L,
    scope: HookMutationScope,
    local_machine: Uuid,
    cutoff: Option<Instant>,
}

impl<L: ShellWriteLedger> ShellReceiptOwner<L> {
    pub fn new(pool: Arc<Pool>, ledger: L, scope: HookMutationScope, local_machine: Uuid) -> Self {
        Self {
            pool,
            ledger,
            scope,
            local_machine,
            cutoff: None,
        }
    }

    pub(crate) fn with_cutoff(mut self, cutoff: Option<Instant>) -> Self {
        self.cutoff = cutoff;
        self
    }

    pub(crate) fn cutoff(&self, delivery_deadline: Instant) -> Instant {
        self.cutoff.unwrap_or(delivery_deadline)
    }

    fn store(&self, session: Uuid) -> Option<store::Store<'_>> {
        (self.scope.machine_id == self.local_machine).then_some(store::Store {
            pool: &self.pool,
            scope: self.scope,
            session,
        })
    }

    pub async fn begin(&self, event: &HookEvent, session: &Uuid) -> anyhow::Result<()> {
        let (Some(store), Some(call_id)) = (self.store(*session), event_call_id(event)) else {
            return Ok(());
        };
        if event
            .data
            .get("canonical_read_only")
            .and_then(Value::as_bool)
            == Some(true)
        {
            return Ok(());
        }
        let state = store.read().await?;
        let formatter = event.data.get("canonical_formatter_mutation") == Some(&Value::Bool(true));
        let input = CheckoutInput::from_event(event);
        let uncredited = |reason| {
            if formatter {
                credit::log_formatter(*session, reason);
            }
        };
        let Some(root) = tokio::task::spawn_blocking(move || input.root()).await? else {
            uncredited("its folder was not proven");
            return Ok(());
        };
        if !store.registered(&root).await? {
            uncredited("its checkout is not registered");
            return Ok(());
        }
        let bound = binding(event, call_id, &root, &state.variables);
        let binding = bound.as_ref().map(|(binding, _, _)| *binding);
        if formatter && !binding.is_some_and(|binding| binding.attributable) {
            uncredited("no claimed task was bound");
            return Ok(());
        }
        let before = if binding.is_some() {
            dirty_digests(root.clone()).await?
        } else {
            None
        };
        match store::begin(true, false, binding, before.is_some()) {
            store::Begin::Ignore => {
                uncredited("the first scan failed");
                Ok(())
            }
            store::Begin::SnapshotClaimed => store.snapshot(&self.ledger, &root, call_id).await,
            store::Begin::Register(binding) => {
                let before = before
                    .as_ref()
                    .expect("the register decision requires digests");
                let formatter = if formatter_only(event) {
                    let Some((_, key, Some(task))) = bound else {
                        return Ok(());
                    };
                    let owned = self
                        .pool
                        .transaction(None, async |txn| {
                            self.ledger
                                .claimed_paths(txn, store.checkout(&root), None)
                                .await
                        })
                        .await?;
                    Some(formatter_proof::FormatterStart::new(
                        key, task, owned, before,
                    ))
                } else {
                    None
                };
                store
                    .register_until(
                        &root,
                        call_id,
                        before,
                        binding,
                        now(),
                        formatter,
                        self.cutoff,
                    )
                    .await
            }
        }
    }

    #[cfg(test)]
    pub async fn receipt_job_tree(
        &self,
        event: &HookEvent,
        session: &Uuid,
    ) -> anyhow::Result<Option<JobTree>> {
        let Some(output) = event_receipt(event).and_then(|receipt| receipt.output_path) else {
            return Ok(None);
        };
        self.receipt_job_tree_until(output, session, None).await
    }

    pub(crate) async fn receipt_job_tree_until(
        &self,
        output: String,
        session: &Uuid,
        cutoff: Option<Instant>,
    ) -> anyhow::Result<Option<JobTree>> {
        let Some(store) = self.store(*session) else {
            return Ok(None);
        };
        let terminal = store.read_until(cutoff).await?.terminal;
        Ok(tokio::task::spawn_blocking(move || {
            let pid = terminal_pid(&terminal)?;
            let owner = process_birth_identity(pid)?;
            if !process_matches_record(
                pid,
                terminal.get("parent_create_time"),
                terminal.get("parent_name").and_then(Value::as_str),
            ) {
                return None;
            }
            job_tree::capture(
                &job_tree::HostJobProcesses,
                Some((pid, owner.created_at)),
                std::process::id(),
                Some(Path::new(&output)),
            )
        })
        .await?)
    }

    #[cfg(test)]
    pub async fn record_worktree_shell_writes(
        &self,
        event: &HookEvent,
        session: &Uuid,
        job_tree: Option<&JobTree>,
    ) -> anyhow::Result<()> {
        self.record_worktree_shell_writes_until(event, session, job_tree, None)
            .await
    }

    pub(crate) async fn record_worktree_shell_writes_until(
        &self,
        event: &HookEvent,
        session: &Uuid,
        job_tree: Option<&JobTree>,
        cutoff: Option<Instant>,
    ) -> anyhow::Result<()> {
        let (Some(store), Some(call_id)) = (self.store(*session), event_call_id(event)) else {
            return Ok(());
        };
        let state = store.read_until(cutoff).await?;
        let root = store::Store::current_root(&state, call_id);
        // Read before the scan, so a rerun never settles a receipt registered after it.
        let registration = store::Store::current_registration(&state, call_id);
        let receipt = event_receipt(event);
        let pending = event
            .data
            .get("_verification_pending")
            .and_then(Value::as_bool)
            == Some(true);
        if receipt.is_none()
            && !pending
            && credit::stored(&state.variables, call_id) == ShellCredit::Ended
        {
            return self.end_credit(*session, &state.variables, call_id).await;
        }
        match (
            store::record(root.is_some(), pending, receipt.as_ref()),
            root,
        ) {
            (store::Record::Defer, Some(_)) => {
                store
                    .defer_until(call_id, receipt.as_ref(), job_tree, cutoff)
                    .await
            }
            (store::Record::Settle, Some(root))
                if store.registered_until(&root, cutoff).await? =>
            {
                let failed_formatter = state.variables["worktree_shell_calls"][call_id]
                    .get("formatter")
                    .is_some()
                    && event.metadata.get("is_failure") == Some(&Value::Bool(true));
                let after = if failed_formatter {
                    credit::log_formatter(*session, "the formatter failed");
                    None
                } else {
                    let after = dirty_digests_until(root.clone(), cutoff).await?;
                    // Settled without a scan, the call would lose its credit with no word.
                    Some(after.context("the checkout could not be scanned")?)
                };
                #[cfg(test)]
                pause::at(pause::Point::Scanned).await;
                let edited_at = event.timestamp.unix_timestamp_nanos() as f64 / 1_000_000_000.0;
                let time = store::ShellEditTime {
                    now: now(),
                    edited_at,
                    cutoff,
                };
                self.settle(
                    &store,
                    &root,
                    (call_id, registration.as_deref()),
                    after.as_ref(),
                    time,
                    store::Completion::Reported,
                )
                .await
            }
            // The project no longer has the checkout.
            (store::Record::Settle, Some(_)) => {
                self.end_credit(*session, &state.variables, call_id).await
            }
            _ => Ok(()),
        }
    }

    #[cfg(test)]
    pub async fn adopt_shell_writes(
        &self,
        event: &HookEvent,
        session: &Uuid,
        job_tree: Option<&JobTree>,
    ) -> anyhow::Result<()> {
        self.adopt_shell_writes_until(event, session, job_tree, None)
            .await
    }

    pub(crate) async fn adopt_shell_writes_until(
        &self,
        event: &HookEvent,
        session: &Uuid,
        job_tree: Option<&JobTree>,
        cutoff: Option<Instant>,
    ) -> anyhow::Result<()> {
        if event
            .data
            .get("_verification_pending")
            .and_then(Value::as_bool)
            == Some(true)
        {
            return Ok(());
        }
        let (Some(store), Some(call_id)) = (self.store(*session), event_call_id(event)) else {
            return Ok(());
        };
        let lost = store
            .adopt_snapshot(
                call_id,
                event_receipt(event).as_ref(),
                job_tree,
                store::Completion::Reported,
                cutoff,
            )
            .await?;
        if let Some(root) = lost {
            credit::log_uncredited(*session, call_id, &root);
        }
        Ok(())
    }

    /// Settle and return only IDs backed by a stored, verified job tree that is now empty.
    /// The composer must admit terminal identity and restrict authorship of stored proof
    /// before enabling this effect. On macOS the final birth read cannot pin a numeric PID
    /// through the signal syscall.
    pub async fn settle_graceful_owner(&self, session: &Uuid) -> anyhow::Result<BTreeSet<String>> {
        let Some(store) = self.store(*session) else {
            return Ok(BTreeSet::new());
        };
        let stopped = store
            .stop_waiting(&job_tree::HostJobProcesses, std::process::id())
            .await?;
        if !stopped.is_empty() {
            self.settle_stopped(&store, &stopped).await?;
        }
        Ok(stopped)
    }

    /// The session's variables, read inside the admitted scope. A session of another machine has
    /// none here.
    pub(crate) async fn scoped_variables(&self, session: Uuid) -> anyhow::Result<Option<Value>> {
        let Some(store) = self.store(session) else {
            return Ok(None);
        };
        Ok(Some(store.read_until(self.cutoff).await?.variables))
    }

    /// Settles the shell entry that `variables` hold for a call whose final result was archived.
    /// Nothing scanned the checkout when the call ended, so none of its files are credited. An
    /// entry registered again since that read stays.
    pub(crate) async fn settle_archived(
        &self,
        session: Uuid,
        variables: &Value,
        call_id: &str,
    ) -> anyhow::Result<()> {
        let (Some(store), Some((root, registration))) =
            (self.store(session), store::shell_entry(variables, call_id))
        else {
            return Ok(());
        };
        let now = now();
        store
            .settle_recorded(
                &self.ledger,
                &root,
                call_id,
                None,
                store::ShellEditTime {
                    now,
                    edited_at: now,
                    cutoff: self.cutoff,
                },
                store::Completion::JobsStopped,
                registration.as_deref(),
            )
            .await
    }

    /// Settles each stopped call on its own, so one that fails leaves only itself waiting.
    async fn settle_stopped(
        &self,
        store: &store::Store<'_>,
        stopped: &BTreeSet<String>,
    ) -> anyhow::Result<()> {
        let calls = store::stopped_calls(&store.read().await?.variables, stopped);
        let mut failed = 0_usize;
        for call_id in &calls.snapshots {
            let adopted = store
                .adopt_snapshot(call_id, None, None, store::Completion::JobsStopped, None)
                .await;
            if let Ok(Some(root)) = &adopted {
                credit::log_uncredited(store.session, call_id, root);
            }
            failed += usize::from(adopted.is_err());
        }
        for (call_id, root, registration) in &calls.shell {
            let settled = self
                .settle_shell(store, call_id, root, registration.as_deref())
                .await;
            failed += usize::from(settled.is_err());
        }
        for call_id in &calls.git {
            failed += usize::from(self.finish_git(store.session, call_id).await.is_err());
        }
        anyhow::ensure!(failed == 0, "{failed} stopped calls could not be settled");
        Ok(())
    }

    async fn settle_shell(
        &self,
        store: &store::Store<'_>,
        call_id: &str,
        root: &str,
        registration: Option<&str>,
    ) -> anyhow::Result<()> {
        let started = now();
        // A checkout that is no longer registered is never read; its call still settles.
        let after = if store.registered(root).await? {
            dirty_digests(root.to_owned()).await?
        } else {
            None
        };
        let time = store::ShellEditTime {
            now: started,
            edited_at: now(),
            cutoff: None,
        };
        self.settle(
            store,
            root,
            (call_id, registration),
            after.as_ref(),
            time,
            store::Completion::JobsStopped,
        )
        .await
    }

    /// Settles `call`, an id and the registration read before its scan, and once more as a rerun
    /// of that registration when its claim budget ran out. The first settlement then rolled back,
    /// so it held and wrote nothing. A receipt registered without a token has no rerun, and its
    /// edit is lost with the error.
    async fn settle(
        &self,
        store: &store::Store<'_>,
        root: &str,
        (call_id, registration): (&str, Option<&str>),
        after: Option<&store::Digests>,
        time: store::ShellEditTime,
        completion: store::Completion,
    ) -> anyhow::Result<()> {
        let mut rerun = None;
        loop {
            let settled = store
                .settle_recorded(&self.ledger, root, call_id, after, time, completion, rerun)
                .await;
            match (settled, registration) {
                (Err(error), Some(token)) if rerun.is_none() && error.is::<ClaimSpent>() => {
                    #[cfg(test)]
                    pause::at(pause::Point::Rerun).await;
                    rerun = Some(token);
                }
                (settled, _) => return settled,
            }
        }
    }

    /// The store admits only this machine's sessions, so the checkout reads are local.
    async fn finish_git(&self, session: Uuid, call_id: &str) -> anyhow::Result<()> {
        let deadline = Instant::now() + GIT_SETTLE_TIMEOUT;
        let reads = HookFactReads::new(
            Arc::clone(&self.pool),
            EpochScope::Local,
            self.scope.project_id,
            session,
            Some(self.local_machine),
            deadline,
            || UnboundCheckoutBackend,
        );
        let scope = GitOperationScope {
            session_id: session,
            machine_id: self.scope.machine_id,
        };
        let host = HubGitOperationHost::new(Arc::clone(&self.pool), &reads, scope, deadline);
        // Finishing skips Git in a folder that is no longer registered, and drops its claim.
        GitOperationOwnership::new(&host)
            .finish_git_operation_call(scope, call_id)
            .await?;
        Ok(())
    }
}

fn event_call_id(event: &HookEvent) -> Option<&str> {
    execution_id(&event.data, event.lifecycle.request_id.as_deref())
}

pub(super) fn event_receipt(event: &HookEvent) -> Option<BackgroundReceipt> {
    background_receipt(&Value::Object(event.data.clone()))
}

fn terminal_pid(terminal: &Value) -> Option<u32> {
    let value = terminal.get("parent_pid")?;
    value
        .as_u64()
        .and_then(|pid| u32::try_from(pid).ok())
        .or_else(|| value.as_str()?.parse().ok())
        .filter(|pid| *pid > 0)
}

fn binding(
    event: &HookEvent,
    call_id: &str,
    root: &str,
    variables: &Value,
) -> Option<(store::Binding, String, Option<String>)> {
    let calls = variables.get("task_tool_bindings")?.as_object()?;
    let key = format!("{}:{call_id}", event.source.as_str());
    let (key, call) = match calls.get(&key) {
        Some(call) => (key, call),
        None => {
            let mut matches = calls.iter().filter(|(_, call)| {
                call["aliases"]
                    .as_array()
                    .is_some_and(|aliases| aliases.iter().any(|alias| alias.as_str() == Some(&key)))
            });
            let call = matches.next()?;
            if matches.next().is_some() {
                return None;
            }
            (call.0.clone(), call.1)
        }
    };
    let started_at = call.get("started_at")?.as_f64()?;
    let task = checkout_map(variables.as_object()?, call)?.get(root)?;
    let attributable = task.as_str().is_some_and(|task| {
        variables
            .get("claimed_tasks")
            .and_then(|claims| claims.get(task))
            .is_some()
    });
    Some((
        store::Binding {
            started_at,
            attributable,
        },
        key,
        task.as_str().map(str::to_owned),
    ))
}

struct CheckoutInput {
    mutations: Option<Vec<Option<PathBuf>>>,
    literal: Option<PathBuf>,
    cwd: Option<PathBuf>,
    formatter: bool,
}

impl CheckoutInput {
    fn from_event(event: &HookEvent) -> Self {
        let tool = event.data.get("tool_input");
        let cwd = event
            .cwd
            .as_deref()
            .map(PathBuf::from)
            .filter(|path| path.is_absolute());
        let cwd = match tool.and_then(|tool| {
            ["workdir", "cwd"].into_iter().find_map(|key| {
                tool.get(key)?
                    .as_str()
                    .filter(|value| !value.trim().is_empty())
            })
        }) {
            Some(value) if Path::new(value).is_absolute() => Some(PathBuf::from(value)),
            Some(value) => cwd.map(|base| base.join(value)),
            None => cwd,
        };
        let formatter = formatter_only(event);
        let literal = tool
            .and_then(|tool| tool.get("command").or_else(|| tool.get("cmd")))
            .and_then(Value::as_str)
            .and_then(|command| {
                if formatter {
                    literal_formatter_workdir(command, cwd.as_deref())
                } else {
                    literal_shell_workdir(command)
                }
            })
            .map(PathBuf::from);
        let mutations = event
            .data
            .get("canonical_git_mutation_cwds")
            .and_then(Value::as_array)
            .filter(|paths| !paths.is_empty())
            .map(|paths| {
                paths
                    .iter()
                    .map(|item| item.as_str().map(PathBuf::from))
                    .collect()
            });
        Self {
            mutations,
            literal,
            cwd,
            formatter,
        }
    }

    fn root(self) -> Option<String> {
        let formatter_root = if self.formatter {
            Some(checkout_root(self.literal.as_deref()?)?)
        } else {
            None
        };
        let root = if let Some(mutations) = self.mutations {
            let roots: Vec<_> = mutations
                .iter()
                .map(|path| checkout_root(path.as_deref()?))
                .collect();
            let resolved: Vec<_> = roots.iter().map(Option::as_deref).collect();
            select_checkout(&resolved, None, None)?.to_path_buf()
        } else {
            checkout_root(self.literal.as_deref().or(self.cwd.as_deref())?)?
        };
        if formatter_root
            .as_ref()
            .is_some_and(|expected| expected != &root)
        {
            return None;
        }
        root.into_os_string().into_string().ok()
    }
}

/// Mixed calls use the ordinary checkout diff, including earlier edits in a changed file
/// that no live peer holds. A formatter-only call must prove its owned preimages.
fn formatter_only(event: &HookEvent) -> bool {
    event.data.get("canonical_formatter_mutation") == Some(&Value::Bool(true))
        && event.data.get("canonical_mixed_formatter_mutation") != Some(&Value::Bool(true))
}

fn checkout_root(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() {
        return None;
    }
    resolve_links(path)
        .ok()?
        .ancestors()
        .find(|candidate| candidate.join(".git").exists())
        .map(Path::to_path_buf)
}

/// The digest of every changed path in the local checkout `root`, or `None` when they cannot
/// all be read.
#[cfg(unix)]
pub(crate) async fn dirty_digests(root: String) -> anyhow::Result<Option<store::Digests>> {
    dirty_digests_until(root, None).await
}

/// Elapsed scan phases attached to a receipt cutoff for the owner warning.
#[derive(Debug, thiserror::Error)]
#[error("shell receipt scan cutoff")]
pub(super) struct ShellScanTiming {
    pub(super) git_status_elapsed_ms: u64,
    pub(super) fingerprint_queue_ms: Option<u64>,
    pub(super) fingerprint_run_ms: Option<u64>,
}

#[cfg(unix)]
async fn dirty_digests_until(
    root: String,
    cutoff: Option<Instant>,
) -> anyhow::Result<Option<store::Digests>> {
    check_settlement_cutoff(cutoff)?;
    let Ok(checkout) = gobby_core::git_checkout::Checkout::open(Path::new(&root)).await else {
        return Ok(None);
    };
    let status_started = Instant::now();
    let timeout = shell_status_timeout(cutoff, status_started);
    if timeout.is_zero() {
        return Err(TransactionError::DeadlinePassed.into());
    }
    let paths = checkout.dirty_paths(timeout).await;
    let millis = |elapsed: Duration| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
    let git_status_elapsed_ms = millis(status_started.elapsed());
    let Ok((held, paths)) = paths else {
        check_settlement_cutoff(cutoff).context(ShellScanTiming {
            git_status_elapsed_ms,
            fingerprint_queue_ms: None,
            fingerprint_run_ms: None,
        })?;
        return Ok(None);
    };
    #[cfg(test)]
    pause::at(pause::Point::ShellStatusScanned).await;
    let fingerprint_queued = Instant::now();
    tokio::task::spawn_blocking(move || {
        let fingerprint_started = Instant::now();
        let Ok(fd) = held.try_clone() else {
            return Ok(None);
        };
        let fd = std::os::fd::OwnedFd::from(fd);
        let mut digests = store::Digests::new();
        for path in paths {
            check_settlement_cutoff(cutoff).with_context(|| ShellScanTiming {
                git_status_elapsed_ms,
                fingerprint_queue_ms: Some(millis(fingerprint_started - fingerprint_queued)),
                fingerprint_run_ms: Some(millis(fingerprint_started.elapsed())),
            })?;
            let Some(digest) = store::held_fingerprint(&fd, &path) else {
                return Ok(None);
            };
            digests.insert(path, digest);
        }
        Ok::<_, anyhow::Error>(
            gobby_core::held_directory::still_names(Path::new(&root), &held).then_some(digests),
        )
    })
    .await?
}

#[cfg(unix)]
fn shell_status_timeout(cutoff: Option<Instant>, now: Instant) -> Duration {
    let limit = Duration::from_secs(10);
    cutoff.map_or(limit, |deadline| {
        deadline.saturating_duration_since(now).min(limit)
    })
}

#[cfg(not(unix))]
pub(crate) async fn dirty_digests(root: String) -> anyhow::Result<Option<store::Digests>> {
    dirty_digests_until(root, None).await
}

#[cfg(not(unix))]
async fn dirty_digests_until(
    _root: String,
    cutoff: Option<Instant>,
) -> anyhow::Result<Option<store::Digests>> {
    check_settlement_cutoff(cutoff)?;
    Ok(None)
}

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn execution_id<'a>(data: &'a Map<String, Value>, request_id: Option<&'a str>) -> Option<&'a str> {
    data.get("verification_execution_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .or(request_id)
}

fn select_checkout<'a>(
    mutation_roots: &[Option<&'a Path>],
    literal_root: Option<&'a Path>,
    cwd_root: Option<&'a Path>,
) -> Option<&'a Path> {
    match mutation_roots.split_first() {
        Some((&Some(root), remaining)) if remaining.iter().all(|path| *path == Some(root)) => {
            Some(root)
        }
        Some(_) => None,
        None => literal_root.or(cwd_root),
    }
}

/// File scans keep their existing execution context. Do not start another read after expiry.
pub(crate) fn check_settlement_cutoff(cutoff: Option<Instant>) -> Result<(), TransactionError> {
    match cutoff {
        Some(cutoff) if Instant::now() >= cutoff => Err(TransactionError::DeadlinePassed),
        _ => Ok(()),
    }
}

impl store::Store<'_> {
    async fn transaction_until<T>(
        &self,
        cutoff: Option<Instant>,
        lock: Option<&dyn LockTarget>,
        work: impl AsyncFnOnce(&Transaction<'_>) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        check_settlement_cutoff(cutoff)?;
        match cutoff {
            Some(cutoff) => self.pool.transaction_until(cutoff.into(), lock, work).await,
            None => self.pool.transaction(lock, work).await,
        }
    }

    async fn read(&self) -> anyhow::Result<store::ScopedState> {
        self.read_until(None).await
    }

    async fn read_until(&self, cutoff: Option<Instant>) -> anyhow::Result<store::ScopedState> {
        let sql = "SELECT s.terminal_context, v.variables FROM sessions AS s
             LEFT JOIN session_variables AS v ON v.session_id = s.id
             WHERE s.id = $1 AND s.machine_id = $2 AND s.project_id = $3";
        let params: [&(dyn tokio_postgres::types::ToSql + Sync); 3] = [
            &self.session,
            &self.scope.machine_id,
            &self.scope.project_id,
        ];
        let row = match cutoff {
            Some(cutoff) => {
                self.transaction_until(Some(cutoff), None, async |txn| {
                    Ok(txn.query_opt(sql, &params).await?)
                })
                .await?
            }
            None => self.pool.get().await?.query_opt(sql, &params).await?,
        }
        .ok_or_else(|| anyhow::anyhow!("Shell receipt session is outside the admitted scope"))?;
        Ok(store::ScopedState {
            terminal: row.try_get::<_, Option<Value>>(0)?.unwrap_or_default(),
            variables: row.try_get::<_, Option<Value>>(1)?.unwrap_or_default(),
        })
    }

    async fn registered(&self, root: &str) -> anyhow::Result<bool> {
        self.registered_until(root, None).await
    }

    async fn registered_until(&self, root: &str, cutoff: Option<Instant>) -> anyhow::Result<bool> {
        let params: [&(dyn tokio_postgres::types::ToSql + Sync); 3] =
            [&self.scope.machine_id, &self.scope.project_id, &root];
        let row = match cutoff {
            Some(cutoff) => {
                self.transaction_until(Some(cutoff), None, async |txn| {
                    Ok(txn.query_one(HOLD_REGISTRATION, &params).await?)
                })
                .await?
            }
            None => {
                self.pool
                    .get()
                    .await?
                    .query_one(HOLD_REGISTRATION, &params)
                    .await?
            }
        };
        Ok(row.try_get(0)?)
    }
}
