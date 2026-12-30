use std::time::Duration;
use std::{
    future::Future,
    panic::AssertUnwindSafe,
    pin::Pin,
    sync::{Arc, PoisonError, Weak},
};

use chrono::{DateTime, Utc};
use futures_util::FutureExt;
use gobby_core::{domain_error::DomainError, postgres_pool::Pool};
use gobby_sessions::{
    compact_continuation::SameTerminal,
    handoff_dispatch::{
        ClaimSite, CompactExpiry, CompactRecovery, DeliveryClaim, RecoveredCompact,
        claim_staged_compact, compact_recovery_candidates, expire_codex_readiness,
        expire_unconfirmed_compact, fail_staged_compact, inspect_reclaimed_compact,
        prepare_compact_continuation, receipt_staged_compact, release_codex_compact_wait,
        settle_confirmed_compact,
    },
    tail_cursor::TailCursor,
    transcript_service::HubTranscripts,
};
use tokio::{sync::watch, time::sleep};
use uuid::Uuid;

use super::{
    Owner, agy,
    boundary::{BoundaryBinding, BoundaryRegistry},
    command::{
        CompactComposer, InterruptFailure, Submission, command_for_source, submit_compact_command,
    },
    watch::{
        Readiness, Reclaim, WATCH_WINDOW, observe_compact_transcript, reclaim_dispatch,
        wait_for_codex_readiness,
    },
};
use crate::hook_handlers::compact_continuation::{
    ContinuationError, ContinuationJob, Effect, Owner as ContinuationOwner, Scheduler, Target,
};

pub(crate) struct ContinuationScheduler(pub Weak<Owner>);

// Match Python's compact_markers.py, giving the provider hook time to return.
const CONTINUATION_DELAY: Duration = Duration::from_secs(1);

impl Scheduler for ContinuationScheduler {
    fn enqueue(&self, job: ContinuationJob) -> Effect<()> {
        let owner = self
            .0
            .upgrade()
            .ok_or(ContinuationError::Unavailable("handoff owner"))?;
        let admitted = owner.enqueue(move |mut shutdown| async move {
            tokio::select! {
                () = sleep(CONTINUATION_DELAY) => {},
                _ = shutdown.wait_for(|stopped| *stopped) => {},
            }
            if job.run(shutdown).await.is_err() {
                tracing::warn!("compact handoff continuation did not settle");
            }
            Ok(())
        });
        admitted
            .then_some(())
            .ok_or(ContinuationError::Unavailable("handoff owner is stopping"))
    }
}

/// Inputs from the verified terminal route. The composer owns its action hold.
/// The observation future supplies only verified provider boundary evidence.
pub struct StagedDelivery<C, B, N> {
    pub binding: BoundaryBinding,
    pub attempt_id: String,
    pub site: ClaimSite,
    pub composer: C,
    pub observe_boundary: B,
    pub agy_observer: Option<agy::Observer>,
    pub codex_readiness: Option<CodexReadiness>,
    pub continuation_owner: Arc<ContinuationOwner>,
    pub continuation_target: N,
    /// The hub's transcripts, where a rollout can confirm the compact.
    pub transcripts: Option<HubTranscripts>,
}

pub struct ContinuationTarget {
    pub target: Target,
    pub proof: Option<Arc<dyn SameTerminal>>,
}

pub type CodexReadiness =
    Box<dyn FnMut() -> Pin<Box<dyn Future<Output = Readiness> + Send>> + Send>;

impl Owner {
    /// Called once by the elected owner on startup. The terminal resolver only
    /// supplies verified host inputs. The worker reclaims and inspects the row.
    pub async fn resume<C, B, N, Composer, Continued, Resolved>(
        &self,
        pool: &Arc<Pool>,
        machine_id: Uuid,
        transcripts: Option<&HubTranscripts>,
        mut resolve: impl FnMut(Uuid, String) -> Resolved,
    ) -> Result<(), DomainError>
    where
        C: Future<Output = Option<Composer>> + Send + 'static,
        Composer: CompactComposer + 'static,
        B: Future<Output = bool> + Send + 'static,
        N: FnOnce(Uuid) -> Continued + Send + 'static,
        Continued: Future<Output = Option<ContinuationTarget>> + Send,
        Resolved: Future<Output = Option<StagedDelivery<C, B, N>>>,
    {
        for candidate in compact_recovery_candidates(pool, machine_id, self.dispatch_owner).await? {
            match candidate {
                CompactRecovery::Dispatch {
                    session_id,
                    attempt_id,
                } => {
                    if let Some(mut delivery) = resolve(session_id, attempt_id.clone()).await
                        && delivery.binding.session_id == session_id
                        && delivery.attempt_id == attempt_id
                    {
                        delivery.site = ClaimSite::Stop;
                        self.schedule(pool.clone(), delivery);
                    }
                }
                CompactRecovery::Expiry {
                    session_id,
                    attempt_id,
                } => {
                    let transcripts = transcripts.cloned();
                    self.schedule_expiry(pool.clone(), session_id, attempt_id, transcripts);
                }
            }
        }
        Ok(())
    }

    /// Admit before spawning so ordered shutdown can drain even a cancelled caller.
    pub fn schedule<C, B, N, Composer, Continued>(
        &self,
        pool: Arc<Pool>,
        delivery: StagedDelivery<C, B, N>,
    ) -> bool
    where
        C: Future<Output = Option<Composer>> + Send + 'static,
        Composer: CompactComposer + 'static,
        B: Future<Output = bool> + Send + 'static,
        N: FnOnce(Uuid) -> Continued + Send + 'static,
        Continued: Future<Output = Option<ContinuationTarget>> + Send,
    {
        let boundary = self.boundary.clone();
        let dispatch_owner = self.dispatch_owner;
        self.enqueue(move |shutdown| async move {
            deliver(pool, boundary, dispatch_owner, delivery, shutdown).await
        })
    }

    /// The watch and staged delivery use the same waiter registry. A staged
    /// dispatch decides how to settle its own provider boundary.
    pub fn schedule_codex_watch(
        &self,
        pool: Arc<Pool>,
        continuation: Arc<ContinuationOwner>,
        target: Target,
        awaiting_since: DateTime<Utc>,
        cursor: TailCursor,
    ) -> bool {
        if !target.compact || target.source.as_str() != "codex" {
            return false;
        }
        let boundary = self.boundary.clone();
        self.enqueue(move |mut shutdown| async move {
            let compacted = tokio::select! {
                _ = shutdown.wait_for(|stopped| *stopped) => return Ok(()),
                observed = observe_compact_transcript(cursor, "codex") => observed,
            };
            if !boundary.has_submitted(target.session_id).await
                && let Some(attempt_id) = release_codex_compact_wait(&pool, target.session_id, awaiting_since, compacted).await?
                && continuation.schedule_for_attempt(&target, None, Utc::now(), &attempt_id).await.is_err()
            {
                tracing::warn!(session_id = %target.session_id, "manual compact continuation could not be scheduled");
            }
            Ok(())
        })
    }

    pub fn schedule_expiry(
        &self,
        pool: Arc<Pool>,
        session_id: Uuid,
        attempt_id: String,
        transcripts: Option<HubTranscripts>,
    ) -> bool {
        self.enqueue(move |mut shutdown| async move {
            let transcripts = transcripts.as_ref();
            expire_retry_gate(&pool, session_id, &attempt_id, transcripts, &mut shutdown).await
        })
    }

    fn enqueue<F>(&self, run: impl FnOnce(watch::Receiver<bool>) -> F) -> bool
    where
        F: Future<Output = Result<(), DomainError>> + Send + 'static,
    {
        let mut jobs = self.jobs.lock().unwrap_or_else(PoisonError::into_inner);
        if *self.shutdown.borrow() {
            return false;
        }
        while let Some(result) = jobs.try_join_next() {
            if let Err(error) = result {
                tracing::error!(panicked = error.is_panic(), "compact handoff worker failed");
            }
        }
        let job = run(self.shutdown.subscribe());
        jobs.spawn(async move {
            if job.await.is_err() {
                tracing::warn!("compact handoff did not settle");
            }
        });
        true
    }

    pub async fn notify_compact(
        &self,
        pool: &Pool,
        binding: &BoundaryBinding,
    ) -> Result<bool, DomainError> {
        self.boundary
            .notify(binding, |claim, continuation| async move {
                receipt_staged_compact(pool, &claim, continuation).await
            })
            .await
    }

    /// Close admission, end observation waits, and let uncertain writes settle.
    pub async fn stop(&self) {
        self.shutdown.send_replace(true);
        let mut jobs =
            std::mem::take(&mut *self.jobs.lock().unwrap_or_else(PoisonError::into_inner));
        while let Some(result) = jobs.join_next().await {
            if let Err(error) = result {
                tracing::error!(
                    panicked = error.is_panic(),
                    "compact handoff worker failed during shutdown"
                );
            }
        }
    }
}

async fn deliver<C, B, N, Composer, Continued>(
    pool: Arc<Pool>,
    boundary: Arc<BoundaryRegistry>,
    dispatch_owner: Uuid,
    delivery: StagedDelivery<C, B, N>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), DomainError>
where
    C: Future<Output = Option<Composer>> + Send,
    Composer: CompactComposer,
    B: Future<Output = bool> + Send,
    N: FnOnce(Uuid) -> Continued + Send,
    Continued: Future<Output = Option<ContinuationTarget>> + Send,
{
    let StagedDelivery {
        binding,
        attempt_id,
        site,
        composer,
        observe_boundary,
        agy_observer,
        codex_readiness,
        continuation_owner,
        continuation_target,
        transcripts,
    } = delivery;
    let is_codex = binding.source == "codex";
    let is_agy = binding.source == "agy";
    if is_agy && (!agy::is_bound(&binding) || agy_observer.is_none()) {
        return Ok(());
    }
    let Some(command) = command_for_source(&binding.source) else {
        return Ok(());
    };
    let Some(claim) =
        claim_staged_compact(&pool, binding.session_id, &attempt_id, dispatch_owner, site).await?
    else {
        return Ok(());
    };
    let claim = Arc::new(claim);
    let recovered = match claim.reclaimed_dispatch_started_at {
        Some(started) => {
            inspect_reclaimed_compact(&pool, &claim, started, transcripts.as_ref()).await?
        }
        None => RecoveredCompact::Undispatched,
    };
    let continuation = match recovered {
        RecoveredCompact::Superseded => return Ok(()),
        RecoveredCompact::Receipt(session_id) => Some(session_id),
        RecoveredCompact::Boundary => receipt_staged_compact(&pool, &claim, binding.session_id)
            .await?
            .then_some(binding.session_id),
        RecoveredCompact::Undispatched | RecoveredCompact::PossiblySubmitted => {
            let confirm_only = matches!(recovered, RecoveredCompact::PossiblySubmitted);
            if claim.reclaimed_dispatch_started_at.is_some_and(|started| {
                reclaim_dispatch(started, Utc::now(), false, confirm_only) == Reclaim::Expired
            }) {
                settle_failure(&pool, &claim, true, transcripts.as_ref(), &mut shutdown).await?;
                return Ok(());
            }
            let Some(mut receipt) = boundary.register(binding.clone(), claim.clone()).await else {
                fail_staged_compact(
                    &pool,
                    &claim,
                    "dispatch_failed",
                    "compact boundary waiter could not be registered",
                )
                .await?;
                return Ok(());
            };
            let submission = if confirm_only {
                boundary.arm(&claim).await;
                Submission::Unconfirmed
            } else {
                submit(&pool, &boundary, &claim, command, composer, &mut shutdown).await
            };
            if *shutdown.borrow()
                && matches!(
                    submission,
                    Submission::Refused | Submission::PreparationRefused(_)
                )
            {
                // Preserve the attempt for the next owner. A persisted submit marker, if any,
                // still makes recovery confirm-only.
                boundary.unregister(&claim).await;
                return Ok(());
            }
            if let Submission::PreparationRefused(failure) = submission {
                boundary.unregister(&claim).await;
                let (code, reason) = match failure {
                    InterruptFailure::ObservationUnavailable => (
                        "interrupt_observation_unavailable",
                        "provider transcript cannot confirm interruption",
                    ),
                    InterruptFailure::Unconfirmed => (
                        "interrupt_unconfirmed",
                        "provider turn interruption was not confirmed",
                    ),
                };
                fail_staged_compact(&pool, &claim, code, reason).await?;
                return Ok(());
            }
            let mut continuation = None;
            let mut rejected = None;
            let observation = async {
                let outcome = AssertUnwindSafe(async {
                    if is_agy {
                        if let Some(observer) = agy_observer {
                            return observer.observe(&binding, &attempt_id).await;
                        }
                    } else if observe_boundary.await {
                        return agy::Outcome::Boundary;
                    }
                    agy::Outcome::MissingBoundary
                })
                .catch_unwind()
                .await
                .unwrap_or(agy::Outcome::MissingBoundary);
                if outcome == agy::Outcome::MissingBoundary {
                    std::future::pending().await
                } else {
                    outcome
                }
            };
            if submission != Submission::Refused {
                tokio::select! {
                    result = &mut receipt => continuation = result.ok(),
                    outcome = observation => {
                        match outcome {
                            agy::Outcome::Boundary => {
                                if let Err(error) = boundary.confirm_observed(&claim, |claim, continuation| {
                                    let pool = &pool;
                                    async move { receipt_staged_compact(pool, &claim, continuation).await }
                                }).await {
                                    tracing::warn!(error_class = error.class().as_str(), "observed compact receipt could not be committed");
                                }
                            }
                            agy::Outcome::EmptyConversation => rejected = Some((
                                "compact_empty_conversation", "AGY had no conversation to compact",
                            )),
                            agy::Outcome::Cancelled => rejected = Some((
                                "compact_cancelled", "AGY cancelled the compact command",
                            )),
                            agy::Outcome::MissingBoundary => {},
                        }
                    },
                    () = async { drop(shutdown.wait_for(|stopped| *stopped).await) } => {},
                    () = sleep(WATCH_WINDOW) => {},
                }
            }
            boundary.unregister(&claim).await;
            if let Some((code, reason)) = rejected {
                fail_staged_compact(&pool, &claim, code, reason).await?;
                return Ok(());
            }
            let continuation = continuation.or_else(|| receipt.try_recv().ok());
            if continuation.is_none() {
                settle_failure(
                    &pool,
                    &claim,
                    submission != Submission::Refused,
                    transcripts.as_ref(),
                    &mut shutdown,
                )
                .await?;
            }
            continuation
        }
    };
    if let Some(session_id) = continuation {
        settle_confirmed_compact(&pool, &claim).await?;
        if is_codex && let Some(observe_ready) = codex_readiness {
            let outcome = tokio::select! {
                _ = shutdown.wait_for(|stopped| *stopped) => return Ok(()),
                outcome = wait_for_codex_readiness(observe_ready) => outcome,
            };
            match outcome {
                Readiness::Ready => {}
                Readiness::Expired => {
                    expire_codex_readiness(&pool, &claim).await?;
                    return Ok(());
                }
                Readiness::Waiting | Readiness::WaitForReceipt | Readiness::Stopped => {
                    return Ok(());
                }
            }
        }
        if let Some(ContinuationTarget { target, proof }) = continuation_target(session_id).await
            && target.session_id == session_id
            && (!is_agy
                || (target.source.as_str() == "agy"
                    && target.external_id == binding.external_id
                    && target.scope.machine_id == binding.machine_id
                    && Some(target.scope.project_id) == binding.project_id))
            && continuation_owner
                .schedule_for_attempt(&target, proof.as_deref(), Utc::now(), &attempt_id)
                .await
                .is_err()
        {
            tracing::warn!(%session_id, "compact continuation could not be scheduled");
        }
    }
    Ok(())
}

async fn submit<C: CompactComposer>(
    pool: &Pool,
    boundary: &BoundaryRegistry,
    claim: &Arc<DeliveryClaim>,
    command: &str,
    acquire: impl Future<Output = Option<C>>,
    shutdown: &mut watch::Receiver<bool>,
) -> Submission {
    let composer = tokio::select! {
        biased;
        _ = shutdown.wait_for(|stopped| *stopped) => None,
        composer = AssertUnwindSafe(acquire).catch_unwind() => composer.ok().flatten(),
    };
    let Some(composer) = composer else {
        return Submission::Refused;
    };
    composer.bind_claim(Arc::clone(claim));
    let submission = submit_compact_command(composer, command, || async {
        if *shutdown.borrow() {
            return false;
        }
        match prepare_compact_continuation(pool, claim).await {
            Ok(true) => boundary.arm(claim).await,
            Ok(false) => false,
            Err(_) => {
                tracing::warn!("compact continuation marker could not be persisted");
                false
            }
        }
    });
    match AssertUnwindSafe(submission).catch_unwind().await {
        Ok(result) => result,
        Err(_) => {
            tracing::warn!(session_id = %claim.session_id, "compact command worker failed during dispatch");
            Submission::Unconfirmed
        }
    }
}

async fn settle_failure(
    pool: &Pool,
    claim: &DeliveryClaim,
    unconfirmed: bool,
    transcripts: Option<&HubTranscripts>,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<(), DomainError> {
    let (code, reason) = if unconfirmed {
        (
            "compact_unconfirmed",
            "provider compact boundary was not confirmed",
        )
    } else {
        ("dispatch_failed", "compact command was not dispatched")
    };
    if fail_staged_compact(pool, claim, code, reason).await? && unconfirmed {
        let (session_id, attempt_id) = (claim.session_id, &claim.attempt_id);
        expire_retry_gate(pool, session_id, attempt_id, transcripts, shutdown).await?;
    }
    Ok(())
}

async fn expire_retry_gate(
    pool: &Pool,
    session_id: Uuid,
    attempt_id: &str,
    transcripts: Option<&HubTranscripts>,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<(), DomainError> {
    while let CompactExpiry::DueAt(deadline) =
        expire_unconfirmed_compact(pool, session_id, attempt_id, Utc::now(), transcripts).await?
    {
        let delay = (deadline - Utc::now()).to_std().unwrap_or_default();
        tokio::select! {
            () = sleep(delay) => {},
            _ = shutdown.wait_for(|stopped| *stopped) => return Ok(()),
        }
    }
    Ok(())
}
