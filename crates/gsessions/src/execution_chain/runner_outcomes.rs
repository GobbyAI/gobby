//! Recognize test-runner summaries in captured output.

use std::sync::LazyLock;

use regex::RegexSet;

static FAILURES: LazyLock<RegexSet> = LazyLock::new(|| {
    // Python's word class is letters, numbers and underscore. Rust's `\b`
    // also treats combining marks as word characters.
    RegexSet::new([
        r"(?i)(?:\A|[^\p{L}\p{N}_])[1-9]\d*[\s\x1c-\x1f&&[^\n]]+(?:failed|failures?|errors?)(?:\z|[^\p{L}\p{N}_])",
        r"(?m)^[\s\x1c-\x1f]*(?:FAILED[\s\x1c-\x1f]+[^\s\x1c-\x1f]|ERROR[\s\x1c-\x1f]+[^\s\x1c-\x1f]+::|---[\s\x1c-\x1f]+FAIL:|FAIL[\s\x1c-\x1f]+[^\s\x1c-\x1f]|test result:[\s\x1c-\x1f]*FAILED(?:\z|[^\p{L}\p{N}_]))",
        r"(?m)^[\s\x1c-\x1f]*Failing new (?:errors|issues) >= [\p{L}\p{N}_]+: [1-9]\d*(?:\z|[^\p{L}\p{N}_])",
    ])
    .expect("valid runner failure patterns")
});

static SUCCESSES: LazyLock<RegexSet> = LazyLock::new(|| {
    RegexSet::new([
        r"(?m)^[ \t]*test result:[ \t]*ok\.[ \t]*[1-9]\d* passed;[ \t]*0 failed[^\r\n]*\r?\n",
        r"(?m)^[ \t]*Summary[ \t]+\[[^\]\r\n]+\][ \t]+\d+ tests? run:[ \t]*[1-9]\d* passed(?:,[ \t]*(?:\d+ skipped|0 failed))*[ \t]*\r?\n",
        r"(?m)^(?:=+[ \t]+)?[1-9]\d* passed(?:,[ \t]*\d+ (?:skipped|deselected|xfailed|xpassed|warnings?))*[ \t]+in[ \t]+\d+(?:\.\d+)?s(?:[ \t]+\([\d:]+\))?[ \t=]*\r?\n",
        r"(?m)^Pytest:[ \t]*[1-9]\d* passed(?:,[ \t]*(?:0 failed|\d+ (?:skipped|deselected|xfailed|xpassed|warnings?)))*(?:[ \t]+in[ \t]+\d+(?:\.\d+)?s)?[ \t]*\r?\n",
    ])
    .expect("valid runner success patterns")
});

/// Whether the output includes a test-runner failure summary.
pub fn runner_reported_failures(output: Option<&str>) -> bool {
    output.is_some_and(|output| FAILURES.is_match(output))
}

/// Whether the output includes a complete test-runner success line.
///
/// A failure can also appear in the same output. Check failures first when
/// using these matchers to decide the outcome of a run.
pub fn runner_reported_success(output: Option<&str>) -> bool {
    output.is_some_and(|output| SUCCESSES.is_match(output))
}

#[cfg(test)]
mod tests;
