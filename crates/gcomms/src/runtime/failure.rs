//! Why a channel did not activate: the failure's own text, its class, and whether a retry can
//! outlast it.

use gobby_core::postgres_pool::{PoolError, TransactionError};
use gobby_core::redaction::redact_and_bound;
use uuid::Uuid;

use super::{ActivationError, ChannelRuntime, INIT_ERROR_MAX_CHARS};
use crate::adapter::AdapterError;
use crate::store::StoreError;

/// SQLSTATEs outside classes 08, 40 and 53 that Python's `is_pool_unavailable` retries.
const OUTAGE_SQLSTATES: [&str; 4] = ["57P01", "57P02", "57P03", "57P05"];

/// The class of an activation failure. It names no detail, so any caller may read it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind {
    /// The channel's own settings, or its type.
    Configuration,
    /// The platform answered with a failure.
    Refused,
    /// The platform or the hub could not be reached.
    Unreachable,
}

impl FailureKind {
    /// The class as a channel answer names it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Configuration => "configuration",
            Self::Refused => "refused",
            Self::Unreachable => "unreachable",
        }
    }
}

/// A channel's last activation failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InitFailure {
    pub(super) channel_id: Uuid,
    /// The failure's own text, redacted and bounded. It can carry platform text.
    pub detail: String,
    pub kind: FailureKind,
}

impl InitFailure {
    pub(super) fn new(channel_id: Uuid, detail: &str, kind: FailureKind) -> Self {
        let detail = if detail.is_empty() { "Error" } else { detail };
        let detail = redact_and_bound(detail, INIT_ERROR_MAX_CHARS)
            .unwrap_or_else(|_| detail.chars().take(INIT_ERROR_MAX_CHARS).collect());
        Self {
            channel_id,
            detail,
            kind,
        }
    }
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

pub(super) fn activation_kind(error: &ActivationError) -> FailureKind {
    match error {
        ActivationError::Adapter(AdapterError::Transient(_)) => FailureKind::Unreachable,
        ActivationError::Adapter(AdapterError::Platform(_) | AdapterError::Malformed) => {
            FailureKind::Refused
        }
        ActivationError::Adapter(AdapterError::Config(_) | AdapterError::Unsupported)
        | ActivationError::NoAdapter(_)
        | ActivationError::Superseded => FailureKind::Configuration,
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
