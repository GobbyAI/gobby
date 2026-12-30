//! Why a channel did not activate: the failure's own text, and whether a retry can outlast it.

use gobby_core::postgres_pool::{PoolError, TransactionError};
use gobby_core::redaction::redact_and_bound;
use uuid::Uuid;

use super::{ActivationError, ChannelRuntime, INIT_ERROR_MAX_CHARS};
use crate::adapter::AdapterError;
use crate::store::StoreError;

/// SQLSTATEs outside classes 08, 40 and 53 that Python's `is_pool_unavailable` retries.
const OUTAGE_SQLSTATES: [&str; 4] = ["57P01", "57P02", "57P03", "57P05"];

/// What stands for a failure text that could not be redacted.
const WITHHELD: &str = "The channel did not start.";

/// A channel's last activation failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InitFailure {
    pub(super) channel_id: Uuid,
    /// The failure's own text, redacted and bounded. It can carry platform text.
    pub detail: String,
}

impl InitFailure {
    pub(super) fn new(channel_id: Uuid, detail: &str) -> Self {
        let detail = if detail.is_empty() { "Error" } else { detail };
        Self {
            channel_id,
            detail: shown(detail, INIT_ERROR_MAX_CHARS),
        }
    }
}

/// `detail` redacted and then cut to `max_chars`; never the text as it came.
fn shown(detail: &str, max_chars: usize) -> String {
    redact_and_bound(detail, max_chars).unwrap_or_else(|_| WITHHELD.to_owned())
}

impl ChannelRuntime {
    /// Why the channel `channel_id` last failed to activate under `name`.
    pub fn init_failure(&self, name: &str, channel_id: Uuid) -> Option<InitFailure> {
        let state = self.state();
        let failure = state.init_errors.get(name);
        failure
            .filter(|failure| failure.channel_id == channel_id)
            .cloned()
    }
}

/// The failure's own text, as Python's `str(error)` gives it.
pub(super) fn activation_detail(error: &ActivationError) -> String {
    match error {
        ActivationError::Adapter(
            AdapterError::Config(detail)
            | AdapterError::Platform(detail)
            | AdapterError::Transient(detail),
        ) => detail.clone(),
        other => other.to_string(),
    }
}

pub(super) fn activation_transient(error: &ActivationError) -> bool {
    matches!(error, ActivationError::Adapter(AdapterError::Transient(_)))
}

/// A hub outage, which the retry outlasts (Python's `is_pool_unavailable`).
pub(super) fn store_outage(error: &StoreError) -> bool {
    match error {
        StoreError::Pool(pool) | StoreError::Transaction(TransactionError::Pool(pool)) => {
            matches!(
                pool,
                PoolError::AcquireTimeout
                    | PoolError::Unavailable { .. }
                    | PoolError::RuntimeRoleUnavailable { .. }
            )
        }
        StoreError::Read(error) | StoreError::Transaction(TransactionError::Server(error)) => {
            match error.code() {
                Some(state) => {
                    let code = state.code();
                    ["08", "40", "53"]
                        .iter()
                        .any(|class| code.starts_with(class))
                        || OUTAGE_SQLSTATES.contains(&code)
                }
                None => error.is_closed(),
            }
        }
        StoreError::Transaction(_)
        | StoreError::Direction
        | StoreError::QuestionClaim(_)
        | StoreError::Insert
        | StoreError::Generation(_)
        | StoreError::MailboxConflict => false,
    }
}

/// A string as Python's `repr` quotes it: single quotes unless the text holds a single
/// quote and no double quote.
pub(crate) fn python_repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut repr = String::with_capacity(text.len() + 2);
    repr.push(quote);
    for character in text.chars() {
        match character {
            '\\' => repr.push_str("\\\\"),
            '\n' => repr.push_str("\\n"),
            '\r' => repr.push_str("\\r"),
            '\t' => repr.push_str("\\t"),
            c if c == quote => {
                repr.push('\\');
                repr.push(c);
            }
            c => repr.push(c),
        }
    }
    repr.push(quote);
    repr
}

#[cfg(test)]
mod tests {
    use super::{WITHHELD, shown};

    #[test]
    fn a_text_that_cannot_be_redacted_is_withheld() {
        assert_eq!(shown("synthetic private text", 1), WITHHELD);
    }
}
