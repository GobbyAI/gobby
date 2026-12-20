//! The dormant native Tasks candidate assembly: the claim and create candidates over the
//! daemon's session activity, frame publisher, checkout probe and live configuration. Nothing in
//! serve calls it until Tasks activation.

use std::sync::Arc;

use gobby_core::family::{ConfigEpoch, Extensions, FamilyContext};
use gobby_core::postgres_pool::Pool;
use gobby_tasks::mcp::{
    Fragment, Slot, claim_candidate_fragments, create_candidate_fragment, write_fragments,
};
use tokio::sync::watch;
use uuid::Uuid;

/// The candidates' late-bound seams, shared through the serve bag.
pub struct TaskCandidateSeams {
    config: watch::Sender<ConfigEpoch>,
}

impl TaskCandidateSeams {
    /// A receiver of the configuration epoch the candidates read.
    pub fn subscribe_config(&self) -> watch::Receiver<ConfigEpoch> {
        self.config.subscribe()
    }
}

/// The write fragments with the create and claim candidates in place of the waiting
/// `create_task`.
pub fn task_write_fragments(
    pool: Arc<Pool>,
    current_machine: Uuid,
    services: &mut Extensions,
) -> Vec<Fragment> {
    let (config, receiver) = watch::channel(ConfigEpoch::unpublished());
    services.insert_shared(Arc::new(TaskCandidateSeams { config }));
    let mut fragments: Vec<Fragment> = write_fragments(Arc::clone(&pool))
        .into_iter()
        .filter(|fragment| fragment.slot != Slot::TasksCrud)
        .collect();
    fragments.push(create_candidate_fragment(
        Arc::clone(&pool),
        current_machine,
        receiver,
        None,
        None,
    ));
    fragments.extend(claim_candidate_fragments(
        pool,
        current_machine,
        None,
        None,
        None,
    ));
    fragments
}

/// Binds the candidates' seams to the daemon's start context.
pub fn bind_task_candidates(_context: &FamilyContext) {}
