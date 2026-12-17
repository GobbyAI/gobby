//! Deterministic failure categories shared by validation and build tooling, ported from
//! `src/gobby/failure_categories.py`. Dormant: no production caller yet.

use std::collections::HashSet;
use std::error::Error;

const TIMEOUT_MARKERS: [&str; 5] = [
    "maximum number of turns",
    "max_turns",
    "timed out",
    "timeout",
    "deadline exceeded",
];
const PROVIDER_MARKERS: [&str; 8] = [
    "http 429",
    "status 429",
    "429 too many requests",
    "rate limit",
    "rate_limit",
    "provider startup failed",
    "provider_startup_failed",
    "overloaded_error",
];
const DEPENDENCY_MARKERS: [&str; 7] = [
    "uv sync",
    "pip install",
    "dependency resolution",
    "failed to resolve dependencies",
    "no matching distribution found",
    "failed to build wheel",
    "package not found",
];
const ENVIRONMENT_MARKERS: [&str; 8] = [
    "connection refused",
    "could not connect",
    "command not found",
    "no such file or directory",
    "not a git repository",
    "worktree setup",
    "worktree not found",
    "bootstrap_accounting_stall",
];
const TEST_COMMAND_MARKERS: [&str; 5] = ["pytest", "unittest", "npm test", "pnpm test", "vitest"];
const CODE_COMMAND_MARKERS: [&str; 5] = ["ruff", "mypy", "pyright", "tsc", "eslint"];
const FAILED_TEST_MARKERS: [&str; 3] = ["pytest", "test failed", "tests failed"];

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
        match self {
            Self::Environment => "environment",
            Self::Dependency => "dependency",
            Self::Code => "code",
            Self::Test => "test",
            Self::Provider => "provider",
            Self::Timeout => "timeout",
        }
    }

    /// Whether the category is an infrastructure failure rather than a code verdict.
    pub fn is_infrastructure(self) -> bool {
        match self {
            Self::Environment | Self::Dependency | Self::Provider | Self::Timeout => true,
            Self::Code | Self::Test => false,
        }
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
        match self {
            Self::Valid => "valid",
            Self::Invalid => "invalid",
            Self::Pending => "pending",
            Self::Error => "error",
        }
    }
}

/// The category `classify_failure` returns when nothing matches, unless the caller overrides it.
pub const FAILURE_DEFAULT: FailureCategory = FailureCategory::Code;

/// The category `classify_exception` returns when nothing matches, unless the caller overrides it.
pub const EXCEPTION_DEFAULT: FailureCategory = FailureCategory::Provider;

/// Map a validator result to the status stored on the task.
pub fn persisted_review_status(
    status: ValidationStatus,
    failure_category: Option<FailureCategory>,
) -> ValidationStatus {
    if status == ValidationStatus::Invalid
        && failure_category.is_some_and(FailureCategory::is_infrastructure)
    {
        return ValidationStatus::Error;
    }
    status
}

fn has_marker(text: &str, markers: &[&str]) -> bool {
    markers.iter().any(|marker| text.contains(marker))
}

/// Classify a failure using stable local markers and explicit timeout state.
pub fn classify_failure(
    text: Option<&str>,
    command: Option<&str>,
    timed_out: bool,
    default: FailureCategory,
) -> FailureCategory {
    if timed_out {
        return FailureCategory::Timeout;
    }
    let command = command.unwrap_or_default().to_lowercase();
    let combined = format!("{command}\n{}", text.unwrap_or_default().to_lowercase());
    if has_marker(&combined, &TIMEOUT_MARKERS) {
        FailureCategory::Timeout
    } else if has_marker(&combined, &PROVIDER_MARKERS) {
        FailureCategory::Provider
    } else if has_marker(&combined, &DEPENDENCY_MARKERS) {
        FailureCategory::Dependency
    } else if has_marker(&combined, &ENVIRONMENT_MARKERS) {
        FailureCategory::Environment
    } else if has_marker(&command, &TEST_COMMAND_MARKERS) {
        FailureCategory::Test
    } else if has_marker(&command, &CODE_COMMAND_MARKERS) {
        FailureCategory::Code
    } else if has_marker(&combined, &FAILED_TEST_MARKERS) {
        FailureCategory::Test
    } else {
        default
    }
}

/// Classify an error, including its source chain.
pub fn classify_exception(
    error: &(dyn Error + 'static),
    default: FailureCategory,
) -> FailureCategory {
    let mut messages = Vec::new();
    // The whole pointer, type included: an error may share its address with its first field.
    let mut seen: HashSet<*const (dyn Error + 'static)> = HashSet::new();
    let mut current = Some(error);
    while let Some(error) = current.filter(|error| seen.insert(std::ptr::from_ref(*error))) {
        messages.push(error.to_string());
        current = error.source();
    }
    classify_failure(Some(&messages.join("\n")), None, false, default)
}
