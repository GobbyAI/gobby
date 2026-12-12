use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;

use regex::{Regex, RegexBuilder};
use serde_json::{Value, json};

fn live_work() -> Vec<u8> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let output = Command::new("uv")
        .args([
            "run",
            "--no-sync",
            "python",
            "-m",
            "tests.contracts.prepared_regex_work",
        ])
        .current_dir(root)
        .output()
        .expect("run the live regex proof generator");
    assert!(
        output.status.success(),
        "live regex proof generation failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn proof_rows() -> &'static [Value] {
    static ROWS: OnceLock<Vec<Value>> = OnceLock::new();
    ROWS.get_or_init(|| {
        let mut document: Value = serde_json::from_slice(&live_work()).expect("proof input JSON");
        let Value::Array(rows) = document["patterns"].take() else {
            panic!("missing proof rows");
        };
        assert!(!rows.is_empty(), "empty proof inventory");
        rows
    })
}

enum Engine {
    Linear(Regex),
    Fallback(fancy_regex::Regex),
}

impl Engine {
    fn is_match(&self, subject: &str) -> bool {
        match self {
            Self::Linear(regex) => regex.is_match(subject),
            Self::Fallback(regex) => regex.is_match(subject).expect("fallback match"),
        }
    }

    fn find(&self, subject: &str) -> Option<(usize, usize)> {
        match self {
            Self::Linear(regex) => regex
                .find(subject)
                .map(|found| (found.start(), found.end())),
            Self::Fallback(regex) => regex
                .find(subject)
                .expect("fallback match")
                .map(|found| (found.start(), found.end())),
        }
    }
}

/// `regex` compiles every row. Only a row whose frozen disposition is `fallback` may go on to
/// `fancy-regex`, and only after `regex` refuses it.
fn compile(row: &Value) -> Result<Engine, String> {
    let pattern = row["text"].as_str().expect("pattern text");
    let configured = match row["mode"].as_str().expect("mode") {
        "search" => pattern.to_owned(),
        "fullmatch" => format!(r"\A(?:{pattern})\z"),
        mode => panic!("unsupported rule proof mode {mode}"),
    };
    let case_insensitive = row["flags"]["case_insensitive"]
        .as_bool()
        .expect("case flag");
    let multi_line = row["flags"]["multi_line"].as_bool().expect("line flag");
    let refused = match RegexBuilder::new(&configured)
        .case_insensitive(case_insensitive)
        .multi_line(multi_line)
        .build()
    {
        Ok(regex) => return Ok(Engine::Linear(regex)),
        Err(error) => error,
    };
    if row["disposition"] != "fallback" {
        return Err(refused.to_string());
    }
    // fancy-regex 0.11 has no flag setters, so the flags go inline.
    let mut flagged = configured;
    if case_insensitive {
        flagged = format!("(?i:{flagged})");
    }
    if multi_line {
        flagged = format!("(?m:{flagged})");
    }
    fancy_regex::Regex::new(&flagged)
        .map(Engine::Fallback)
        .map_err(|error| error.to_string())
}

fn observable(regex: &Engine, consumer: &str, subject: &str) -> Value {
    match consumer {
        "BOOL" | "FULLMATCH" | "FULLMATCH-PATH" => json!(regex.is_match(subject)),
        "SPAN-ALLOWLIST" => regex.find(subject).map_or(Value::Null, |(start, end)| {
            json!([
                subject[..start].chars().count(),
                subject[..end].chars().count()
            ])
        }),
        _ => panic!("missing observable for rule proof consumer {consumer}"),
    }
}

/// Python's `\s` matches U+001C to U+001F; the Python half is in tests/contracts/test_prepared_regex.py.
#[test]
fn information_separators_are_not_rust_whitespace() {
    let linear = Regex::new(r"q\s").expect("linear pattern");
    let fallback = fancy_regex::Regex::new(r"q(?=\s)").expect("fallback pattern");
    assert!(linear.is_match("q "));
    assert!(fallback.is_match("q ").expect("fallback match"));
    for subject in ["q\u{1c}", "q\u{1d}", "q\u{1e}", "q\u{1f}"] {
        assert!(!linear.is_match(subject), "{subject:?}");
        assert!(
            !fallback.is_match(subject).expect("fallback match"),
            "{subject:?}"
        );
    }
}

#[test]
fn only_a_fallback_row_reaches_the_second_engine() {
    let row = |disposition: &str| {
        json!({
            "text": "q(?=syn)",
            "mode": "search",
            "flags": {"case_insensitive": false, "multi_line": false},
            "disposition": disposition,
        })
    };
    assert!(matches!(compile(&row("fallback")), Ok(Engine::Fallback(_))));
    assert!(compile(&row("rewrite")).is_err());
}

#[test]
fn every_rule_pattern_compiles() {
    let invalid: Vec<_> = proof_rows()
        .iter()
        .filter(|row| compile(row).is_err())
        .map(|row| format!("{} {}", row["source"], row["location"]))
        .collect();
    assert!(invalid.is_empty(), "uncompiled patterns: {invalid:?}");
}

#[test]
fn changed_patterns_preserve_consumer_observables() {
    for row in proof_rows() {
        let regex = compile(row)
            .unwrap_or_else(|error| panic!("{} {}: {error}", row["source"], row["location"]));
        let consumer = row["consumer"].as_str().expect("consumer");
        let probes = row["probes"].as_array().expect("probes");
        let expected = row["expected"].as_array().expect("expected observables");
        assert!(!probes.is_empty(), "{} has no probes", row["location"]);
        assert_eq!(
            probes.len(),
            expected.len(),
            "{} probe count",
            row["location"]
        );
        for (subject, value) in probes.iter().zip(expected) {
            let subject = subject.as_str().expect("probe string");
            assert_eq!(
                observable(&regex, consumer, subject),
                *value,
                "{} {} for subject {subject:?}",
                row["source"],
                row["location"],
            );
        }
    }
}
