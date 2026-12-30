//! Native Tasks writes over the daemon's shared evaluator, session activity, frame publisher,
//! checkout probe and live configuration.
//!
//! The registry is composed before the daemon's start context exists, so the session activity,
//! the frame publisher and the configuration reach the candidates through seams shared in the
//! serve bag, which [`bind_task_candidates`] fills from that context. Until then each seam gives
//! the answer of a candidate built without it. The checkout probe needs only the pool, so it is
//! built with the candidates.

use std::sync::{Arc, OnceLock};

use gobby_core::daemon_git::DaemonGit;
use gobby_core::family::{ConfigEpoch, Extensions, FamilyContext, FramePublisher, PublishRefused};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_tasks::closure::ClosureEvaluator;
use gobby_tasks::mcp::{
    Fragment, Slot, annotation_candidate_fragments, backup_candidate_fragment,
    claim_candidate_fragments, create_candidate_fragment, delete_candidate_fragment,
    observed_files_candidate_fragments, operator_fragments, reindex_candidate_fragments,
    update_candidate_fragment, write_fragments,
};
use gobby_tasks::write::claim_transfer::CheckoutProbe;
use gobby_tasks::write::claims::SessionActivity;
use serde_json::Value;
use tokio::sync::watch;
use uuid::Uuid;

use crate::front_door::hook_runtime::policy::status_sink;
use crate::task_checkout_probe::GitCheckoutProbe;
use crate::task_session_activity::HubSessionActivity;

/// The candidates' late-bound seams, shared through the serve bag.
pub struct TaskCandidateSeams {
    pool: Arc<Pool>,
    current_machine: Uuid,
    activity: OnceLock<HubSessionActivity>,
    publisher: OnceLock<Arc<dyn FramePublisher>>,
    /// The configuration epoch the candidates read: unpublished until the bind forwards the
    /// start context's.
    config: watch::Sender<ConfigEpoch>,
    bound: OnceLock<()>,
}

impl TaskCandidateSeams {
    /// A receiver of the configuration epoch the candidates read.
    pub fn subscribe_config(&self) -> watch::Receiver<ConfigEpoch> {
        self.config.subscribe()
    }
}

/// The session activity once bound; before, no session can be marked active.
struct LateActivity(Arc<TaskCandidateSeams>);

impl SessionActivity for LateActivity {
    fn confirm(&self, session: Uuid, project: Uuid) -> BoxFut<'_, bool> {
        Box::pin(async move {
            match self.0.activity.get() {
                Some(activity) => activity.confirm(session, project).await,
                None => false,
            }
        })
    }
}

/// The start context's publisher once bound; before, every frame is refused.
struct LatePublisher(Arc<TaskCandidateSeams>);

impl FramePublisher for LatePublisher {
    fn publish_frames(&self, filter: &Value, frames: Vec<String>) -> Result<(), PublishRefused> {
        match self.0.publisher.get() {
            Some(publisher) => publisher.publish_frames(filter, frames),
            None => Err(PublishRefused),
        }
    }
}

/// The write fragments with the create and claim candidates in place of the waiting
/// `create_task`, in Python's listing order, and their seams shared in `services`.
pub fn task_write_fragments(
    pool: Arc<Pool>,
    current_machine: Uuid,
    services: &mut Extensions,
) -> Vec<Fragment> {
    write_candidates(pool, current_machine, services, None)
}

pub(crate) fn production_write_fragments(
    pool: Arc<Pool>,
    current_machine: Uuid,
    services: &mut Extensions,
    evaluator: Arc<dyn ClosureEvaluator>,
) -> Vec<Fragment> {
    write_candidates(pool, current_machine, services, Some(evaluator))
}

fn write_candidates(
    pool: Arc<Pool>,
    current_machine: Uuid,
    services: &mut Extensions,
    evaluator: Option<Arc<dyn ClosureEvaluator>>,
) -> Vec<Fragment> {
    let (config, receiver) = watch::channel(ConfigEpoch::unpublished());
    let seams = Arc::new(TaskCandidateSeams {
        pool: Arc::clone(&pool),
        current_machine,
        activity: OnceLock::new(),
        publisher: OnceLock::new(),
        config,
        bound: OnceLock::new(),
    });
    services.insert_shared(Arc::clone(&seams));
    let activity: Arc<dyn SessionActivity> = Arc::new(LateActivity(Arc::clone(&seams)));
    let publisher: Arc<dyn FramePublisher> = Arc::new(LatePublisher(seams));
    let probe: Arc<dyn CheckoutProbe> = Arc::new(GitCheckoutProbe::new(
        Arc::clone(&pool),
        DaemonGit::new(),
        current_machine,
    ));
    let mut fragments = vec![create_candidate_fragment(
        Arc::clone(&pool),
        current_machine,
        receiver,
        Some(Arc::clone(&activity)),
        Some(Arc::clone(&probe)),
    )];
    // `reopen_task` comes first, and Python lists it before the lifecycle's `delete_task`.
    let mut claims = claim_candidate_fragments(
        Arc::clone(&pool),
        current_machine,
        Some(publisher),
        Some(probe),
        Some(activity),
    )
    .into_iter();
    fragments.extend(claims.next());
    fragments.extend(
        write_fragments(Arc::clone(&pool))
            .into_iter()
            .filter(|fragment| {
                fragment.slot != Slot::TasksCrud
                    && (evaluator.is_none() || fragment.slot != Slot::TasksLifecycle)
            }),
    );
    if let Some(evaluator) = evaluator {
        fragments.push(delete_candidate_fragment(
            Arc::clone(&pool),
            current_machine,
            Arc::clone(&evaluator),
        ));
        fragments.push(update_candidate_fragment(
            Arc::clone(&pool),
            current_machine,
            evaluator,
        ));
        fragments.push(backup_candidate_fragment(Arc::clone(&pool)));
        fragments.extend(observed_files_candidate_fragments(
            Arc::clone(&pool),
            Arc::new(DaemonGit::new()),
            current_machine.to_string(),
        ));
        fragments.extend(annotation_candidate_fragments(
            Arc::clone(&pool),
            current_machine,
        ));
        fragments.extend(reindex_candidate_fragments(Arc::clone(&pool)));
        fragments.extend(operator_fragments(pool));
    }
    fragments.extend(claims);
    fragments
}

/// Binds the candidates' seams to the daemon's start context, once; a context whose bag holds
/// no seams binds nothing. The configuration is forwarded from one subscription taken before
/// its current epoch is read, so no epoch published around the bind is lost, until either the
/// context's configuration or every candidate reading it closes.
pub fn bind_task_candidates(context: &FamilyContext) {
    let Some(seams) = context.extension::<TaskCandidateSeams>() else {
        return;
    };
    if seams.bound.set(()).is_err() {
        return;
    }
    if let Some(status) = status_sink(context) {
        let _ = seams.activity.set(HubSessionActivity::new(
            Arc::clone(&seams.pool),
            status,
            seams.current_machine,
        ));
    }
    let _ = seams.publisher.set(context.publisher());
    let mut source = context.subscribe_config();
    seams
        .config
        .send_replace(source.borrow_and_update().clone());
    tokio::spawn(async move {
        loop {
            tokio::select! {
                changed = source.changed() => {
                    if changed.is_err() {
                        break;
                    }
                    let epoch = source.borrow_and_update().clone();
                    if seams.config.send(epoch).is_err() {
                        break;
                    }
                }
                () = seams.config.closed() => break,
            }
        }
    });
}
