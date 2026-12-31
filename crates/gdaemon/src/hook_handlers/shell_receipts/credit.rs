//! Completed calls whose files still wait for their credit (#27453).
//!
//! A credit that fails leaves the call's stored entry with the time the call was completed. The
//! hook stays queued, and its replay credits the files as they were at that time.

use std::{collections::BTreeSet, path::Path, time::Instant};

use gobby_core::{
    session_variables::{SessionVariableMutation, mutate_in},
    shell_credit::{COMPLETED_AT, ShellCredit, UNCREDITED},
};
use gobby_workflows::event::HookEvent;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::{
    ShellReceiptOwner, ShellWriteLedger, event_call_id, now,
    store::{CALLS, SNAPSHOTS, Store, map_at},
};

/// On a snapshot whose shell entry already lost the credit of a file.
pub(super) const LOST: &str = "credit_lost";

/// The credit of the call's stored entries. An ended one ends both.
pub(super) fn stored(variables: &Value, call_id: &str) -> ShellCredit {
    let now = now();
    let [call, snapshot] = [CALLS, SNAPSHOTS].map(|name| {
        variables
            .get(name)
            .and_then(|entries| entries.get(call_id))
            .map_or(ShellCredit::Open, |entry| ShellCredit::of(entry, now))
    });
    if call == ShellCredit::Ended || snapshot == ShellCredit::Open {
        call
    } else {
        snapshot
    }
}

pub(super) fn completed_at(entry: &Value) -> Option<f64> {
    entry.get(COMPLETED_AT)?.as_f64()
}

/// Takes the files that changed after `call` was completed out of its credit, and answers whether
/// there were any.
pub(super) fn drop_changed(paths: &mut BTreeSet<String>, root: &str, call: &Value) -> bool {
    let held = paths.len();
    if let Some(at) = completed_at(call) {
        paths.retain(|path| unchanged_since(root, path, at));
    }
    paths.len() < held
}

/// Leaves the one line about a lost credit to the call's snapshot, which settles after its shell
/// entry. Answers false for a call without a snapshot.
pub(super) fn leave_warning(variables: &mut Map<String, Value>, call_id: &str) -> bool {
    let Some(Value::Object(snapshot)) = variables
        .get_mut(SNAPSHOTS)
        .and_then(|snapshots| snapshots.get_mut(call_id))
    else {
        return false;
    };
    snapshot.insert(LOST.into(), json!(true));
    true
}

/// Whether the file is still as it was at `at`. A missing file cannot show that.
pub(super) fn unchanged_since(root: &str, path: &str, at: f64) -> bool {
    std::fs::symlink_metadata(Path::new(root).join(path))
        .and_then(|file| file.modified())
        .is_ok_and(|time| {
            time.duration_since(std::time::UNIX_EPOCH)
                .is_ok_and(|time| time.as_secs_f64() <= at)
        })
}

/// Never logs the command or a file.
pub(super) fn log_uncredited(session: Uuid, call_id: &str, root: &str) {
    tracing::warn!(session_id = %session, call_id, checkout = ?root, "{UNCREDITED}");
}

/// Says why a formatter call keeps no credit. Never logs the command or a file.
pub(super) fn log_formatter(session: Uuid, reason: &'static str) {
    tracing::info!(session_id = %session, reason, "Formatter call keeps no edit credit");
}

impl Store<'_> {
    /// Keeps the completion time on the entries of a completed call. A later failure keeps the
    /// first time, and a background job has not completed.
    async fn mark_owed(&self, call_id: &str, deadline: Instant) -> anyhow::Result<()> {
        let lock = SessionVariableMutation {
            session_id: self.session,
        };
        self.transaction_until(Some(deadline), Some(&lock), async |txn| {
            self.require_scope(txn).await?;
            mutate_in(txn, self.session, &[CALLS, SNAPSHOTS], false, |variables| {
                let mut marked = false;
                for name in [CALLS, SNAPSHOTS] {
                    if let Some(Value::Object(entry)) = variables
                        .get_mut(name)
                        .and_then(|entries| entries.get_mut(call_id))
                        && !entry.contains_key(COMPLETED_AT)
                        && entry.get("pending_receipt") != Some(&Value::Bool(true))
                        && !entry.get("output_path").is_some_and(Value::is_string)
                    {
                        entry.insert(COMPLETED_AT.into(), json!(now()));
                        marked = true;
                    }
                }
                ((), marked)
            })
            .await?;
            Ok(())
        })
        .await
    }

    async fn drop_snapshot(&self, call_id: &str, cutoff: Option<Instant>) -> anyhow::Result<()> {
        let lock = SessionVariableMutation {
            session_id: self.session,
        };
        self.transaction_until(cutoff, Some(&lock), async |txn| {
            self.require_scope(txn).await?;
            mutate_in(txn, self.session, &[SNAPSHOTS], false, |variables| {
                let snapshots = map_at(variables, SNAPSHOTS);
                let dropped = snapshots.remove(call_id).is_some();
                if snapshots.is_empty() {
                    variables.insert(SNAPSHOTS.into(), Value::Null);
                }
                ((), dropped)
            })
            .await?;
            Ok(())
        })
        .await
    }
}

impl<L: ShellWriteLedger> ShellReceiptOwner<L> {
    pub(crate) async fn mark_credit_owed(
        &self,
        session: Uuid,
        event: &HookEvent,
        deadline: Instant,
    ) -> anyhow::Result<()> {
        let (Some(store), Some(call_id)) = (self.store(session), event_call_id(event)) else {
            return Ok(());
        };
        store.mark_owed(call_id, deadline).await
    }

    /// Ends the credit of a completed call whose hook was archived. A call without a completion
    /// time is left alone.
    pub(crate) async fn end_archived_credit(
        &self,
        session: Uuid,
        variables: &Value,
        event: &HookEvent,
    ) -> anyhow::Result<()> {
        match event_call_id(event) {
            Some(call_id) if stored(variables, call_id) != ShellCredit::Open => {
                self.end_credit(session, variables, call_id).await
            }
            _ => Ok(()),
        }
    }

    /// Drops the call's entries with nothing credited, and says so once.
    pub(super) async fn end_credit(
        &self,
        session: Uuid,
        variables: &Value,
        call_id: &str,
    ) -> anyhow::Result<()> {
        self.settle_archived(session, variables, call_id).await?;
        if let Some(store) = self.store(session) {
            store.drop_snapshot(call_id, self.cutoff).await?;
        }
        let root = |name: &str, key: &str| variables[name][call_id][key].as_str();
        let root = root(CALLS, "root").or_else(|| root(SNAPSHOTS, "checkout_root"));
        log_uncredited(session, call_id, root.unwrap_or_default());
        Ok(())
    }
}
