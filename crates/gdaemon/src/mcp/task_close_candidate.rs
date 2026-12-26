//! Daemon ports for the dormant close MCP descriptors.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gobby_core::family::FramePublisher;
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_tasks::close::envelope::ForeignClosePaths;
use gobby_tasks::closure::ClosureEvaluator;
use gobby_tasks::mcp::{
    CloseCandidateServices, Fragment, attestation_fragment, close_candidate_fragments,
    commit_link_candidate_fragments,
};
use gobby_workflows::engine::FactReads;
use gobby_workflows::seams::admission::DefinitionAdmission;
use uuid::Uuid;

use crate::front_door::hook_execution::UnboundCheckoutBackend;
use crate::hook_fact_reads::HookFactReads;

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
    let mut fragments = close_candidate_fragments(
        Arc::clone(&pool),
        CloseCandidateServices {
            machine,
            evaluator,
            ownership,
            admission: Arc::new(DefinitionAdmission),
            publisher,
        },
    );
    fragments.extend(commit_link_candidate_fragments(
        Arc::clone(&pool),
        machine.to_string(),
    ));
    fragments.push(attestation_fragment(pool));
    fragments
}

/// Mailbox binding for the dormant landing candidate.
pub struct LandingMailbox;

impl LandingMailbox {
    pub fn new(_pool: Arc<Pool>) -> Self {
        Self
    }
}

impl gobby_tasks::landing::LandingMessages for LandingMailbox {
    fn store<'a>(
        &'a self,
        _from: Uuid,
        _to: Uuid,
        _content: &'a str,
    ) -> BoxFut<'a, Result<(), gobby_tasks::landing::MessageNotStored>> {
        Box::pin(async { Err(gobby_tasks::landing::MessageNotStored) })
    }
}
