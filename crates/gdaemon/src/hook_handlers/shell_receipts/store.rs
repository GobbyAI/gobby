use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    time::Instant,
};

use gobby_core::{
    postgres_pool::{Pool, Transaction},
    session_variables::{SessionVariableMutation, SessionVariableTransfer, mutate_in},
    shell_credit::COMPLETED_AT,
};
use gobby_sessions::{hook_rows::HookMutationScope, variables::full_layered_variables};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::{
    BackgroundReceipt, ShellCheckout, ShellEdits, ShellWriteLedger,
    checkout_calls::{CheckoutTries, lock_checkout, overlaps},
    credit,
    formatter_proof::FormatterStart,
    job_tree::{self, JobProcesses, JobTree},
    registration::HOLD_REGISTRATION,
    terminal_pid,
};

pub(super) type Digests = BTreeMap<String, Option<String>>;

pub(super) const CALLS: &str = "worktree_shell_calls";
pub(super) const SNAPSHOTS: &str = "claimed_shell_snapshots";
const OVERLAPS: &str = "worktree_shell_overlaps";
pub(super) const HASHES: &str = "task_edited_checkout_hashes";
const GIT_OPERATIONS: &str = "git_operation_ownership";

pub(super) fn waiting_trees(variables: &Value) -> BTreeMap<String, JobTree> {
    let mut candidates = BTreeMap::<String, Option<(String, JobTree)>>::new();
    let mut consider = |id: &str, entry: &Value| {
        let proof = entry
            .get("output_path")
            .and_then(Value::as_str)
            .filter(|path| Path::new(path).is_absolute())
            .map(str::to_owned)
            .zip(
                entry
                    .get("job_tree")
                    .and_then(|tree| serde_json::from_value(tree.clone()).ok()),
            );
        candidates
            .entry(id.to_owned())
            .and_modify(|prior| {
                if *prior != proof {
                    *prior = None;
                }
            })
            .or_insert(proof);
    };
    for key in [CALLS, SNAPSHOTS] {
        if let Some(entries) = variables.get(key).and_then(Value::as_object) {
            for (id, entry) in entries {
                if entry["output_path"].is_string()
                    || entry["pending_receipt"].as_bool() == Some(true)
                {
                    consider(id, entry);
                }
            }
        }
    }
    if let Some(entries) = variables.get(GIT_OPERATIONS).and_then(Value::as_object) {
        for entry in entries.values() {
            if entry["pending"].as_bool() == Some(true)
                && let Some(id) = entry["call_id"].as_str()
            {
                consider(id, entry);
            }
        }
    }
    candidates
        .into_iter()
        .filter_map(|(id, proof)| {
            let (_, tree) = proof?;
            (!id.is_empty()).then_some((id, tree))
        })
        .collect()
}

/// The stopped calls that wait on an output file, as `settle_ended_owner_calls` selects them in
/// `src/gobby/workflows/owner_end_settle.py`.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct StoppedCalls {
    pub(super) snapshots: Vec<String>,
    /// Each call's id, checkout root and registration.
    pub(super) shell: Vec<(String, String, Option<String>)>,
    pub(super) git: BTreeSet<String>,
}

pub(super) fn stopped_calls(variables: &Value, stopped: &BTreeSet<String>) -> StoppedCalls {
    let waiting = |key: &str| {
        variables
            .get(key)
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .filter(|(_, entry)| entry["output_path"].is_string())
    };
    StoppedCalls {
        snapshots: waiting(SNAPSHOTS)
            .filter(|(id, _)| stopped.contains(*id))
            .map(|(id, _)| id.clone())
            .collect(),
        shell: waiting(CALLS)
            .filter(|(id, _)| stopped.contains(*id))
            .filter_map(|(id, entry)| {
                let root = entry["root"].as_str()?.to_owned();
                Some((id.clone(), root, registration(entry)))
            })
            .collect(),
        git: waiting(GIT_OPERATIONS)
            .filter(|(_, entry)| entry["pending"].as_bool() == Some(true))
            .filter_map(|(_, entry)| entry["call_id"].as_str())
            .filter(|id| stopped.contains(*id))
            .map(str::to_owned)
            .collect(),
    }
}

/// The checkout root and registration of the call's shell entry.
pub(super) fn shell_entry(variables: &Value, call_id: &str) -> Option<(String, Option<String>)> {
    let entry = variables.get(CALLS)?.get(call_id)?;
    Some((entry["root"].as_str()?.to_owned(), registration(entry)))
}

pub(super) struct ScopedState {
    pub(super) terminal: Value,
    pub(super) variables: Value,
}

pub(super) struct Store<'a> {
    pub(super) pool: &'a Pool,
    pub(super) session: Uuid,
    pub(super) scope: HookMutationScope,
}

impl Store<'_> {
    pub(super) async fn stop_waiting(
        &self,
        processes: &impl JobProcesses,
        host_pid: u32,
    ) -> anyhow::Result<BTreeSet<String>> {
        let lock = SessionVariableMutation {
            session_id: self.session,
        };
        self.pool
            .transaction(Some(&lock), async |txn| {
                let Some(row) = txn
                    .query_opt(
                        "SELECT s.terminal_context, v.variables FROM sessions AS s
                 JOIN session_variables AS v ON v.session_id = s.id
                 WHERE s.id = $1 AND s.machine_id = $2 AND s.project_id = $3
                 FOR SHARE OF s, v",
                        &[
                            &self.session,
                            &self.scope.machine_id,
                            &self.scope.project_id,
                        ],
                    )
                    .await?
                else {
                    return Ok(BTreeSet::new());
                };
                let terminal = row.try_get::<_, Option<Value>>(0)?.unwrap_or_default();
                let variables = row.try_get::<_, Option<Value>>(1)?.unwrap_or_default();
                let trees = waiting_trees(&variables);
                if trees.is_empty() {
                    return Ok(BTreeSet::new());
                }
                // Run the bounded stop in this transaction's task. A detached blocking task
                // could keep signaling after cancellation releases the authorization locks.
                Ok(tokio::task::block_in_place(|| {
                    job_tree::stop(processes, terminal_pid(&terminal), host_pid, &trees)
                }))
            })
            .await
    }

    pub(super) fn current_root(state: &ScopedState, call_id: &str) -> Option<String> {
        state
            .variables
            .get(CALLS)?
            .get(call_id)?
            .get("root")?
            .as_str()
            .map(str::to_owned)
    }

    pub(super) fn current_registration(state: &ScopedState, call_id: &str) -> Option<String> {
        registration(state.variables.get(CALLS)?.get(call_id)?)
    }

    pub(super) async fn snapshot<L: ShellWriteLedger>(
        &self,
        ledger: &L,
        root: &str,
        call_id: &str,
    ) -> anyhow::Result<()> {
        self.pool
            .transaction(None, async |txn| {
                let claimed = self.claims(txn).await?;
                txn.acquire_lock(&SessionVariableMutation {
                    session_id: self.session,
                })
                .await?;
                self.require_scope(txn).await?;
                if claimed.is_empty() || !self.hold_registration(txn, root).await? {
                    return Ok(());
                }
                let checkout = self.checkout(root);
                let mut candidates = ledger.claimed_paths(txn, checkout, Some(&claimed)).await?;
                candidates.retain(|path, owned| {
                    claimed.contains(&owned.task_id)
                        && checkout_fingerprint(checkout.root, path)
                            .is_some_and(|actual| actual == owned.digest)
                });
                if candidates.is_empty() {
                    return Ok(());
                }
                mutate_in(txn, self.session, &[SNAPSHOTS], false, |variables| {
                    map_at(variables, SNAPSHOTS).insert(
                        call_id.into(),
                        json!({
                            "checkout_root": root,
                            "owned": candidates,
                            "output_path": null,
                        }),
                    );
                    ((), true)
                })
                .await?;
                Ok(())
            })
            .await
    }

    #[cfg(test)]
    pub(super) async fn register(
        &self,
        root: &str,
        call_id: &str,
        before: &Digests,
        binding: Binding,
        now: f64,
        formatter: Option<FormatterStart>,
    ) -> anyhow::Result<()> {
        self.register_until(root, call_id, before, binding, now, formatter, None)
            .await
    }

    #[allow(clippy::too_many_arguments, reason = "one registration's whole input")]
    pub(super) async fn register_until(
        &self,
        root: &str,
        call_id: &str,
        before: &Digests,
        binding: Binding,
        now: f64,
        formatter: Option<FormatterStart>,
        cutoff: Option<Instant>,
    ) -> anyhow::Result<()> {
        let tries = CheckoutTries::new(self.pool, cutoff);
        loop {
            let tried = tries.run(async |txn| {
                lock_checkout(txn, self.scope, root).await?;
                let peers = overlaps(txn, self.scope, self.session, root, now).await?;
                let lock = SessionVariableTransfer::new(
                    peers.keys().copied().chain(std::iter::once(self.session)),
                );
                txn.acquire_lock(&lock).await?;
                self.require_scope(txn).await?;
                if !self.hold_registration(txn, root).await? {
                    return Ok(());
                }
                let overlapped = self.mark_peers_overlapped(txn, peers, root, now).await?;
                let mut formatter = formatter.clone();
                if let Some(proof) = &mut formatter {
                    let variables = full_layered_variables(txn, self.session).await?;
                    proof.retain_current(&variables, root, binding.started_at);
                }
                mutate_in(txn, self.session, &[CALLS], false, |variables| {
                    let mut call = json!({
                        "root": root,
                        "started_at": now,
                        "attributable": binding.attributable,
                        "overlapped": overlapped,
                        "dirty": before,
                        "task_started_at": binding.started_at,
                        "registration": Uuid::new_v4().to_string(),
                    });
                    if let Some(formatter) = formatter {
                        call["formatter"] = json!(formatter);
                    }
                    let calls = map_at(variables, CALLS);
                    calls.retain(|_, call| call.get(COMPLETED_AT).is_some() || current(call, now));
                    calls.insert(call_id.into(), call);
                    ((), true)
                })
                .await?;
                Ok(())
            });
            if tried.await?.is_some() {
                return Ok(());
            }
        }
    }

    #[cfg(test)]
    pub(super) async fn defer(
        &self,
        call_id: &str,
        receipt: Option<&BackgroundReceipt>,
        job_tree: Option<&JobTree>,
    ) -> anyhow::Result<()> {
        self.defer_until(call_id, receipt, job_tree, None).await
    }

    pub(super) async fn defer_until(
        &self,
        call_id: &str,
        receipt: Option<&BackgroundReceipt>,
        job_tree: Option<&JobTree>,
        cutoff: Option<Instant>,
    ) -> anyhow::Result<()> {
        let lock = SessionVariableMutation {
            session_id: self.session,
        };
        self.transaction_until(cutoff, Some(&lock), async |txn| {
            self.require_scope(txn).await?;
            let root = txn
                .query_opt(
                    "SELECT variables -> 'worktree_shell_calls' -> $2::text ->> 'root'
                     FROM session_variables WHERE session_id = $1",
                    &[&self.session, &call_id],
                )
                .await?
                .and_then(|row| row.get::<_, Option<String>>(0));
            let Some(root) = root else {
                return Ok(());
            };
            if !self.hold_registration(txn, &root).await? {
                return Ok(());
            }
            mutate_in(txn, self.session, &[CALLS], false, |variables| {
                let Some(call) = variables
                    .get_mut(CALLS)
                    .and_then(|calls| calls.get_mut(call_id))
                    .and_then(Value::as_object_mut)
                else {
                    return ((), false);
                };
                let info = receipt_fields(receipt, job_tree);
                call.extend(info);
                call.insert(
                    "pending_receipt".into(),
                    json!(
                        receipt
                            .and_then(|receipt| receipt.output_path.as_ref())
                            .is_none()
                    ),
                );
                ((), true)
            })
            .await?;
            Ok(())
        })
        .await
    }

    /// Settles one registered call. `rerun` is the registration a settlement whose claim budget
    /// ran out read before its scan: the rerun records the edits unclaimed, and settles nothing
    /// once that receipt is gone or registered again.
    #[allow(clippy::too_many_arguments, reason = "one settlement's whole input")]
    pub(super) async fn settle_recorded<L: ShellWriteLedger>(
        &self,
        ledger: &L,
        root: &str,
        call_id: &str,
        after: Option<&Digests>,
        event: ShellEditTime,
        completion: Completion,
        rerun: Option<&str>,
    ) -> anyhow::Result<()> {
        let tries = CheckoutTries::new(self.pool, event.cutoff);
        loop {
            let tried = tries.run(async |txn| {
                lock_checkout(txn, self.scope, root).await?;
                let peers = overlaps(txn, self.scope, self.session, root, event.now).await?;
                let lock =
                    SessionVariableTransfer::new(peers.keys().copied().chain([self.session]));
                txn.acquire_lock(&lock).await?;
                self.require_scope(txn).await?;
                let registered = self.hold_registration(txn, root).await?;
                // A replay then finds the checkout gone and says that nothing is credited.
                anyhow::ensure!(
                    registered || completion != Completion::Reported,
                    "the checkout left the project during the settlement"
                );
                // Keep the registered receipt in flight until the scan is complete.
                let state = txn
                    .query_opt(
                        "SELECT variables -> 'worktree_shell_calls' -> $2::text
                 FROM session_variables WHERE session_id = $1",
                        &[&self.session, &call_id],
                    )
                    .await?
                    .and_then(|row| row.get::<_, Option<Value>>(0));
                let Some(call) = state.filter(|call| call["root"].as_str() == Some(root)) else {
                    return Ok(false);
                };
                if rerun.is_some_and(|token| registration(&call).as_deref() != Some(token)) {
                    return Ok(false);
                }
                // Pending/background calls can only be settled by a separate completion proof.
                if completion == Completion::Reported
                    && (call["pending_receipt"].as_bool() == Some(true)
                        || call["output_path"].is_string())
                {
                    return Ok(false);
                }
                let before: Option<Digests> = serde_json::from_value(call["dirty"].clone()).ok();
                anyhow::ensure!(
                    before.is_some() || completion != Completion::Reported,
                    "the call's first scan is unreadable"
                );
                // A stopped call never waits again: without a registered checkout and a readable
                // first scan it settles with nothing attributed.
                let after = after.filter(|_| registered && before.is_some());
                let before = before.unwrap_or_default();
                let peer_overlap = self
                    .mark_peers_overlapped(txn, peers, root, event.now)
                    .await?;
                let overlap = peer_overlap || call["overlapped"].as_bool() == Some(true);
                let checkout = self.checkout(root);
                let formatter = if let Some(proof) = call.get("formatter") {
                    let mut owned = serde_json::from_value::<FormatterStart>(proof.clone()).ok();
                    if let (Some(owned), Some(started)) =
                        (&mut owned, call["task_started_at"].as_f64())
                    {
                        let variables = full_layered_variables(txn, self.session).await?;
                        owned.retain_current(&variables, root, started);
                    } else {
                        owned = None;
                    }
                    Some(owned)
                } else {
                    None
                };
                let scope = [CALLS, SNAPSHOTS, OVERLAPS];
                let (settled, lost) = mutate_in(txn, self.session, &scope, false, |variables| {
                    let mut settled = settle(
                        &before,
                        after,
                        &overlap_paths(variables, root),
                        overlap,
                        call["attributable"].as_bool() == Some(true),
                        &BTreeSet::new(),
                    );
                    if let Some(owned) = formatter {
                        settled.attributable_paths.retain(|path| {
                            completion == Completion::Reported
                                && rerun.is_none()
                                && !settled.overlaps.contains(path)
                                && owned.as_ref().is_some_and(|proof| {
                                    proof
                                        .owned
                                        .get(path)
                                        .is_some_and(|digest| before.get(path) == Some(digest))
                                })
                        });
                    }
                    let attributable = &mut settled.attributable_paths;
                    let lost = credit::drop_changed(attributable, root, &call)
                        && !credit::leave_warning(variables, call_id);
                    let calls = map_at(variables, CALLS);
                    calls.remove(call_id);
                    if calls.is_empty() {
                        variables.insert(CALLS.into(), Value::Null);
                    }
                    let overlaps = map_at(variables, OVERLAPS);
                    if settled.overlaps.is_empty() {
                        overlaps.remove(root);
                    } else {
                        overlaps.insert(root.into(), json!(settled.overlaps));
                    }
                    if overlaps.is_empty() {
                        variables.insert(OVERLAPS.into(), Value::Null);
                    }
                    ((settled, lost), true)
                })
                .await?;
                if !settled.attributable_paths.is_empty() {
                    let held = ledger
                        .held_paths(txn, checkout, &settled.attributable_paths)
                        .await?;
                    let paths: BTreeSet<_> = settled
                        .attributable_paths
                        .difference(&held)
                        .cloned()
                        .collect();
                    if !paths.is_empty() {
                        ledger
                            .record(
                                txn,
                                ShellEdits {
                                    checkout,
                                    paths: &paths,
                                    task_started_at: call["task_started_at"].as_f64(),
                                    edited_at: event.edited_at,
                                    claim: rerun.is_none(),
                                    cutoff: event.cutoff,
                                },
                            )
                            .await?;
                    }
                }
                Ok(lost)
            });
            if let Some(lost) = tried.await? {
                if lost {
                    credit::log_uncredited(self.session, call_id, root);
                }
                return Ok(());
            }
        }
    }

    /// Answers the checkout of a settled call that lost the credit of a file.
    pub(super) async fn adopt_snapshot(
        &self,
        call_id: &str,
        receipt: Option<&BackgroundReceipt>,
        job_tree: Option<&JobTree>,
        completion: Completion,
        cutoff: Option<Instant>,
    ) -> anyhow::Result<Option<String>> {
        let deferred = receipt.is_some_and(|receipt| receipt.output_path.is_some());
        self.transaction_until(cutoff, None, async |txn| {
            let claimed = self.claims(txn).await?;
            txn.acquire_lock(&SessionVariableMutation {
                session_id: self.session,
            })
            .await?;
            self.require_scope(txn).await?;
            let entry = txn
                .query_opt(
                    "SELECT variables -> 'claimed_shell_snapshots' -> $2::text
                 FROM session_variables WHERE session_id = $1",
                    &[&self.session, &call_id],
                )
                .await?
                .and_then(|row| row.get::<_, Option<Value>>(0));
            let Some(root) = entry
                .as_ref()
                .and_then(|entry| entry["checkout_root"].as_str())
            else {
                return Ok(None);
            };
            let registered = self.hold_registration(txn, root).await?;
            let reported = completion == Completion::Reported;
            if !registered && reported && deferred {
                return Ok(None);
            }
            let completed_at = entry.as_ref().and_then(credit::completed_at);
            let lost = mutate_in(
                txn,
                self.session,
                &[SNAPSHOTS, HASHES, OVERLAPS],
                false,
                |variables| {
                    let overlaps = overlap_paths(variables, root);
                    let snapshots = map_at(variables, SNAPSHOTS);
                    let Some(mut snapshot) = snapshots
                        .remove(call_id)
                        .and_then(|entry| entry.as_object().cloned())
                    else {
                        return (Ok(false), false);
                    };
                    let mut owned: BTreeMap<String, OwnedPath> = snapshot
                        .remove("owned")
                        .and_then(|value| serde_json::from_value(value).ok())
                        .unwrap_or_default();
                    // The locked scan and the write are one observation of the claimed ledger.
                    // An unregistered checkout is never read.
                    let mut paths = BTreeMap::new();
                    for path in owned.keys().filter(|_| registered) {
                        if let Err(error) = super::check_settlement_cutoff(cutoff) {
                            return (Err(error), false);
                        }
                        if let Some(digest) = checkout_fingerprint(Path::new(root), path) {
                            paths.insert(path.clone(), digest);
                        }
                    }
                    if let Some(at) = completed_at {
                        paths.retain(|path, _| credit::unchanged_since(root, path, at));
                    }
                    let lost = paths.len() < owned.len() && (registered || reported);
                    let lost = !deferred && (lost || snapshot.contains_key(credit::LOST));
                    let adopted = adopt(&mut owned, &paths, &overlaps, &claimed);
                    if deferred {
                        snapshot.insert("owned".into(), json!(owned));
                        snapshot.extend(receipt_fields(receipt, job_tree));
                        snapshots.insert(call_id.into(), Value::Object(snapshot));
                    }
                    if snapshots.is_empty() {
                        variables.insert(SNAPSHOTS.into(), Value::Null);
                    }
                    for (task, digests) in adopted {
                        let hashes = map_at(variables, HASHES);
                        let task_hashes = map_at(hashes, &task);
                        let root_hashes = map_at(task_hashes, root);
                        root_hashes.extend(
                            digests
                                .into_iter()
                                .map(|(path, digest)| (path, json!(digest))),
                        );
                    }
                    (Ok(lost), true)
                },
            )
            .await??;
            Ok(lost.then(|| root.to_owned()))
        })
        .await
    }

    pub(super) fn checkout<'a>(&self, root: &'a str) -> ShellCheckout<'a> {
        ShellCheckout {
            scope: self.scope,
            session: self.session,
            root: Path::new(root),
        }
    }

    async fn claims(&self, txn: &Transaction<'_>) -> anyhow::Result<BTreeSet<String>> {
        let rows = txn
            .query(
                "SELECT id::text FROM tasks WHERE claimed_by_session_id = $1 AND project_id = $2
             AND closed_at IS NULL ORDER BY id FOR SHARE",
                &[&self.session, &self.scope.project_id],
            )
            .await?;
        Ok(rows.iter().map(|row| row.get(0)).collect())
    }

    pub(super) async fn require_scope(&self, txn: &Transaction<'_>) -> anyhow::Result<()> {
        // Status mutations lock session variables before taking the session row.
        anyhow::ensure!(
            self.lock_session_scope(txn, self.session).await?,
            "Shell receipt session is outside the admitted scope"
        );
        Ok(())
    }

    async fn lock_session_scope(
        &self,
        txn: &Transaction<'_>,
        session: Uuid,
    ) -> anyhow::Result<bool> {
        Ok(txn
            .query_opt(
                "SELECT id FROM sessions WHERE id = $1 AND machine_id = $2
                 AND project_id = $3 FOR SHARE",
                &[&session, &self.scope.machine_id, &self.scope.project_id],
            )
            .await?
            .is_some())
    }

    async fn hold_registration(&self, txn: &Transaction<'_>, root: &str) -> anyhow::Result<bool> {
        Ok(txn
            .query_one(
                HOLD_REGISTRATION,
                &[&self.scope.machine_id, &self.scope.project_id, &root],
            )
            .await?
            .try_get(0)?)
    }

    async fn mark_peers_overlapped(
        &self,
        txn: &Transaction<'_>,
        peers: BTreeMap<Uuid, Vec<String>>,
        root: &str,
        now: f64,
    ) -> anyhow::Result<bool> {
        let mut overlapped = false;
        for (peer, calls) in peers {
            // A candidate can move while the transfer waits. Hold its scope through the write.
            if self.lock_session_scope(txn, peer).await? {
                overlapped |= mark_overlapped(txn, peer, &calls, root, now).await?;
            }
        }
        Ok(overlapped)
    }
}

/// What proves a call ended.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Completion {
    /// The call's own result, which does not end a background call.
    Reported,
    /// The call's recorded job tree, stopped and empty, or its archived final result.
    JobsStopped,
}

#[derive(Clone, Copy)]
pub(super) struct ShellEditTime {
    pub(super) now: f64,
    pub(super) edited_at: f64,
    pub(super) cutoff: Option<Instant>,
}

/// The token a receipt got at registration, which no other registration of its call shares.
fn registration(call: &Value) -> Option<String> {
    call.get("registration")?.as_str().map(str::to_owned)
}

fn overlap_paths(variables: &Map<String, Value>, root: &str) -> BTreeSet<String> {
    variables
        .get(OVERLAPS)
        .and_then(|map| map.get(root))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

#[cfg(unix)]
pub(super) fn checkout_fingerprint(root: &Path, path: &str) -> Option<Option<String>> {
    use gobby_core::held_directory;

    let held = held_directory::open(root).ok()?;
    if root.canonicalize().ok().as_deref() != Some(root)
        || !held_directory::still_names(root, &held)
    {
        return None;
    }
    held_fingerprint(&held.into(), path)
}

#[cfg(unix)]
pub(crate) fn held_fingerprint(held: &std::os::fd::OwnedFd, path: &str) -> Option<Option<String>> {
    use std::{fs::File, io::Read, path::Component};

    use gobby_core::checkout_paths::{PathError, Target};
    use gobby_sessions::git_blob_sha1;
    use rustix::{
        fs::{Mode, OFlags, openat, readlinkat},
        io::Errno,
    };

    let path = Path::new(path);
    if path.as_os_str().is_empty()
        || !path
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
    {
        return None;
    }
    let (parent, name) = match Target::below(held, path).ok()?.parent() {
        Ok(target) => target,
        Err(PathError::Missing) => return Some(None),
        Err(_) => return None,
    };
    // Hash a leaf link's bytes without following it. Ancestors were opened without following links.
    match readlinkat(&parent, &name, Vec::new()) {
        Ok(target) => return Some(Some(git_blob_sha1(target.as_bytes()))),
        Err(Errno::NOENT) => return Some(None),
        Err(Errno::INVAL) => {}
        Err(_) => return None,
    }
    let mut file: File = match openat(
        &parent,
        &name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(file) => file.into(),
        Err(Errno::NOENT) => return Some(None),
        Err(_) => return None,
    };
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    Some(Some(git_blob_sha1(&bytes)))
}

#[cfg(not(unix))]
pub(super) fn checkout_fingerprint(_root: &Path, _path: &str) -> Option<Option<String>> {
    None
}

pub(super) fn map_at<'a>(
    variables: &'a mut Map<String, Value>,
    key: &str,
) -> &'a mut Map<String, Value> {
    let value = variables.entry(key).or_insert(Value::Null);
    if !value.is_object() {
        *value = Value::Object(Map::new());
    }
    value.as_object_mut().expect("normalized variable map")
}

fn receipt_fields(
    receipt: Option<&BackgroundReceipt>,
    job_tree: Option<&JobTree>,
) -> Map<String, Value> {
    Map::from_iter([
        (
            "output_path".into(),
            json!(receipt.and_then(|receipt| receipt.output_path.as_ref())),
        ),
        (
            "job_id".into(),
            json!(receipt.and_then(|receipt| receipt.job_id.as_ref())),
        ),
        ("job_tree".into(), json!(job_tree)),
    ])
}

/// Whether the call may still run. A completed one only waits for the credit of its files.
pub(super) fn current(call: &Value, now: f64) -> bool {
    call.is_object()
        && call.get(COMPLETED_AT).is_none()
        && is_fresh(
            call["started_at"].as_f64().unwrap_or_default(),
            now,
            call["pending_receipt"].as_bool() == Some(true),
            call["output_path"].is_string(),
        )
}

async fn mark_overlapped(
    txn: &Transaction<'_>,
    session_id: Uuid,
    call_ids: &[String],
    root: &str,
    now: f64,
) -> anyhow::Result<bool> {
    Ok(mutate_in(txn, session_id, &[CALLS], false, |variables| {
        let calls = map_at(variables, CALLS);
        let mut present = false;
        let mut changed = false;
        for call_id in call_ids {
            if let Some(entry) = calls.get_mut(call_id)
                && entry["root"].as_str() == Some(root)
                && current(entry, now)
            {
                present = true;
                if entry["overlapped"].as_bool() != Some(true) {
                    entry["overlapped"] = Value::Bool(true);
                    changed = true;
                }
            }
        }
        (present, changed)
    })
    .await?)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Binding {
    pub(super) started_at: f64,
    pub(super) attributable: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Begin {
    Ignore,
    SnapshotClaimed,
    Register(Binding),
}

pub(super) fn begin(
    has_checkout_and_call: bool,
    read_only: bool,
    binding: Option<Binding>,
    has_digest: bool,
) -> Begin {
    if !has_checkout_and_call || read_only {
        return Begin::Ignore;
    }
    match binding {
        None => Begin::SnapshotClaimed,
        Some(binding) if has_digest => Begin::Register(binding),
        Some(_) => Begin::Ignore,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Record {
    Ignore,
    Defer,
    Settle,
}

pub(super) fn record(
    has_worktree_call: bool,
    verification_pending: bool,
    receipt: Option<&BackgroundReceipt>,
) -> Record {
    if !has_worktree_call {
        Record::Ignore
    } else if verification_pending || receipt.is_some() {
        Record::Defer
    } else {
        Record::Settle
    }
}

pub(super) fn is_fresh(started_at: f64, now: f64, pending_receipt: bool, has_output: bool) -> bool {
    const FOREGROUND_LEASE_SECONDS: f64 = 600.0;
    pending_receipt || has_output || now - started_at < FOREGROUND_LEASE_SECONDS
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Settled {
    pub(super) changed: BTreeSet<String>,
    pub(super) overlaps: BTreeSet<String>,
    pub(super) attributable_paths: BTreeSet<String>,
}

pub(super) fn settle(
    before: &Digests,
    after: Option<&Digests>,
    overlaps: &BTreeSet<String>,
    overlapped: bool,
    attributable: bool,
    held_elsewhere: &BTreeSet<String>,
) -> Settled {
    let Some(after) = after else {
        return Settled {
            changed: BTreeSet::new(),
            overlaps: overlaps.clone(),
            attributable_paths: BTreeSet::new(),
        };
    };
    let changed: BTreeSet<_> = before
        .keys()
        .chain(after.keys())
        .filter(|path| before.get(*path) != after.get(*path))
        .cloned()
        .collect();
    let mut overlaps = overlaps.clone();
    if overlapped {
        overlaps.extend(changed.iter().cloned());
    }
    overlaps.retain(|path| after.contains_key(path));
    let attributable_paths = if attributable && !overlapped {
        changed.difference(held_elsewhere).cloned().collect()
    } else {
        BTreeSet::new()
    };
    Settled {
        changed,
        overlaps,
        attributable_paths,
    }
}

#[derive(Clone, Debug, serde::Deserialize, PartialEq, Eq, serde::Serialize)]
pub struct OwnedPath {
    pub task_id: String,
    pub digest: Option<String>,
}

pub(super) fn adopt(
    owned: &mut BTreeMap<String, OwnedPath>,
    observed: &Digests,
    overlaps: &BTreeSet<String>,
    claimed: &BTreeSet<String>,
) -> BTreeMap<String, Digests> {
    let mut applied = BTreeMap::<String, Digests>::new();
    for (path, state) in owned {
        let Some(digest) = observed.get(path) else {
            continue;
        };
        if state.digest != *digest && claimed.contains(&state.task_id) && !overlaps.contains(path) {
            applied
                .entry(state.task_id.clone())
                .or_default()
                .insert(path.clone(), digest.clone());
        }
        state.digest.clone_from(digest);
    }
    applied
}
