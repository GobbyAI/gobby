//! The six ordinary lifecycle observers, the turn-prompt capture, the task-binding cleanup, the
//! claimed-task reconcile, the task-claim tracking and the found-work capture
//! (workflows/observer_dispatch.py:34-191),
//! ported as functions over the read seam, the event and the variable snapshot.
//!
//! Each observer returns the variables it assigns. `Changed` is a write-set: it holds every
//! key the Python observer assigns, including an assignment of the value already held, not a
//! diff against the snapshot. The task-binding cleanup and the claimed-task reconcile are the
//! exceptions: the cleanup writes the store through the seam and assigns its re-read, and both
//! assign only what differs from the held value. Each observer gates on its
//! own event types, so dispatching a kind for an event its Python observer does not run on is
//! `Unchanged`; the claimed-task reconcile and the task-claim tracking have no gate of their own
//! and rely on the dispatch's.
//!
//! The task-claim tracking (observers.py:119-289) returns `ClaimObserved` once it resolves a
//! claimed task, carrying that task's id with its write-set.

mod claimed_tasks;
mod commit;
mod context;
mod extra_skills;
mod found_work;
mod handoff_epoch;
mod hub_reads;
mod interrupt;
mod mcp;
pub(crate) mod mcp_skills;
mod plan;
mod plan_markers;
mod reads;
pub mod task_bindings;
mod task_claim;
mod terminal;
mod turn_prompt;
mod values;
pub(super) use claimed_tasks::arm_time;
pub(in crate::engine) use commit::{commit_link_succeeded, shell_command};
pub(in crate::engine) use task_claim::{
    MalformedLiveStarts, RELEASE_KEYS, normalize_task_edited_path, release_session_dirty_files,
    target_task_id_for_ref, task_edited_files,
};

use std::sync::Arc;

use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::event::HookEvent;

use super::native_driver::PassRunner;

pub(crate) use extra_skills::skill_state;
pub use extra_skills::tdd_skill_from_config;
pub use hub_reads::HubObserverReads;
pub use reads::{
    ClaimRepair, ContextConfig, ObserverRead, ObserverReads, Read, SessionRow, TaskLink, TaskRow,
    VariableMutator,
};
pub use task_claim::normalize_task_checkout_root;

/// The observer dispatch kinds: the six ordinary observers and the dispatcher's other five.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ObservationKind {
    Interrupt,
    Terminal,
    Plan,
    Context,
    Commit,
    Mcp,
    TurnPrompt,
    TaskBindings,
    ClaimedTasks,
    TaskClaim,
    FoundWork,
}

/// One observer's outcome. `Failed` is an ordinary observer failure: the dispatch records it
/// and continues (observer_dispatch.py:81-89). `Deadline` is a database deadline or
/// cancellation, which Python re-raises (:79-80); the read seam has no deadline outcome, so the
/// native observers never return it. `FailedAfter` is an ordinary failure raised after the
/// observer had already written these variables in place, which the dispatch keeps
/// (observer_dispatch.py:71-89).
///
/// `ClaimObserved` is the task-claim tracking's outcome once it resolves a claimed task: the
/// variables it assigns, possibly none, and that task's id, which Python carries in
/// `event.metadata["_observed_claim_task_id"]` (workflows/observers.py:254-256) to the
/// persistence fence (workflows/hooks.py:849, state_manager.py:545-567). It is also returned,
/// with no variables, when the by-id re-read of that task raised after the id was observed
/// (observers.py:256, then :263): the raise wrote nothing, and Python's dispatch keeps the id
/// (observer_dispatch.py:71-89). Python also records a failure name there, which only the
/// Stop-time reconcile reads (hooks.py:696-699), and never for this observer.
#[derive(Debug, Clone, PartialEq)]
pub enum ObserverResult {
    Changed(Map<String, Value>),
    ClaimObserved {
        delta: Map<String, Value>,
        task_id: String,
    },
    Unchanged,
    Failed,
    FailedAfter(Map<String, Value>),
    Deadline,
}

pub trait Observers: Send + Sync {
    fn observe<'a>(
        &'a self,
        kind: ObservationKind,
        event: &'a HookEvent,
        variables: &'a Map<String, Value>,
        session_id: Option<Uuid>,
    ) -> BoxFut<'a, ObserverResult>;

    /// Run the commit observer with access to this delivery's checkout.
    fn observe_commit<'a>(
        &'a self,
        event: &'a HookEvent,
        variables: &'a Map<String, Value>,
        session_id: Option<Uuid>,
        _pass: &'a mut dyn PassRunner,
    ) -> BoxFut<'a, ObserverResult> {
        self.observe(ObservationKind::Commit, event, variables, session_id)
    }

    /// The declared TDD skill name (`ObserverReads::tdd_skill`); None when none is declared.
    fn tdd_skill(&self) -> Option<String> {
        None
    }
}

/// The native observers over an injected read seam.
pub struct NativeObservers {
    reads: Arc<dyn ObserverReads>,
}

impl NativeObservers {
    pub fn new(reads: Arc<dyn ObserverReads>) -> Self {
        Self { reads }
    }
}

impl Observers for NativeObservers {
    fn observe<'a>(
        &'a self,
        kind: ObservationKind,
        event: &'a HookEvent,
        variables: &'a Map<String, Value>,
        session_id: Option<Uuid>,
    ) -> BoxFut<'a, ObserverResult> {
        Box::pin(async move {
            // Observers read and write session state only under the verified driver id (ruling
            // S2). Python persists nothing when its session id is empty (workflows/hooks.py:302,
            // :838); here no observer runs, so no read is made either.
            let Some(session_id) = session_id else {
                return ObserverResult::Unchanged;
            };
            let reads = self.reads.as_ref();
            match kind {
                ObservationKind::Interrupt => {
                    interrupt::observe(reads, event, variables, session_id).await
                }
                ObservationKind::Terminal => {
                    terminal::observe(reads, event, variables, session_id).await
                }
                ObservationKind::Plan => plan::observe(reads, event, variables, session_id).await,
                ObservationKind::Context => {
                    context::observe(reads, event, variables, session_id).await
                }
                ObservationKind::Commit => commit::observe(event, variables, |_| None),
                ObservationKind::Mcp => mcp::observe(event, variables),
                ObservationKind::TurnPrompt => turn_prompt::observe(event),
                ObservationKind::TaskBindings => {
                    task_bindings::observe(reads, event, variables, session_id).await
                }
                ObservationKind::ClaimedTasks => {
                    claimed_tasks::observe(reads, variables, session_id).await
                }
                ObservationKind::FoundWork => found_work::observe(event, variables),
                ObservationKind::TaskClaim => {
                    task_claim::observe(reads, event, variables, session_id).await
                }
            }
        })
    }

    fn observe_commit<'a>(
        &'a self,
        event: &'a HookEvent,
        variables: &'a Map<String, Value>,
        session_id: Option<Uuid>,
        pass: &'a mut dyn PassRunner,
    ) -> BoxFut<'a, ObserverResult> {
        Box::pin(async move {
            if session_id.is_some() {
                commit::observe(event, variables, |cwd| pass.authored_merge_head(cwd))
            } else {
                ObserverResult::Unchanged
            }
        })
    }

    fn tdd_skill(&self) -> Option<String> {
        self.reads.tdd_skill()
    }
}
