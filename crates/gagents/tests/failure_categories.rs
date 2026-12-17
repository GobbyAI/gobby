//! Witnesses for the native failure categories against `src/gobby/failure_categories.py`
//! and the recorded oracle `tests/port/fixtures/ag2/failure_categories.json`.

use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;

use gobby_agents::failure_categories::{
    EXCEPTION_DEFAULT, FAILURE_DEFAULT, FailureCategory, ValidationStatus, classify_exception,
    classify_failure, persisted_review_status,
};

/// A test error whose source is another static node, so chains and cycles can be built.
struct Node {
    message: &'static str,
    next: Option<&'static Node>,
}

impl fmt::Debug for Node {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message)
    }
}

impl fmt::Display for Node {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message)
    }
}

impl Error for Node {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        let next: &'static Node = self.next?;
        Some(next)
    }
}

static CAUSE: Node = Node {
    message: "connection refused",
    next: None,
};
static CAUSED: Node = Node {
    message: "operation failed",
    next: Some(&CAUSE),
};
static CYCLE_A: Node = Node {
    message: "operation failed",
    next: Some(&CYCLE_B),
};
static CYCLE_B: Node = Node {
    message: "connection refused",
    next: Some(&CYCLE_A),
};
static SELF_LOOP: Node = Node {
    message: "operation failed",
    next: Some(&SELF_LOOP),
};
static DEEP_C: Node = Node {
    message: "deadline exceeded",
    next: None,
};
static DEEP_B: Node = Node {
    message: "retrying",
    next: Some(&DEEP_C),
};
static DEEP_A: Node = Node {
    message: "step failed",
    next: Some(&DEEP_B),
};
static SPLIT_B: Node = Node {
    message: "sync",
    next: None,
};
static SPLIT_A: Node = Node {
    message: "uv",
    next: Some(&SPLIT_B),
};
static LONE: Node = Node {
    message: "boom",
    next: None,
};

fn text(text: &str) -> &'static str {
    classify_failure(Some(text), None, false, FAILURE_DEFAULT).as_str()
}

fn text_or(text: &str, default: FailureCategory) -> &'static str {
    classify_failure(Some(text), None, false, default).as_str()
}

fn command(command: &str, text: Option<&str>) -> &'static str {
    classify_failure(text, Some(command), false, FAILURE_DEFAULT).as_str()
}

#[test]
fn category_strings_match_python() {
    assert_eq!(
        FailureCategory::ALL.map(FailureCategory::as_str),
        [
            "environment",
            "dependency",
            "code",
            "test",
            "provider",
            "timeout"
        ]
    );
}

#[test]
fn infrastructure_categories_are_the_four_non_verdict_categories() {
    let infrastructure: Vec<&str> = FailureCategory::ALL
        .into_iter()
        .filter(|category| category.is_infrastructure())
        .map(FailureCategory::as_str)
        .collect();
    assert_eq!(
        infrastructure,
        ["environment", "dependency", "provider", "timeout"]
    );
}

#[test]
fn defaults_are_code_for_failures_and_provider_for_errors() {
    assert_eq!(
        [FAILURE_DEFAULT.as_str(), EXCEPTION_DEFAULT.as_str()],
        ["code", "provider"]
    );
}

#[test]
fn persisted_review_status_covers_every_cell() {
    let mut cells = Vec::new();
    for status in ValidationStatus::ALL {
        let categories = std::iter::once(None).chain(FailureCategory::ALL.map(Some));
        for category in categories {
            cells.push((
                status.as_str(),
                category.map_or("none", FailureCategory::as_str),
                persisted_review_status(status, category).as_str(),
            ));
        }
    }
    let expected = [
        ("valid", "none", "valid"),
        ("valid", "environment", "valid"),
        ("valid", "dependency", "valid"),
        ("valid", "code", "valid"),
        ("valid", "test", "valid"),
        ("valid", "provider", "valid"),
        ("valid", "timeout", "valid"),
        ("invalid", "none", "invalid"),
        ("invalid", "environment", "error"),
        ("invalid", "dependency", "error"),
        ("invalid", "code", "invalid"),
        ("invalid", "test", "invalid"),
        ("invalid", "provider", "error"),
        ("invalid", "timeout", "error"),
        ("pending", "none", "pending"),
        ("pending", "environment", "pending"),
        ("pending", "dependency", "pending"),
        ("pending", "code", "pending"),
        ("pending", "test", "pending"),
        ("pending", "provider", "pending"),
        ("pending", "timeout", "pending"),
        ("error", "none", "error"),
        ("error", "environment", "error"),
        ("error", "dependency", "error"),
        ("error", "code", "error"),
        ("error", "test", "error"),
        ("error", "provider", "error"),
        ("error", "timeout", "error"),
    ];
    assert_eq!(cells, expected);
}

#[test]
fn recorded_oracle_replays() {
    let recorded: BTreeMap<String, String> = serde_json::from_str(include_str!(
        "../../../tests/port/fixtures/ag2/failure_categories.json"
    ))
    .expect("recorded oracle parses");
    let observed: BTreeMap<String, String> = [
        ("code", command("ruff", Some("lint diagnostic"))),
        ("test", command("pytest", Some("assertion failed"))),
        ("environment", text("connection refused")),
        ("dependency", text("dependency resolution failed")),
        ("provider", text("rate limit")),
        (
            "timeout",
            classify_failure(Some("operation failed"), None, true, FAILURE_DEFAULT).as_str(),
        ),
        (
            "timeout_precedence",
            classify_failure(Some("rate limit"), None, true, FAILURE_DEFAULT).as_str(),
        ),
        (
            "provider_precedence",
            text("rate limit; connection refused"),
        ),
        (
            "dependency_precedence",
            text("dependency resolution; connection refused"),
        ),
        (
            "empty",
            classify_failure(None, None, false, FAILURE_DEFAULT).as_str(),
        ),
        (
            "exception_cause",
            classify_exception(&CAUSED, EXCEPTION_DEFAULT).as_str(),
        ),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_owned(), value.to_owned()))
    .collect();
    assert_eq!(observed, recorded);
}

#[test]
fn every_text_marker_matches_in_upper_case() {
    let markers = [
        ("MAXIMUM NUMBER OF TURNS", "timeout"),
        ("MAX_TURNS", "timeout"),
        ("TIMED OUT", "timeout"),
        ("TIMEOUT", "timeout"),
        ("DEADLINE EXCEEDED", "timeout"),
        ("HTTP 429", "provider"),
        ("STATUS 429", "provider"),
        ("429 TOO MANY REQUESTS", "provider"),
        ("RATE LIMIT", "provider"),
        ("RATE_LIMIT", "provider"),
        ("PROVIDER STARTUP FAILED", "provider"),
        ("PROVIDER_STARTUP_FAILED", "provider"),
        ("OVERLOADED_ERROR", "provider"),
        ("UV SYNC", "dependency"),
        ("PIP INSTALL", "dependency"),
        ("DEPENDENCY RESOLUTION", "dependency"),
        ("FAILED TO RESOLVE DEPENDENCIES", "dependency"),
        ("NO MATCHING DISTRIBUTION FOUND", "dependency"),
        ("FAILED TO BUILD WHEEL", "dependency"),
        ("PACKAGE NOT FOUND", "dependency"),
        ("CONNECTION REFUSED", "environment"),
        ("COULD NOT CONNECT", "environment"),
        ("COMMAND NOT FOUND", "environment"),
        ("NO SUCH FILE OR DIRECTORY", "environment"),
        ("NOT A GIT REPOSITORY", "environment"),
        ("WORKTREE SETUP", "environment"),
        ("WORKTREE NOT FOUND", "environment"),
        ("BOOTSTRAP_ACCOUNTING_STALL", "environment"),
    ];
    let observed: Vec<(&str, &str)> = markers
        .iter()
        .map(|(marker, _)| (*marker, text(marker)))
        .collect();
    assert_eq!(observed, markers);
}

#[test]
fn timed_out_wins_over_a_test_command() {
    assert_eq!(
        classify_failure(Some("tests failed"), Some("pytest"), true, FAILURE_DEFAULT).as_str(),
        "timeout"
    );
}

#[test]
fn the_command_joins_the_text_on_its_own_line() {
    assert_eq!(
        [
            command("uv sync --frozen", None),
            command("timed", Some("out")),
            command("PYTEST -q", None),
        ],
        ["dependency", "code", "test"]
    );
}

#[test]
fn every_test_command_marker_classifies_as_test() {
    let commands = ["pytest", "unittest", "npm test", "pnpm test", "vitest"];
    assert_eq!(
        commands.map(|marker| command(marker, Some("boom"))),
        ["test"; 5]
    );
}

#[test]
fn every_code_command_marker_beats_failed_tests_in_the_text() {
    let commands = ["ruff", "mypy", "pyright", "tsc", "eslint"];
    assert_eq!(
        commands.map(|marker| command(marker, Some("tests failed"))),
        ["code"; 5]
    );
}

#[test]
fn a_code_command_without_a_test_marker_is_code() {
    assert_eq!(
        classify_failure(None, Some("eslint src"), false, FailureCategory::Test).as_str(),
        "code"
    );
}

#[test]
fn a_test_command_marker_wins_over_a_code_command_marker() {
    assert_eq!(command("pytest --mypy", None), "test");
}

#[test]
fn command_markers_in_the_text_alone_fall_to_the_default() {
    assert_eq!(
        [
            text_or("vitest run", FailureCategory::Environment),
            text_or("eslint error", FailureCategory::Environment),
        ],
        ["environment", "environment"]
    );
}

#[test]
fn failed_tests_in_the_text_without_a_command_are_test() {
    assert_eq!(
        [
            text_or("2 tests failed", FailureCategory::Environment),
            text_or("test failed", FailureCategory::Environment),
            text_or("pytest exited 1", FailureCategory::Environment),
        ],
        ["test", "test", "test"]
    );
}

#[test]
fn an_unmatched_failure_returns_the_callers_default() {
    assert_eq!(
        [
            text_or("something odd", FailureCategory::Dependency),
            classify_failure(None, None, false, FailureCategory::Timeout).as_str(),
        ],
        ["dependency", "timeout"]
    );
}

#[test]
fn an_error_chain_is_classified_through_every_source() {
    assert_eq!(
        [
            classify_exception(&DEEP_A, EXCEPTION_DEFAULT).as_str(),
            classify_exception(&SPLIT_A, FailureCategory::Code).as_str(),
            classify_exception(&LONE, EXCEPTION_DEFAULT).as_str(),
        ],
        ["timeout", "code", "provider"]
    );
}

#[test]
fn an_error_source_cycle_stops_after_each_error_once() {
    assert_eq!(
        [
            classify_exception(&CYCLE_A, FailureCategory::Code).as_str(),
            classify_exception(&SELF_LOOP, FailureCategory::Code).as_str(),
        ],
        ["environment", "code"]
    );
}
