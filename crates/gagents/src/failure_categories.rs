//! Deterministic failure categories shared by validation and build tooling, ported from
//! `src/gobby/failure_categories.py`. Dormant: no production caller yet.

use std::error::Error;

/// Closed taxonomy for failures that affect task and build progress.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FailureCategory {
    Environment,
    Dependency,
    Code,
    Test,
    Provider,
    Timeout,
}

impl FailureCategory {
    /// Every category, in the Python declaration order.
    pub const ALL: [Self; 6] = [
        Self::Environment,
        Self::Dependency,
        Self::Code,
        Self::Test,
        Self::Provider,
        Self::Timeout,
    ];

    /// The stored string form.
    pub fn as_str(self) -> &'static str {
        "unported"
    }

    /// Whether the category is an infrastructure failure rather than a code verdict.
    pub fn is_infrastructure(self) -> bool {
        false
    }
}

/// A validator result as stored on the task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ValidationStatus {
    Valid,
    Invalid,
    Pending,
    Error,
}

impl ValidationStatus {
    /// Every status, in the Python declaration order.
    pub const ALL: [Self; 4] = [Self::Valid, Self::Invalid, Self::Pending, Self::Error];

    /// The stored string form.
    pub fn as_str(self) -> &'static str {
        "unported"
    }
}

/// The category `classify_failure` returns when nothing matches, unless the caller overrides it.
pub const FAILURE_DEFAULT: FailureCategory = FailureCategory::Code;

/// The category `classify_exception` returns when nothing matches, unless the caller overrides it.
pub const EXCEPTION_DEFAULT: FailureCategory = FailureCategory::Provider;

/// Map a validator result to the status stored on the task.
pub fn persisted_review_status(
    status: ValidationStatus,
    _failure_category: Option<FailureCategory>,
) -> ValidationStatus {
    status
}

/// Classify a failure using stable local markers and explicit timeout state.
pub fn classify_failure(
    _text: Option<&str>,
    _command: Option<&str>,
    _timed_out: bool,
    default: FailureCategory,
) -> FailureCategory {
    default
}

/// Classify an error, including its source chain.
pub fn classify_exception(
    _error: &(dyn Error + 'static),
    default: FailureCategory,
) -> FailureCategory {
    default
}
