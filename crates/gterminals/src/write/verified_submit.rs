//! Dormant verified text submission through the terminal write coordinator.

use uuid::Uuid;

use super::{BoxFuture, Coordinator, Refusal, Terminal};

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
    fn read<'a>(&'a self, terminal: &'a Terminal) -> BoxFuture<'a, ComposerState>;
}

#[derive(Debug, PartialEq, Eq)]
pub enum VerifiedSubmitOutcome {
    Verified,
    Unverified,
    ComposerOccupied,
    ComposerUnknown,
    Unavailable,
}

impl Coordinator {
    pub async fn submit_verified(
        &self,
        _request: VerifiedSubmitRequest,
        _probe: &dyn ComposerProbe,
    ) -> Result<VerifiedSubmitOutcome, Refusal> {
        Ok(VerifiedSubmitOutcome::Unavailable)
    }
}
