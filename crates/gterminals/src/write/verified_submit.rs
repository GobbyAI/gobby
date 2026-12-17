//! Dormant verified text submission through the terminal write coordinator.

use std::time::Duration;

use serde_json::{Value, json};
use tokio::time::{Instant, sleep, sleep_until, timeout};
use uuid::Uuid;

use super::{
    BoxFuture, Coordinator, Delivery, Kind, Origin, Refusal, Stage, Step, Terminal,
    UNRESOLVED_MAX_SERIALIZED_BYTES, ascii_json_len, fingerprint, repository,
};

const ENTER_GAP: Duration = Duration::from_millis(1_500);
const VERIFY_WINDOW: Duration = Duration::from_secs(2);
const VERIFY_POLL: Duration = Duration::from_millis(100);
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const TEXT_DELIVERED: &str = "verified_submit_text_delivered";

/// A text submission for a terminal the caller has already authorized.
/// Reuse both keys and the text when resuming an unresolved submission.
pub struct VerifiedSubmitRequest {
    pub terminal_id: Uuid,
    pub action_key: String,
    pub idempotency_key: String,
    pub text: String,
}

pub enum ComposerState {
    Empty,
    /// The entire draft, with no preview truncation or prefix matching.
    Draft(String),
    Unreadable,
}

pub trait ComposerProbe: Send + Sync {
    /// Classify a fresh observation of this terminal's composer.
    fn read<'a>(&'a self, terminal: &'a Terminal) -> BoxFuture<'a, ComposerState>;
}

#[derive(Debug, PartialEq, Eq)]
pub enum VerifiedSubmitOutcome {
    Verified,
    Unverified,
    ComposerOccupied,
    ComposerUnknown,
}

/// A sequence of verified submit operations for one terminal.
pub struct VerifiedSubmitLease<'a> {
    _coordinator: &'a Coordinator,
    _terminal_id: Uuid,
}

impl Coordinator {
    /// Acquire the same write lock used by the terminal's other composer writers.
    pub async fn lock_verified_submit(&self, terminal_id: Uuid) -> VerifiedSubmitLease<'_> {
        VerifiedSubmitLease {
            _coordinator: self,
            _terminal_id: terminal_id,
        }
    }

    /// Submit or resume under the terminal write lock. Only a positively
    /// observed held copy can receive a bare Enter on retry.
    pub async fn submit_verified(
        &self,
        request: VerifiedSubmitRequest,
        probe: &dyn ComposerProbe,
    ) -> Result<VerifiedSubmitOutcome, Refusal> {
        let id = request.terminal_id;
        let key = request.action_key.as_str();
        let _held = self.acquire(id).await;
        let terminal = self.require(id).await?;
        let digest = fingerprint(
            &json!(["verified-submit", request.idempotency_key, request.text]).to_string(),
        );
        let target = self.verified_submit_target(&terminal);
        let held = if let Some(entry) = terminal.unresolved_writes.get(key) {
            if entry.get("payload_fingerprint").and_then(Value::as_str) != Some(digest.as_str()) {
                return Err(Refusal::IdempotencyConflict);
            }
            if !allows_enter(entry, &digest, &target) {
                return Ok(VerifiedSubmitOutcome::Unverified);
            }
            true
        } else {
            false
        };
        let runtime = self.runtime_for(&terminal)?;
        if held {
            if !matches!(read_composer(probe, &terminal).await, ComposerState::Draft(draft) if draft == request.text)
            {
                return Ok(VerifiedSubmitOutcome::Unverified);
            }
        } else {
            match read_composer(probe, &terminal).await {
                ComposerState::Empty => {}
                ComposerState::Draft(_) => return Ok(VerifiedSubmitOutcome::ComposerOccupied),
                ComposerState::Unreadable => return Ok(VerifiedSubmitOutcome::ComposerUnknown),
            }
            let text = Step {
                kind: Kind::Text,
                payload: format!("{}\n", request.text),
                submit: false,
            };
            self.persist(id, key, Origin::Daemon, Some(&digest)).await?;
            match runtime.write(&terminal, &text).await {
                Ok(Delivery::Delivered) => {}
                Err(failure) if failure.stage == Stage::None => {
                    self.clear(id, key).await?;
                    return Err(Refusal::Write(failure));
                }
                _ => return Ok(VerifiedSubmitOutcome::Unverified),
            }
            if !self
                .remember_verified_submit_delivery(id, key, &digest, &target)
                .await?
            {
                return Ok(VerifiedSubmitOutcome::Unverified);
            }
            sleep(ENTER_GAP).await;
        }

        let Some(current) = self.load(id).await? else {
            return Ok(VerifiedSubmitOutcome::Unverified);
        };
        if self.verified_submit_target(&current) != target
            || !current
                .unresolved_writes
                .get(key)
                .is_some_and(|entry| allows_enter(entry, &digest, &target))
        {
            return Ok(VerifiedSubmitOutcome::Unverified);
        }
        let enter = Step {
            kind: Kind::Key,
            payload: "enter".into(),
            submit: false,
        };
        if !matches!(
            runtime.write(&terminal, &enter).await,
            Ok(Delivery::Delivered)
        ) {
            return Ok(VerifiedSubmitOutcome::Unverified);
        }
        if matches!(final_composer(probe, &terminal).await, ComposerState::Empty) {
            self.clear(id, key).await?;
            return Ok(VerifiedSubmitOutcome::Verified);
        }
        Ok(VerifiedSubmitOutcome::Unverified)
    }

    fn verified_submit_target(&self, terminal: &Terminal) -> String {
        fingerprint(
            &json!([
                self.leases.epoch().to_string(),
                terminal.attempt_generation,
                terminal.state.as_str(),
                terminal.machine_id,
                terminal.host_epoch,
                terminal.locator_key,
            ])
            .to_string(),
        )
    }

    async fn remember_verified_submit_delivery(
        &self,
        id: Uuid,
        key: &str,
        digest: &str,
        target: &str,
    ) -> Result<bool, Refusal> {
        // Mark the existing latch only after the text acknowledgement. A crash
        // or ambiguous write before this point leaves the key non-resumable.
        self.pool
            .transaction(None, async |tx| {
                let Some(mut current) = repository::get_for_update(tx, id).await? else {
                    return Ok(false);
                };
                if self.verified_submit_target(&current) != target {
                    return Ok(false);
                }
                let Some(entry) = current
                    .unresolved_writes
                    .get_mut(key)
                    .and_then(Value::as_object_mut)
                else {
                    return Ok(false);
                };
                if entry.get("payload_fingerprint").and_then(Value::as_str) != Some(digest) {
                    return Ok(false);
                }
                entry.insert(TEXT_DELIVERED.into(), target.into());
                if ascii_json_len(&current.unresolved_writes.to_string())
                    > UNRESOLVED_MAX_SERIALIZED_BYTES
                {
                    return Ok(false);
                }
                repository::set_unresolved_writes(tx, id, &current.unresolved_writes).await?;
                Ok(true)
            })
            .await
    }
}

fn allows_enter(entry: &Value, digest: &str, target: &str) -> bool {
    entry.get("payload_fingerprint").and_then(Value::as_str) == Some(digest)
        && entry.get(TEXT_DELIVERED).and_then(Value::as_str) == Some(target)
}

async fn read_composer(probe: &dyn ComposerProbe, terminal: &Terminal) -> ComposerState {
    timeout(PROBE_TIMEOUT, probe.read(terminal))
        .await
        .unwrap_or(ComposerState::Unreadable)
}

async fn final_composer(probe: &dyn ComposerProbe, terminal: &Terminal) -> ComposerState {
    let deadline = Instant::now() + VERIFY_WINDOW;
    loop {
        let at_deadline = Instant::now() >= deadline;
        let frame = read_composer(probe, terminal).await;
        if at_deadline {
            return frame;
        }
        // The pre-write empty frame can survive the first post-Enter read.
        sleep_until((Instant::now() + VERIFY_POLL).min(deadline)).await;
    }
}
