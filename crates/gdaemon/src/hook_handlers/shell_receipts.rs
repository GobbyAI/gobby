use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    path::{Path, PathBuf},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use gobby_core::{
    deployment::resolve_links,
    postgres_pool::{Pool, Transaction},
    process_identity::{process_birth_identity, process_matches_record},
};
use gobby_sessions::hook_rows::HookMutationScope;
use gobby_workflows::{
    event::HookEvent,
    evidence::receipt::{BackgroundReceipt, background_receipt},
    normalize::literal_shell_workdir,
};
use serde_json::{Map, Value};
use uuid::Uuid;

mod job_tree;
mod registration;
mod store;

#[cfg(test)]
mod tests;

pub use job_tree::JobTree;
pub(crate) use registration::HOLD_REGISTRATION;
pub use store::OwnedPath;
#[cfg(unix)]
pub(crate) use store::held_fingerprint;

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
}

/// Access the existing task edit ledger inside the shell receipt transaction.
pub trait ShellWriteLedger: Send + Sync {
    fn claimed_paths(
        &self,
        txn: &Transaction<'_>,
        checkout: ShellCheckout<'_>,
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
}

impl<L: ShellWriteLedger> ShellReceiptOwner<L> {
    pub fn new(pool: Arc<Pool>, ledger: L, scope: HookMutationScope, local_machine: Uuid) -> Self {
        Self {
            pool,
            ledger,
            scope,
            local_machine,
        }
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
        let input = CheckoutInput::from_event(event);
        let Some(root) = tokio::task::spawn_blocking(move || input.root()).await? else {
            return Ok(());
        };
        if !store.registered(&root).await? {
            return Ok(());
        }
        let binding = binding(event, call_id, &root, &state.variables);
        let before = if binding.is_some() {
            dirty_digests(root.clone()).await?
        } else {
            None
        };
        match store::begin(true, false, binding, before.is_some()) {
            store::Begin::Ignore => Ok(()),
            store::Begin::SnapshotClaimed => store.snapshot(&self.ledger, &root, call_id).await,
            store::Begin::Register(binding) => {
                let before = before
                    .as_ref()
                    .expect("the register decision requires digests");
                store.register(&root, call_id, before, binding, now()).await
            }
        }
    }

    pub async fn receipt_job_tree(
        &self,
        event: &HookEvent,
        session: &Uuid,
    ) -> anyhow::Result<Option<JobTree>> {
        let (Some(store), Some(output)) = (
            self.store(*session),
            event_receipt(event).and_then(|receipt| receipt.output_path),
        ) else {
            return Ok(None);
        };
        let terminal = store.read().await?.terminal;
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

    pub async fn record_worktree_shell_writes(
        &self,
        event: &HookEvent,
        session: &Uuid,
        job_tree: Option<&JobTree>,
    ) -> anyhow::Result<()> {
        let (Some(store), Some(call_id)) = (self.store(*session), event_call_id(event)) else {
            return Ok(());
        };
        let state = store.read().await?;
        let root = store::Store::current_root(&state, call_id);
        let receipt = event_receipt(event);
        let pending = event
            .data
            .get("_verification_pending")
            .and_then(Value::as_bool)
            == Some(true);
        match (
            store::record(root.is_some(), pending, receipt.as_ref()),
            root,
        ) {
            (store::Record::Defer, Some(_)) => {
                store.defer(call_id, receipt.as_ref(), job_tree).await
            }
            (store::Record::Settle, Some(root)) if store.registered(&root).await? => {
                let after = dirty_digests(root.clone()).await?;
                let edited_at = event.timestamp.unix_timestamp_nanos() as f64 / 1_000_000_000.0;
                store
                    .settle_recorded(
                        &self.ledger,
                        &root,
                        call_id,
                        after.as_ref(),
                        store::ShellEditTime {
                            now: now(),
                            edited_at,
                        },
                    )
                    .await
            }
            _ => Ok(()),
        }
    }

    pub async fn adopt_shell_writes(
        &self,
        event: &HookEvent,
        session: &Uuid,
        job_tree: Option<&JobTree>,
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
        store
            .adopt_snapshot(call_id, event_receipt(event).as_ref(), job_tree)
            .await
    }

    /// Return only IDs backed by a stored, verified job tree that is now empty.
    /// The composer must admit terminal identity and restrict authorship of stored proof
    /// before enabling this effect. On macOS the final birth read cannot pin a numeric PID
    /// through the signal syscall.
    pub async fn settle_graceful_owner(&self, session: &Uuid) -> anyhow::Result<BTreeSet<String>> {
        let Some(store) = self.store(*session) else {
            return Ok(BTreeSet::new());
        };
        store
            .stop_waiting(&job_tree::HostJobProcesses, std::process::id())
            .await
    }
}

fn event_call_id(event: &HookEvent) -> Option<&str> {
    execution_id(&event.data, event.lifecycle.request_id.as_deref())
}

fn event_receipt(event: &HookEvent) -> Option<BackgroundReceipt> {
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
) -> Option<store::Binding> {
    let calls = variables.get("task_tool_bindings")?.as_object()?;
    let key = format!("{}:{call_id}", event.source.as_str());
    let call = match calls.get(&key) {
        Some(call) => call,
        None => {
            let mut matches = calls.values().filter(|call| {
                call["aliases"]
                    .as_array()
                    .is_some_and(|aliases| aliases.iter().any(|alias| alias.as_str() == Some(&key)))
            });
            let call = matches.next()?;
            if matches.next().is_some() {
                return None;
            }
            call
        }
    };
    let started_at = call.get("started_at")?.as_f64()?;
    let task = call.get("checkout_tasks")?.get(root)?;
    let attributable = task.as_str().is_some_and(|task| {
        variables
            .get("claimed_tasks")
            .and_then(|claims| claims.get(task))
            .is_some()
    });
    Some(store::Binding {
        started_at,
        attributable,
    })
}

struct CheckoutInput {
    mutations: Option<Vec<Option<PathBuf>>>,
    literal: Option<PathBuf>,
    cwd: Option<PathBuf>,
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
        let literal = tool
            .and_then(|tool| tool.get("command").or_else(|| tool.get("cmd")))
            .and_then(Value::as_str)
            .and_then(literal_shell_workdir)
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
        }
    }

    fn root(self) -> Option<String> {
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
        root.into_os_string().into_string().ok()
    }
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
    let Ok(checkout) = gobby_core::git_checkout::Checkout::open(Path::new(&root)).await else {
        return Ok(None);
    };
    let Ok((held, paths)) = checkout.dirty_paths().await else {
        return Ok(None);
    };
    Ok(tokio::task::spawn_blocking(move || {
        let fd = std::os::fd::OwnedFd::from(held.try_clone().ok()?);
        let digests = paths
            .into_iter()
            .map(|path| {
                let digest = store::held_fingerprint(&fd, &path)?;
                Some((path, digest))
            })
            .collect::<Option<_>>()?;
        gobby_core::held_directory::still_names(Path::new(&root), &held).then_some(digests)
    })
    .await?)
}

#[cfg(not(unix))]
pub(crate) async fn dirty_digests(_root: String) -> anyhow::Result<Option<store::Digests>> {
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
