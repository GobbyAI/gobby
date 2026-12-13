//! Correlate Claude output deliveries and terminal notices with a run in this turn.

use gobby_sessions::transcripts::protocol::ParsedMessage;
use time::OffsetDateTime;

use super::{AssembledRun, PendingCall};

pub(super) fn bind_background(_run: &mut AssembledRun, _pending: &PendingCall, _call_id: &str) {}

pub(super) fn recover_background(
    _runs: &mut [AssembledRun],
    _message: &ParsedMessage,
    _pending: Option<&PendingCall>,
    _at: OffsetDateTime,
    _order: u64,
) {
}
