use std::collections::{BTreeMap, BTreeSet};

use gobby_core::postgres_pool::Pool;
use gobby_sessions::hook_rows::HookMutationScope;
use uuid::Uuid;

use super::{BackgroundReceipt, job_tree::JobTree};

pub(super) type Digests = BTreeMap<String, Option<String>>;

pub(super) struct Store<'a> {
    pub(super) pool: &'a Pool,
    pub(super) session: Uuid,
    pub(super) scope: HookMutationScope,
}

impl Store<'_> {
    pub(super) async fn register(
        &self,
        _root: &str,
        _call_id: &str,
        _before: &Digests,
        _binding: Binding,
        _now: f64,
    ) -> anyhow::Result<()> {
        let _ = (self.pool, self.session, self.scope);
        Ok(())
    }

    pub(super) async fn defer(
        &self,
        _call_id: &str,
        _receipt: Option<&BackgroundReceipt>,
        _job_tree: Option<&JobTree>,
    ) -> anyhow::Result<()> {
        Ok(())
    }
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
    _has_checkout_and_call: bool,
    _read_only: bool,
    _binding: Option<Binding>,
    _has_digest: bool,
) -> Begin {
    Begin::Ignore
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Record {
    Ignore,
    Defer,
    Settle,
}

pub(super) fn record(
    _has_worktree_call: bool,
    _verification_pending: bool,
    _receipt: Option<&BackgroundReceipt>,
) -> Record {
    Record::Ignore
}

pub(super) fn is_fresh(
    _started_at: f64,
    _now: f64,
    _pending_receipt: bool,
    _has_output: bool,
) -> bool {
    false
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Settled {
    pub(super) changed: BTreeSet<String>,
    pub(super) overlaps: BTreeSet<String>,
    pub(super) attributable_paths: BTreeSet<String>,
}

pub(super) fn settle(
    _before: &Digests,
    _after: Option<&Digests>,
    _overlaps: &BTreeSet<String>,
    _overlapped: bool,
    _attributable: bool,
    _held_elsewhere: &BTreeSet<String>,
) -> Settled {
    Settled {
        changed: BTreeSet::new(),
        overlaps: BTreeSet::new(),
        attributable_paths: BTreeSet::new(),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct OwnedPath {
    pub(super) task_id: String,
    pub(super) digest: Option<String>,
}

pub(super) fn adopt(
    _owned: &mut BTreeMap<String, OwnedPath>,
    _observed: &Digests,
    _overlaps: &BTreeSet<String>,
    _claimed: &BTreeSet<String>,
) -> BTreeMap<String, Digests> {
    BTreeMap::new()
}
