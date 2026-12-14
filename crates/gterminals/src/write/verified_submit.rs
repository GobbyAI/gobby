//! Dormant verified text submission through the terminal write coordinator.

use std::time::Duration;

use serde_json::json;
use tokio::time::{Instant, sleep, sleep_until, timeout};
use uuid::Uuid;

use super::{
    BoxFuture, Coordinator, Delivery, Kind, Origin, Refusal, Stage, Step, Terminal, fingerprint,
};

const ENTER_GAP: Duration = Duration::from_millis(1_500);
const VERIFY_WINDOW: Duration = Duration::from_secs(2);
const VERIFY_POLL: Duration = Duration::from_millis(100);
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// A fresh text submission for a terminal the caller has already authorized.
pub struct VerifiedSubmitRequest {
    pub terminal_id: Uuid,
    pub action_key: String,
    pub idempotency_key: String,
    pub text: String,
}

pub enum ComposerState {
    Empty,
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

impl Coordinator {
    /// Submit once under the terminal write lock and require a positive final
    /// composer read before clearing the write-ahead latch.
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
        if let Some(entry) = terminal.unresolved_writes.get(key) {
            if entry
                .get("payload_fingerprint")
                .and_then(serde_json::Value::as_str)
                != Some(digest.as_str())
            {
                return Err(Refusal::IdempotencyConflict);
            }
            return Ok(VerifiedSubmitOutcome::Unverified);
        }
        let runtime = self.runtime_for(&terminal)?;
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

        sleep(ENTER_GAP).await;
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
