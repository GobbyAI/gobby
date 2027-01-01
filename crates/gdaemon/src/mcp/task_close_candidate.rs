//! Daemon ports for the dormant close MCP descriptors.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gobby_agents::messaging::mailbox::store_without_wake_fenced;
use gobby_codeindex::jobs::trigger::EditTrigger;
use gobby_core::config::landing_worktree_limits::CheckoutExpiryOwner;
use gobby_core::daemon_git::DaemonGit;
use gobby_core::family::{ConfigEpoch, FramePublisher};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_tasks::close::envelope::ForeignClosePaths;
use gobby_tasks::closure::ClosureEvaluator;
use gobby_tasks::landing::{LandCandidateServices, LandedIndex, LandingMessages, MessageNotStored};
use gobby_tasks::mcp::{
    CloseCandidateServices, Fragment, attestation_fragment, close_candidate_fragments_with_probe,
    commit_link_candidate_fragments, land_commit_candidate_fragments,
    landing_freeze_candidate_fragments,
};
use gobby_workflows::engine::FactReads;
use gobby_workflows::seams::admission::DefinitionAdmission;
use uuid::Uuid;

use crate::front_door::hook_execution::UnboundCheckoutBackend;
use crate::hook_fact_reads::HookFactReads;
use crate::lifecycle::worker_ops::WorkerOps;
use crate::task_checkout_probe::GitCheckoutProbe;

mod landed_index;

struct LocalOwnership {
    pool: Arc<Pool>,
    machine: Uuid,
}

impl ForeignClosePaths for LocalOwnership {
    fn foreign_dirty<'a>(
        &'a self,
        owner: &'a str,
        project: &'a str,
        checkout: &'a Path,
        dirty: &'a BTreeSet<String>,
    ) -> BoxFut<'a, Option<BTreeSet<String>>> {
        Box::pin(async move {
            let deadline = Instant::now() + Duration::from_secs(3);
            let reads = HookFactReads::new(
                Arc::clone(&self.pool),
                EpochScope::Local,
                project.parse().ok()?,
                owner.parse().ok()?,
                Some(self.machine),
                deadline,
                || UnboundCheckoutBackend,
            );
            let owners = reads
                .live_path_owners(checkout.to_str()?, owner, Some(dirty))
                .await
                .ok()?;
            Some(
                dirty
                    .iter()
                    .filter(|path| {
                        owners.keys().any(|held| {
                            held == "."
                                || Path::new(path).starts_with(held)
                                || Path::new(held).starts_with(path)
                        })
                    })
                    .cloned()
                    .collect(),
            )
        })
    }
}

/// Assemble the local close candidate for an explicit registry composition.
pub fn fragments(
    pool: Arc<Pool>,
    machine: Uuid,
    evaluator: Arc<dyn ClosureEvaluator>,
    publisher: Option<Arc<dyn FramePublisher>>,
) -> Vec<Fragment> {
    let ownership = Arc::new(LocalOwnership {
        pool: Arc::clone(&pool),
        machine,
    });
    let probe = Arc::new(GitCheckoutProbe::new(
        Arc::clone(&pool),
        DaemonGit::new(),
        machine,
    ));
    let mut fragments = close_candidate_fragments_with_probe(
        Arc::clone(&pool),
        CloseCandidateServices {
            machine,
            evaluator,
            ownership,
            admission: Arc::new(DefinitionAdmission),
            publisher,
        },
        Some(probe),
    );
    fragments.extend(commit_link_candidate_fragments(
        Arc::clone(&pool),
        machine.to_string(),
    ));
    fragments.push(attestation_fragment(pool));
    fragments
}

/// Assemble the landing fragment with its local mailbox. The caller owns backend selection.
pub fn landing_fragments(
    pool: Arc<Pool>,
    machine: Uuid,
    git: Arc<DaemonGit>,
    config: tokio::sync::watch::Receiver<ConfigEpoch>,
    evaluator: Arc<dyn ClosureEvaluator>,
    index: Arc<dyn LandedIndex>,
    publisher: Option<Arc<dyn FramePublisher>>,
) -> Vec<Fragment> {
    let messages = Arc::new(LandingMailbox::new(Arc::clone(&pool)));
    land_commit_candidate_fragments(
        pool,
        LandCandidateServices {
            git,
            config,
            checkout_expiry_owner: CheckoutExpiryOwner::current(),
            machine,
            evaluator,
            index,
            messages,
            publisher,
        },
    )
}

/// Bind the close and landing slots to the same production policy and frame publisher.
pub(crate) fn production_fragments(
    pool: Arc<Pool>,
    machine: Uuid,
    config: tokio::sync::watch::Receiver<ConfigEpoch>,
    evaluator: Arc<dyn ClosureEvaluator>,
    publisher: Arc<dyn FramePublisher>,
    edit_trigger: Option<Arc<EditTrigger>>,
    worker: WorkerOps,
) -> Vec<Fragment> {
    let git = Arc::new(DaemonGit::new());
    let mut tools = fragments(
        Arc::clone(&pool),
        machine,
        Arc::clone(&evaluator),
        Some(Arc::clone(&publisher)),
    );
    tools.extend(landing_freeze_candidate_fragments(
        Arc::clone(&pool),
        Arc::clone(&git),
        machine.to_string(),
    ));
    tools.extend(landing_fragments(
        pool,
        machine,
        git,
        config,
        evaluator,
        landed_index::bind(edit_trigger, worker),
        Some(publisher),
    ));
    tools
}

/// Mailbox binding for the landing candidate.
pub struct LandingMailbox(Arc<Pool>);

impl LandingMailbox {
    pub fn new(pool: Arc<Pool>) -> Self {
        Self(pool)
    }
}

impl LandingMessages for LandingMailbox {
    fn store<'a>(
        &'a self,
        from: Uuid,
        to: Uuid,
        content: &'a str,
    ) -> BoxFut<'a, Result<(), MessageNotStored>> {
        Box::pin(async move {
            store_without_wake_fenced(&self.0, from, to, content)
                .await
                .map_err(|_| MessageNotStored)
        })
    }
}
