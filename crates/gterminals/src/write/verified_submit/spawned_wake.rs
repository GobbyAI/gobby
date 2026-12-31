use chrono::{DateTime, Utc};
use gobby_core::postgres_pool::Transaction;
use serde::{Deserialize, Serialize};

use super::*;
use crate::repository::{RepositoryError, State};
use crate::write::{ACTION_KEY_MAX_BYTES, UNRESOLVED_MAX_ENTRIES};

const MARKER: &str = "spawned_wake_submit";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpawnWakeOutcome {
    Delivered,
    Withheld,
    Quarantined,
}

#[derive(Deserialize, Serialize)]
struct Latch {
    scope: String,
    at: DateTime<Utc>,
    retry_used: bool,
    phase: Phase,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    BeforePaste,
    PastePending,
    Held,
    PossibleEnter { input_revision: Option<u64> },
    Quarantined,
}

fn scope(terminal: &Terminal) -> String {
    fingerprint(
        &json!([
            terminal.id,
            terminal.machine_id,
            terminal.project_id,
            terminal.session_id,
            terminal.agent_run_id,
            terminal.host_epoch,
            terminal.locator_key,
            terminal.attempt_generation,
            terminal.process,
        ])
        .to_string(),
    )
}

pub fn spawned_wake_pending(terminal: &Terminal, action: &str) -> bool {
    terminal.unresolved_writes[action].get(MARKER).is_some()
}

/// Retire under the caller's authoritative session and terminal row locks.
/// An explicit release can resolve a stale incarnation. A hook needs a later human Enter.
pub async fn retire_spawned_wake_in(
    tx: &Transaction<'_>,
    terminal_id: Uuid,
    session: Uuid,
    action: &str,
    human_enter_at: Option<f64>,
) -> Result<bool, RepositoryError> {
    let Some(terminal) = repository::get_for_update(tx, terminal_id).await? else {
        return Ok(false);
    };
    if terminal.state != State::Live
        || terminal.session_id != Some(session)
        || !spawned_wake_pending(&terminal, action)
    {
        return Ok(false);
    }
    if let Some(entered_at) = human_enter_at {
        let Ok(latch) =
            serde_json::from_value::<Latch>(terminal.unresolved_writes[action][MARKER].clone())
        else {
            return Ok(false);
        };
        if latch.scope != scope(&terminal)
            || entered_at <= latch.at.timestamp_micros() as f64 / 1_000_000.0
        {
            return Ok(false);
        }
    }
    repository::clear_unresolved_write(tx, terminal_id, action).await
}

impl VerifiedSubmitLease<'_> {
    /// A watchdog retry shares the spawned write owner only for the expected run and seat.
    pub async fn submit_spawned_capacity(
        &self,
        request: VerifiedSubmitRequest,
        run: Uuid,
        session: Uuid,
        guard: &dyn VerifiedWriteGuard,
    ) -> Result<SpawnWakeOutcome, Refusal> {
        self.submit_spawned(request, guard, false, Some((run, session)))
            .await
    }

    /// The caller admits only a canonical wake for a positively bound spawned seat.
    pub async fn submit_spawned_wake(
        &self,
        request: VerifiedSubmitRequest,
        guard: &dyn VerifiedWriteGuard,
        enter_only: bool,
    ) -> Result<SpawnWakeOutcome, Refusal> {
        self.submit_spawned(request, guard, enter_only, None).await
    }

    async fn submit_spawned(
        &self,
        request: VerifiedSubmitRequest,
        guard: &dyn VerifiedWriteGuard,
        enter_only: bool,
        binding: Option<(Uuid, Uuid)>,
    ) -> Result<SpawnWakeOutcome, Refusal> {
        let id = self.terminal_id;
        let action = &request.action_key;
        if request.terminal_id != id || action.is_empty() || action.len() > ACTION_KEY_MAX_BYTES {
            return Err(Refusal::IdempotencyConflict);
        }
        let coordinator = self.coordinator.get();
        let terminal = coordinator.require(id).await?;
        if let Some((run, session)) = binding
            && (terminal.agent_run_id != Some(run) || terminal.session_id != Some(session))
        {
            return Ok(SpawnWakeOutcome::Withheld);
        }
        refuse_pending_launch(&terminal, Origin::Daemon)?;
        let mut prior = terminal.unresolved_writes.get(action).cloned();
        let identity = scope(&terminal);
        let mut latch = match &prior {
            Some(entry) => {
                let Some(marker) = entry.get(MARKER) else {
                    return Ok(SpawnWakeOutcome::Withheld);
                };
                let Ok(mut latch) = serde_json::from_value::<Latch>(marker.clone()) else {
                    return Ok(SpawnWakeOutcome::Quarantined);
                };
                if matches!(latch.phase, Phase::Quarantined) {
                    return Ok(SpawnWakeOutcome::Quarantined);
                }
                if latch.scope != identity {
                    return self
                        .quarantine_spawn_wake(&terminal, action, &mut prior, &mut latch)
                        .await;
                }
                latch
            }
            None if enter_only => return Ok(SpawnWakeOutcome::Withheld),
            None => Latch {
                scope: identity,
                at: Utc::now(),
                retry_used: false,
                phase: Phase::BeforePaste,
            },
        };
        let runtime = coordinator.runtime_for(&terminal)?;
        let mut retry = RetryGuard {
            inner: guard,
            revision: None,
        };
        if let Phase::PossibleEnter { input_revision } = latch.phase {
            let Some(revision) = input_revision.filter(|_| !latch.retry_used) else {
                return self
                    .quarantine_spawn_wake(&terminal, action, &mut prior, &mut latch)
                    .await;
            };
            if read_revision(guard, &terminal).await != Some(revision) {
                return self
                    .quarantine_spawn_wake(&terminal, action, &mut prior, &mut latch)
                    .await;
            }
            retry.revision = Some(revision);
            latch.retry_used = true;
            // Keep the possible-Enter phase until the retry settles. A crash after
            // this reservation never buys another wipe or Enter.
            self.store_spawn_wake(&terminal, action, &mut prior, Some(&latch))
                .await?;
        }
        if !enter_only {
            if !latch.retry_used {
                latch.phase = Phase::BeforePaste;
                self.store_spawn_wake(&terminal, action, &mut prior, Some(&latch))
                    .await?;
            }
            let started = Instant::now();
            for key in wipe_keys(true, 128) {
                let Some(current) =
                    current_attempt(coordinator, id, &latch, action, &prior).await?
                else {
                    return Ok(SpawnWakeOutcome::Withheld);
                };
                let wrote = self
                    .dispatch(
                        runtime,
                        &terminal,
                        key_step(key),
                        VerifiedWrite::Drain,
                        Some((&retry, &current)),
                        false,
                    )
                    .await;
                if !matches!(wrote, Some(Ok(Delivery::Delivered))) {
                    return self
                        .interrupted_spawn_wake(&terminal, action, &mut prior, &mut latch)
                        .await;
                }
            }
            tracing::info!(terminal_id = %id, elapsed = ?started.elapsed(), "wiped, emptiness not proven");
            if !latch.retry_used {
                latch.phase = Phase::PastePending;
                self.store_spawn_wake(&terminal, action, &mut prior, Some(&latch))
                    .await?;
            }
            let Some(current) = current_attempt(coordinator, id, &latch, action, &prior).await?
            else {
                return Ok(SpawnWakeOutcome::Withheld);
            };
            let paste = Step {
                kind: Kind::Text,
                payload: request.text,
                submit: false,
            };
            let wrote = self
                .dispatch(
                    runtime,
                    &terminal,
                    paste,
                    VerifiedWrite::Paste,
                    Some((&retry, &current)),
                    false,
                )
                .await;
            if !matches!(wrote, Some(Ok(Delivery::Delivered))) {
                return self
                    .interrupted_spawn_wake(&terminal, action, &mut prior, &mut latch)
                    .await;
            }
            if !latch.retry_used {
                latch.phase = Phase::Held;
                self.store_spawn_wake(&terminal, action, &mut prior, Some(&latch))
                    .await?;
            }
            sleep(ENTER_GAP).await;
        } else if !matches!(
            latch.phase,
            Phase::PastePending | Phase::Held | Phase::PossibleEnter { .. }
        ) {
            return Ok(SpawnWakeOutcome::Withheld);
        }

        let input_revision = read_revision(guard, &terminal).await;
        latch.phase = Phase::PossibleEnter { input_revision };
        latch.at = Utc::now();
        self.store_spawn_wake(&terminal, action, &mut prior, Some(&latch))
            .await?;
        let Some(current) = current_attempt(coordinator, id, &latch, action, &prior).await? else {
            return Ok(SpawnWakeOutcome::Withheld);
        };
        let write = if enter_only {
            VerifiedWrite::ResumeEnter
        } else {
            VerifiedWrite::Enter
        };
        let result = self
            .dispatch(
                runtime,
                &terminal,
                key_step("enter"),
                write,
                Some((&retry, &current)),
                false,
            )
            .await;
        match result {
            Some(Ok(Delivery::Delivered)) => {
                self.store_spawn_wake(&terminal, action, &mut prior, None)
                    .await?;
                Ok(SpawnWakeOutcome::Delivered)
            }
            _ if latch.retry_used => {
                self.quarantine_spawn_wake(&terminal, action, &mut prior, &mut latch)
                    .await
            }
            None
            | Some(Err(WriteFailure {
                stage: Stage::None, ..
            })) => {
                latch.phase = Phase::Held;
                self.store_spawn_wake(&terminal, action, &mut prior, Some(&latch))
                    .await?;
                Ok(SpawnWakeOutcome::Withheld)
            }
            _ => {
                if input_revision.is_none()
                    || read_revision(guard, &terminal).await != input_revision
                {
                    return self
                        .quarantine_spawn_wake(&terminal, action, &mut prior, &mut latch)
                        .await;
                }
                Ok(SpawnWakeOutcome::Withheld)
            }
        }
    }

    async fn interrupted_spawn_wake(
        &self,
        terminal: &Terminal,
        action: &str,
        prior: &mut Option<Value>,
        latch: &mut Latch,
    ) -> Result<SpawnWakeOutcome, Refusal> {
        if latch.retry_used {
            self.quarantine_spawn_wake(terminal, action, prior, latch)
                .await
        } else {
            Ok(SpawnWakeOutcome::Withheld)
        }
    }

    async fn quarantine_spawn_wake(
        &self,
        terminal: &Terminal,
        action: &str,
        prior: &mut Option<Value>,
        latch: &mut Latch,
    ) -> Result<SpawnWakeOutcome, Refusal> {
        latch.phase = Phase::Quarantined;
        self.store_spawn_wake(terminal, action, prior, Some(latch))
            .await?;
        Ok(SpawnWakeOutcome::Quarantined)
    }

    async fn store_spawn_wake(
        &self,
        terminal: &Terminal,
        action: &str,
        prior: &mut Option<Value>,
        latch: Option<&Latch>,
    ) -> Result<(), Refusal> {
        let next = latch.map(|latch| json!({"at": latch.at, "origin": "daemon", MARKER: latch}));
        let old = prior.as_ref();
        let identity = scope(terminal);
        self.coordinator
            .get()
            .pool
            .transaction(None, async |tx| {
                let current = repository::get_for_update(tx, terminal.id)
                    .await?
                    .ok_or(Refusal::TerminalNotFound(terminal.id))?;
                if current.state != State::Live
                    || scope(&current) != identity
                    || current.unresolved_writes.get(action) != old
                {
                    return Err(Refusal::IdempotencyConflict);
                }
                let mut writes = current
                    .unresolved_writes
                    .as_object()
                    .cloned()
                    .unwrap_or_default();
                if let Some(next) = &next {
                    if old.is_none() && writes.len() >= UNRESOLVED_MAX_ENTRIES {
                        return Err(Refusal::Capacity);
                    }
                    writes.insert(action.to_owned(), next.clone());
                } else {
                    writes.remove(action);
                }
                let writes = Value::Object(writes);
                if ascii_json_len(&writes.to_string()) > UNRESOLVED_MAX_SERIALIZED_BYTES {
                    return Err(Refusal::Capacity);
                }
                repository::set_unresolved_writes(tx, terminal.id, &writes).await?;
                Ok(())
            })
            .await?;
        *prior = next;
        Ok(())
    }
}

fn key_step(key: &str) -> Step {
    Step {
        kind: Kind::Key,
        payload: key.into(),
        submit: false,
    }
}

async fn current_attempt(
    coordinator: &Coordinator,
    id: Uuid,
    latch: &Latch,
    action: &str,
    prior: &Option<Value>,
) -> Result<Option<Terminal>, Refusal> {
    let terminal = coordinator.require(id).await?;
    Ok((terminal.state == State::Live
        && scope(&terminal) == latch.scope
        && terminal.unresolved_writes.get(action) == prior.as_ref())
    .then_some(terminal))
}

async fn read_revision(guard: &dyn VerifiedWriteGuard, terminal: &Terminal) -> Option<u64> {
    let shared = guard.composer_ledger()?;
    shared
        .lock()
        .await
        .input_revision(&terminal.id.to_string(), terminal.host_epoch.as_deref()?)
}

struct RetryGuard<'a> {
    inner: &'a dyn VerifiedWriteGuard,
    revision: Option<u64>,
}

impl VerifiedWriteGuard for RetryGuard<'_> {
    fn composer_ledger(
        &self,
    ) -> Option<Arc<tokio::sync::Mutex<crate::composer_ledger::ComposerLedger>>> {
        self.inner.composer_ledger()
    }

    fn before_dispatch(&self, write: VerifiedWrite) {
        self.inner.before_dispatch(write);
    }

    fn expected_input_revision(&self) -> Option<u64> {
        self.revision
    }

    fn dispatch_guarded<'a>(
        &'a self,
        runtime: &'a dyn Runtime,
        terminal: &'a Terminal,
        step: &'a Step,
    ) -> BoxFuture<'a, Option<Result<Delivery, WriteFailure>>> {
        self.inner.dispatch_guarded(runtime, terminal, step)
    }

    fn allows<'a>(&'a self, terminal: &'a Terminal, write: VerifiedWrite) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            self.inner.allows(terminal, write).await
                && (self.revision.is_none()
                    || read_revision(self.inner, terminal).await == self.revision)
        })
    }
}
