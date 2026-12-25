//! Peak memory of one bounded validation render (#26879, security M2), for docs/port/record.md.
//!
//! The validation budget bounds what a render may build: every regex program pays its size
//! class before it is built, and every searched byte pays before the search. These witnesses
//! spend one whole budget on the costliest admitted shapes, each in its own process, and the
//! measurement compares each process's peak resident set with a baseline process that renders
//! one trivial template. The workspace forbids `unsafe`, so no counting allocator is used: the
//! peak comes from `/usr/bin/time -l` (macOS), which re-runs this binary on one witness.

#[cfg(target_os = "macos")]
use std::process::Command;

use gobby_workflows::rule_validation::{RuleValidationReport, ValidationContext, validate_rule};
use serde_json::{Map, Value, json};

/// The most a witness's peak may exceed the baseline's: a tenth of what a budget of 100,000
/// fuel would allow at the regex crate's default program limit.
#[cfg(target_os = "macos")]
const PEAK_GROWTH_LIMIT: u64 = 64 * 1024 * 1024;

/// The smallest program size class, the 256-fuel floor.
const SMALLEST_CLASS: usize = 16 * 1024;

/// The largest program size class, the validation render's bound.
const LARGEST_CLASS: usize = 256 * 1024;

/// Passes of the program loops: more than the budget can pay for at the floor (100,000 over
/// 256 is about 390), so each loop ends in the work limit with its programs built.
const PROGRAM_LOOP: usize = 1_000;

/// Subject pairs of the scan witness: 11,600 bytes at 8 fuel each, with the largest class's
/// compile charges, stay inside one budget.
const SCAN_PAIRS: usize = 5_800;

const WORK_LIMIT: &str = "template work limit exceeded";

#[cfg(target_os = "macos")]
const WITNESSES: [&str; 3] = [
    "linear_programs_witness",
    "fallback_programs_witness",
    "scan_witness",
];

fn block(reason: &str) -> Value {
    json!({"event": "before_tool", "effects": [{"type": "block", "reason": reason}]})
}

async fn validate(reason: &str, pairs: &[(&str, Value)]) -> RuleValidationReport {
    let mut variables = Map::new();
    for (name, value) in pairs {
        variables.insert((*name).to_owned(), value.clone());
    }
    validate_rule(
        &block(reason),
        "fixture-memory",
        &ValidationContext { variables },
    )
    .await
}

/// The largest count for which `pattern_of(count)` builds on the linear engine within `limit`.
fn largest_within(limit: usize, pattern_of: impl Fn(usize) -> String) -> usize {
    let fits = |count: usize| {
        !matches!(
            regex::RegexBuilder::new(&pattern_of(count))
                .size_limit(limit)
                .build(),
            Err(regex::Error::CompiledTooBig(_))
        )
    };
    let (mut low, mut high) = (0usize, 100_000usize);
    while low + 1 < high {
        let mid = (low + high) / 2;
        if fits(mid) {
            low = mid;
        } else {
            high = mid;
        }
    }
    low
}

/// A loop compiling a distinct pattern per pass, each just within the smallest class, until
/// the budget runs out. `prefix` puts the pattern on the fallback path when it is a lookahead.
async fn program_loop(prefix: &str) {
    // The widest pass number is three digits; sizing with them keeps every pass in the class.
    let count = largest_within(SMALLEST_CLASS, |count| format!("(?:[ab]{{{count}}}999)"));
    let reason = format!(
        "{{% for i in range({PROGRAM_LOOP}) %}}\
         {{{{ 'a' | regex_search('{prefix}[ab]{{{count}}}' ~ i) }}}}{{% endfor %}}"
    );
    let report = validate(&reason, &[]).await;
    let messages: Vec<_> = report.issues.iter().map(|issue| &issue.message).collect();
    assert!(
        messages.iter().any(|message| message.contains(WORK_LIMIT)),
        "the loop did not spend the budget: {messages:?}"
    );
}

#[tokio::test]
#[ignore = "run by validation_peak_memory"]
async fn baseline_witness() {
    assert!(validate("{{ 'a' | upper }}", &[]).await.valid());
}

#[tokio::test]
#[ignore = "run by validation_peak_memory"]
async fn linear_programs_witness() {
    program_loop("").await;
}

#[tokio::test]
#[ignore = "run by validation_peak_memory"]
async fn fallback_programs_witness() {
    program_loop("(?=a)").await;
}

/// The pattern whose lazy DFA gains the most states per scanned byte, built in the largest
/// class, over the longest subject the budget admits with it.
#[tokio::test]
#[ignore = "run by validation_peak_memory"]
async fn scan_witness() {
    let count = largest_within(LARGEST_CLASS, |count| format!("[ab]*a[ab]{{{count}}}"));
    let pattern = format!("[ab]*a[ab]{{{count}}}");
    let subject = "ab".repeat(SCAN_PAIRS);
    let report = validate(
        "{{ s | regex_search(p) }}",
        &[("s", json!(subject)), ("p", json!(pattern))],
    )
    .await;
    assert!(
        report.valid(),
        "the scan was not admitted: {:?}",
        report.issues
    );
}

/// The peak resident set, in bytes, of this binary running the witness `name` alone.
#[cfg(target_os = "macos")]
fn peak_of(name: &str) -> u64 {
    let binary = std::env::current_exe().expect("test binary path");
    let output = Command::new("/usr/bin/time")
        .arg("-l")
        .arg(binary)
        .args([
            "--exact",
            name,
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .output()
        .expect("/usr/bin/time runs");
    assert!(output.status.success(), "witness {name} failed");
    let report = String::from_utf8_lossy(&output.stderr);
    report
        .lines()
        .find(|line| line.contains("maximum resident set size"))
        .and_then(|line| line.split_whitespace().next())
        .and_then(|bytes| bytes.parse().ok())
        .expect("a peak resident set size in the time report")
}

#[test]
#[cfg(target_os = "macos")]
#[ignore = "measurement for docs/port/record.md; run explicitly"]
fn validation_peak_memory() {
    let load = Command::new("uptime").output().expect("uptime runs");
    println!("load: {}", String::from_utf8_lossy(&load.stdout).trim());
    let baseline = peak_of("baseline_witness");
    println!("baseline peak: {baseline} bytes");
    for name in WITNESSES {
        let peak = peak_of(name);
        let growth = peak.saturating_sub(baseline);
        println!("{name}: peak {peak} bytes, {growth} over the baseline");
        assert!(
            growth <= PEAK_GROWTH_LIMIT,
            "{name} grew {growth} bytes past the baseline"
        );
    }
}
