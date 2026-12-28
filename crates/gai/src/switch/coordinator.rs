use std::{future::Future, pin::Pin, sync::Arc, time::Duration};

use chrono::Utc;
use gobby_core::{
    degradation::redact_terminal_output,
    embedding_generation::{EmbeddingGenerationSnapshot, SwitchJournal, SwitchPhase},
    postgres_pool::{FenceCapture, Pool},
};
use gobby_runtime::{
    embedding_switch::{EmbeddingSwitchError, EmbeddingSwitchJournal},
    secrets::SecretStore,
};
use tokio::sync::{Mutex, watch};

use super::{StageError, StageRequest, resolve_target};
use crate::{config::EmbeddingBinding, host::AiHost};

const ABORT_WAIT: Duration = Duration::from_secs(30);
const JOURNAL_KEY: &str = "ai.embeddings.switch_run";

#[derive(Debug, Eq, PartialEq, serde::Serialize)]
pub struct SwitchOperationStatus {
    pub run_id: Option<String>,
    pub status: String,
    pub message: String,
}

#[derive(Debug, Eq, PartialEq)]
pub enum CoordinatorError {
    Unavailable,
    Active(String),
    PersistedConflict {
        run_id: String,
        phase: SwitchPhase,
    },
    /// Target resolution failed before any journal was written.
    Stage(StageError),
}

struct ControlState {
    flipping: bool,
    abort_requested: bool,
}

#[derive(Clone)]
pub struct SwitchControl(watch::Sender<ControlState>);

impl SwitchControl {
    fn new(flipping: bool) -> Self {
        Self(
            watch::channel(ControlState {
                flipping,
                abort_requested: false,
            })
            .0,
        )
    }

    pub fn mark_flipping_started(&self) {
        self.0.send_modify(|state| state.flipping = true);
    }

    pub(super) fn try_begin_flipping(&self) -> bool {
        self.0.send_if_modified(|state| {
            if state.abort_requested {
                return false;
            }
            state.flipping = true;
            true
        })
    }

    pub async fn abort_requested(&self) {
        let mut receiver = self.0.subscribe();
        drop(
            receiver
                .wait_for(|state| state.abort_requested)
                .await
                .expect("the control retains a sender"),
        );
    }

    /// Whether an abort has been requested; never holds the watch borrow.
    pub(crate) fn is_abort_requested(&self) -> bool {
        self.0.borrow().abort_requested
    }

    fn request_abort(&self) -> bool {
        let mut allowed = false;
        self.0.send_modify(|state| {
            if !state.flipping {
                state.abort_requested = true;
                allowed = true;
            }
        });
        allowed
    }
}

pub type SwitchRun<'a> = Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>>;

/// Immutable capture of the inputs that belong to one runner invocation.
pub struct SwitchRunInput {
    pub journal: SwitchJournal,
    pub binding: Option<EmbeddingBinding>,
    pub control: SwitchControl,
}

pub trait SwitchRunner: Send + Sync {
    fn run(&self, input: SwitchRunInput) -> SwitchRun<'_>;
}

struct ActiveSwitch {
    run_id: String,
    control: SwitchControl,
    outcome: watch::Receiver<Option<Result<(), String>>>,
}

impl ActiveSwitch {
    fn is_running(&self) -> bool {
        self.outcome.borrow().is_none() && self.outcome.has_changed().is_ok()
    }
}

pub struct EmbeddingSwitchCoordinator {
    pool: Arc<Pool>,
    secrets: Arc<SecretStore>,
    runner: Arc<dyn SwitchRunner>,
    active: Mutex<Option<ActiveSwitch>>,
}

impl EmbeddingSwitchCoordinator {
    pub fn new(pool: Arc<Pool>, secrets: Arc<SecretStore>, runner: Arc<dyn SwitchRunner>) -> Self {
        Self {
            pool,
            secrets,
            runner,
            active: Mutex::new(None),
        }
    }

    pub async fn start(
        &self,
        journal: SwitchJournal,
        binding: EmbeddingBinding,
    ) -> Result<SwitchOperationStatus, CoordinatorError> {
        self.start_at_revision(journal, binding, None).await
    }

    async fn start_at_revision(
        &self,
        journal: SwitchJournal,
        binding: EmbeddingBinding,
        captured_revision: Option<i64>,
    ) -> Result<SwitchOperationStatus, CoordinatorError> {
        let mut active = self.active.lock().await;
        reject_running(active.as_ref())?;
        if journal.phase != SwitchPhase::Staging {
            return Err(CoordinatorError::Unavailable);
        }
        let (revision, previous) = self.read_journal().await?;
        let result = match previous {
            Some(previous) => return Err(persisted_conflict(previous)),
            None => {
                self.writer()
                    .compare_and_set_switch_journal(
                        captured_revision.unwrap_or(revision),
                        None,
                        Some(&journal),
                    )
                    .await
            }
        };
        if let Err(error) = result {
            if matches!(error, EmbeddingSwitchError::SwitchJournalConflict)
                && let (_, Some(winner)) = self.read_journal().await?
            {
                return Err(persisted_conflict(winner));
            }
            return Err(CoordinatorError::Unavailable);
        }
        let reply = reply(Some(&journal.run_id), "started", "Embedding switch started");
        *active = Some(self.launch(journal, Some(binding)));
        Ok(reply)
    }

    /// Resolves the target with the caller's one captured binding, then starts it. Resolution
    /// makes remote calls, so it runs outside the `active` lock that `status` also takes;
    /// `start` re-checks the running task and the persisted journal.
    pub async fn start_request(
        &self,
        request: StageRequest<'_>,
        binding: EmbeddingBinding,
        host: &dyn AiHost,
    ) -> Result<SwitchOperationStatus, CoordinatorError> {
        self.start_request_captured(request, host, |_| async { Ok(Some(binding)) })
            .await
    }

    pub(super) async fn start_request_captured<F>(
        &self,
        request: StageRequest<'_>,
        host: &dyn AiHost,
        capture: impl FnOnce(i64) -> F,
    ) -> Result<SwitchOperationStatus, CoordinatorError>
    where
        F: Future<Output = Result<Option<EmbeddingBinding>, CoordinatorError>> + Send,
    {
        reject_running(self.active.lock().await.as_ref())?;
        let (revision, previous) = self.read_journal().await?;
        if let Some(previous) = previous {
            return Err(persisted_conflict(previous));
        }
        let binding = capture(revision)
            .await?
            .ok_or(CoordinatorError::Unavailable)?;
        let suffix = uuid::Uuid::new_v4().simple().to_string();
        let journal = resolve_target(request, &binding, host, Utc::now(), &suffix[..8])
            .await
            .map_err(CoordinatorError::Stage)?;
        self.start_at_revision(journal, binding, Some(revision))
            .await
    }

    pub async fn resume(
        &self,
        binding: Option<EmbeddingBinding>,
    ) -> Result<SwitchOperationStatus, CoordinatorError> {
        self.resume_with(|_, _| async { Ok(binding) }).await
    }

    pub(super) async fn resume_with<F>(
        &self,
        binding_for: impl FnOnce(SwitchPhase, i64) -> F,
    ) -> Result<SwitchOperationStatus, CoordinatorError>
    where
        F: Future<Output = Result<Option<EmbeddingBinding>, CoordinatorError>> + Send,
    {
        let mut active = self.active.lock().await;
        reject_running(active.as_ref())?;
        let (revision, Some(journal)) = self.read_journal().await? else {
            return Ok(reply(None, "not_found", "No embedding switch to resume"));
        };
        let binding = binding_for(journal.phase, revision).await?;
        let reply = reply(Some(&journal.run_id), "resumed", "Embedding switch resumed");
        *active = Some(self.launch(journal, binding));
        Ok(reply)
    }

    pub async fn abort(
        &self,
        binding: Option<EmbeddingBinding>,
    ) -> Result<SwitchOperationStatus, CoordinatorError> {
        let (run_id, mut outcome) = {
            let mut active = self.active.lock().await;
            if !active.as_ref().is_some_and(ActiveSwitch::is_running) {
                let (revision, Some(mut journal)) = self.read_journal().await? else {
                    return Ok(reply(None, "not_found", "No active embedding switch"));
                };
                match journal.phase {
                    SwitchPhase::Staging | SwitchPhase::Building => {
                        journal.phase = SwitchPhase::Aborted;
                        journal.updated_at = Utc::now().to_rfc3339();
                        journal.error = None;
                        self.writer()
                            .compare_and_set_switch_journal(
                                revision,
                                Some(&journal.run_id),
                                Some(&journal),
                            )
                            .await
                            .map_err(|_| CoordinatorError::Unavailable)?;
                    }
                    SwitchPhase::Aborted => {}
                    _ => return Ok(reply(None, "not_found", "No active embedding switch")),
                }
                *active = Some(self.launch(journal, binding));
            }
            let task = active.as_ref().expect("abort selected an active task");
            if !task.control.request_abort() {
                return Ok(reply(
                    Some(&task.run_id),
                    "too_late",
                    "Embedding switch is already flipping and will complete forward",
                ));
            }
            (task.run_id.clone(), task.outcome.clone())
        };
        let run_id = Some(run_id.as_str());
        let status = match tokio::time::timeout(ABORT_WAIT, outcome.wait_for(Option::is_some)).await
        {
            Ok(Ok(result)) => match result.as_ref().expect("the outcome is set") {
                Ok(()) => reply(run_id, "aborted", "Embedding switch aborted safely"),
                Err(error) => reply(run_id, "failed", error.as_str()),
            },
            Ok(Err(_)) => reply(
                run_id,
                "failed",
                "Embedding switch task ended without a result",
            ),
            Err(_) => {
                tracing::warn!(?run_id, "timed out waiting for embedding switch abort");
                reply(
                    run_id,
                    "timeout",
                    "Embedding switch cleanup is still running",
                )
            }
        };
        Ok(status)
    }

    pub async fn status(&self) -> Result<SwitchOperationStatus, CoordinatorError> {
        let active = self.active.lock().await;
        if let Some(task) = active.as_ref().filter(|task| task.is_running()) {
            return Ok(reply(
                Some(&task.run_id),
                "running",
                "Embedding switch is running",
            ));
        }
        let (_, Some(journal)) = self.read_journal().await? else {
            return Ok(reply(None, "not_found", "No embedding switch exists"));
        };
        let phase = phase_name(journal.phase);
        let mut message = "Embedding switch is persisted and idle".to_owned();
        if let Some(error) = journal.error.as_deref().filter(|error| !error.is_empty()) {
            message.push_str("; last error: ");
            message.push_str(error);
        }
        Ok(reply(Some(&journal.run_id), phase, message))
    }

    fn writer(&self) -> EmbeddingSwitchJournal<'_> {
        EmbeddingSwitchJournal::new(&self.pool, &self.secrets)
    }

    async fn read_journal(&self) -> Result<(i64, Option<SwitchJournal>), CoordinatorError> {
        let snapshot = EmbeddingGenerationSnapshot::read(&self.pool)
            .await
            .map_err(|_| CoordinatorError::Unavailable)?;
        let journal = snapshot
            .rows
            .into_iter()
            .find(|row| row.key == JOURNAL_KEY && !row.value.is_null())
            .map(|row| serde_json::from_value::<SwitchJournal>(row.value))
            .transpose()
            .map_err(|_| CoordinatorError::Unavailable)?;
        if let Some(journal) = &journal {
            journal
                .validate()
                .map_err(|_| CoordinatorError::Unavailable)?;
        }
        Ok((snapshot.revision, journal))
    }

    fn launch(&self, journal: SwitchJournal, binding: Option<EmbeddingBinding>) -> ActiveSwitch {
        let control = SwitchControl::new(matches!(
            journal.phase,
            SwitchPhase::Flipping | SwitchPhase::Active | SwitchPhase::Gc
        ));
        let run_id = journal.run_id.clone();
        let runner = Arc::clone(&self.runner);
        let runner_control = control.clone();
        let (result, outcome) = watch::channel(None);
        // The coordinator observes the outcome independently of any individual abort waiter.
        tokio::spawn(FenceCapture::carry(async move {
            let run_id = journal.run_id.clone();
            let outcome = runner
                .run(SwitchRunInput {
                    journal,
                    binding,
                    control: runner_control,
                })
                .await;
            if outcome.is_err() {
                tracing::error!(%run_id, "embedding switch runner stopped with an error");
            }
            result.send_replace(Some(outcome));
        }));
        ActiveSwitch {
            run_id,
            control,
            outcome,
        }
    }
}

fn reject_running(active: Option<&ActiveSwitch>) -> Result<(), CoordinatorError> {
    if let Some(task) = active.filter(|task| task.is_running()) {
        return Err(CoordinatorError::Active(task.run_id.clone()));
    }
    Ok(())
}

fn persisted_conflict(journal: SwitchJournal) -> CoordinatorError {
    CoordinatorError::PersistedConflict {
        run_id: journal.run_id,
        phase: journal.phase,
    }
}

pub(super) fn phase_name(phase: SwitchPhase) -> &'static str {
    match phase {
        SwitchPhase::Staging => "staging",
        SwitchPhase::Building => "building",
        SwitchPhase::Flipping => "flipping",
        SwitchPhase::Active => "active",
        SwitchPhase::Gc => "gc",
        SwitchPhase::Aborted => "aborted",
    }
}

fn reply(run_id: Option<&str>, status: &str, message: impl Into<String>) -> SwitchOperationStatus {
    SwitchOperationStatus {
        run_id: run_id.map(str::to_owned),
        status: status.to_owned(),
        message: redact_terminal_output(&message.into()),
    }
}
