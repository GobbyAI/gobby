//! Verification refresh selects evidence and publishes only the marker's verification section.

use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::PathBuf;

use gobby_projects::verification::{Synthesis, VerificationRefresh};
use serde_json::{Value, json};
use tempfile::TempDir;

const PROJECT: &str = "cf857580-e62a-548b-bfef-90be1a5fc6fc";
const CONFIDENCE_THRESHOLD: f64 = 0.75;

struct Checkout {
    root: TempDir,
    marker: PathBuf,
}

impl Checkout {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let metadata = root.path().join(".gobby");
        fs::create_dir(&metadata).unwrap();
        fs::write(
            root.path().join("Cargo.toml"),
            "[package]\nname = \"verification-fixture\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::write(root.path().join("nextest.toml"), "[profile.default]\n").unwrap();
        let checkout = Self {
            root,
            marker: metadata.join("project.json"),
        };
        checkout.write_marker(&json!({
            "id": PROJECT,
            "name": "Verification fixture",
            "tool_approvals": {"allow": ["before"]},
        }));
        checkout
    }

    fn write_marker(&self, marker: &Value) {
        fs::write(&self.marker, serde_json::to_vec(marker).unwrap()).unwrap();
    }

    fn read_marker(&self) -> Value {
        serde_json::from_slice(&fs::read(&self.marker).unwrap()).unwrap()
    }

    fn prepare(&self, synthesis: Synthesis<'_>) -> VerificationRefresh {
        VerificationRefresh::prepare(self.root.path(), synthesis)
            .expect("refresh should prepare from valid local checkout evidence")
    }
}

#[test]
fn command_matches_python() {
    let checkout = Checkout::new();
    let refresh = checkout.prepare(Synthesis::Off);

    assert_eq!(
        refresh.verification(),
        &json!({
            "build": "cargo build",
            "unit_tests": "cargo nextest run",
            "doc_tests": "cargo test --doc",
            "format": "cargo fmt --check",
            "lint": "cargo clippy",
        })
    );
    assert!(checkout.read_marker().get("verification").is_none());
}

#[test]
fn selection_and_ai_policy_match() {
    let checkout = Checkout::new();
    let proposals = json!({
        "commands": {
            "unit_tests": {"command": "cargo test", "confidence": 0.94},
            "lint": {"command": "cargo clippy --all-targets", "confidence": 0.98},
            "format": {"command": "cargo fmt --check", "confidence": 0.42},
        },
    });
    let refresh = checkout.prepare(Synthesis::Auto {
        response: Some(&proposals),
        confidence_threshold: CONFIDENCE_THRESHOLD,
    });
    assert_eq!(refresh.verification()["unit_tests"], "cargo test");
    assert_eq!(refresh.verification()["lint"], "cargo clippy");
    assert_eq!(refresh.verification()["format"], "cargo fmt --check");

    let unsupported = json!({
        "commands": {
            "unit_tests": {"command": "cargo test --workspace", "confidence": 0.98},
        },
    });
    let fallback = checkout.prepare(Synthesis::Auto {
        response: Some(&unsupported),
        confidence_threshold: CONFIDENCE_THRESHOLD,
    });
    assert_eq!(fallback.verification()["unit_tests"], "cargo nextest run");
    assert!(
        VerificationRefresh::prepare(
            checkout.root.path(),
            Synthesis::Required {
                response: &unsupported,
                confidence_threshold: CONFIDENCE_THRESHOLD,
            },
        )
        .is_err()
    );
}

#[test]
fn publication_is_atomic() {
    let checkout = Checkout::new();
    fs::set_permissions(&checkout.marker, fs::Permissions::from_mode(0o640)).unwrap();
    let mut original = File::open(&checkout.marker).unwrap();
    let prior_bytes = fs::read(&checkout.marker).unwrap();
    let refresh = checkout.prepare(Synthesis::Off);

    assert!(refresh.publish().unwrap());
    let current = fs::metadata(&checkout.marker).unwrap();
    assert_ne!(original.metadata().unwrap().ino(), current.ino());
    assert_eq!(current.mode() & 0o777, 0o640);
    let mut reopened_bytes = Vec::new();
    original.read_to_end(&mut reopened_bytes).unwrap();
    assert_eq!(reopened_bytes, prior_bytes);
    assert_eq!(
        &checkout.read_marker()["verification"],
        refresh.verification()
    );
    assert!(!refresh.publish().unwrap());
    assert_eq!(fs::metadata(&checkout.marker).unwrap().ino(), current.ino());
}

/// Python's `_verification_diff` for an empty section refreshed to the fixture's commands.
const FIXTURE_DIFF: &str = "--- current\n+++ refreshed\n@@ -1,3 +1,9 @@\n {\n-  \"verification\": {}\n+  \"verification\": {\n+    \"build\": \"cargo build\",\n+    \"doc_tests\": \"cargo test --doc\",\n+    \"format\": \"cargo fmt --check\",\n+    \"lint\": \"cargo clippy\",\n+    \"unit_tests\": \"cargo nextest run\"\n+  }\n }";

/// Python's `SYSTEM_PROMPT` in `project_verification/synthesis.py`.
pub(super) const SYSTEM_PROMPT: &str = "You select project verification commands from evidenced candidates.\nReturn only JSON. Do not invent commands. Prefer commands supported by CI,\nmanifests, package scripts, Make/Just/Task recipes, validation docs, or existing\n.gobby/project.json entries. Reject mutating validation forms such as formatters\nwithout --check or commands with --fix.";

#[test]
fn diff_matches_python() {
    let checkout = Checkout::new();
    let refresh = checkout.prepare(Synthesis::Off);
    assert_eq!(refresh.diff(), FIXTURE_DIFF);

    checkout.write_marker(&json!({
        "id": PROJECT,
        "verification": refresh.verification().clone(),
    }));
    assert_eq!(checkout.prepare(Synthesis::Off).diff(), "");
}

#[test]
fn warnings_follow_python_collection_order() {
    let checkout = Checkout::new();
    fs::write(checkout.root.path().join("package.json"), "{").unwrap();
    fs::write(checkout.root.path().join("pyproject.toml"), "[project\n").unwrap();
    let refresh = checkout.prepare(Synthesis::Off);
    let warnings = refresh.warnings();

    assert_eq!(warnings.len(), 2, "{warnings:?}");
    // The parser's own reason text is a declared D17 difference; the frame is Python's.
    for (warning, prefix) in warnings.iter().zip([
        "Skipped structured evidence pyproject.toml: invalid TOML (",
        "Skipped structured evidence package.json: invalid JSON (",
    ]) {
        assert!(warning.starts_with(prefix), "{warning}");
        assert!(warning.ends_with(")."), "{warning}");
    }
}

#[test]
fn rejected_reasons_match_python() {
    let checkout = Checkout::new();
    let proposals = json!({
        "commands": {
            "unit_tests": {"command": "", "confidence": 0.9},
            "lint": {"command": "cargo clippy", "confidence": "high"},
            "format": {"command": "cargo fmt --check", "confidence": 0.5},
            "deploy": {"command": "cargo build", "confidence": 0.9},
            "build": {"command": "cargo clippy --fix", "confidence": 0.9},
            "doc_tests": {"command": "cargo test --doc --release", "confidence": 0.9},
        },
    });
    let refresh = checkout.prepare(Synthesis::Auto {
        response: Some(&proposals),
        confidence_threshold: CONFIDENCE_THRESHOLD,
    });

    assert_eq!(
        refresh.rejected(),
        [
            json!({"name": "unit_tests", "command": "", "reason": "missing command"}),
            json!({"name": "lint", "command": "cargo clippy", "reason": "missing numeric confidence"}),
            json!({"name": "format", "command": "cargo fmt --check", "reason": "below confidence threshold"}),
            json!({"name": "deploy", "command": "cargo build", "reason": "unsupported command name"}),
            json!({"name": "build", "command": "cargo clippy --fix", "reason": "mutating validation command"}),
            json!({"name": "doc_tests", "command": "cargo test --doc --release", "reason": "command lacks deterministic evidence"}),
        ]
        .as_slice()
    );
    for entry in refresh.rejected() {
        let keys: Vec<&str> = entry
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, ["name", "command", "reason"]);
    }
    assert_eq!(refresh.verification()["unit_tests"], "cargo nextest run");
}

#[test]
fn comment_words_reach_the_safety_check_like_python() {
    let checkout = Checkout::new();
    let proposals = json!({
        "commands": {
            "build": {"command": "cargo build # --fix", "confidence": 0.9},
            "lint": {"command": "cd crates # lint && cargo clippy", "confidence": 0.9},
            "unit_tests": {"command": "cargo test 'unclosed", "confidence": 0.9},
            "doc_tests": {"command": "cd 'crates && cargo test --doc", "confidence": 0.9},
            "format": {"command": "cargo fmt --check # note", "confidence": 0.9},
        },
    });
    let refresh = checkout.prepare(Synthesis::Auto {
        response: Some(&proposals),
        confidence_threshold: CONFIDENCE_THRESHOLD,
    });

    assert_eq!(
        refresh.rejected(),
        [
            json!({"name": "build", "command": "cargo build # --fix", "reason": "mutating validation command"}),
            json!({"name": "lint", "command": "cd crates # lint && cargo clippy", "reason": "mutating validation command"}),
            json!({"name": "unit_tests", "command": "cargo test 'unclosed", "reason": "mutating validation command"}),
            json!({"name": "doc_tests", "command": "cd 'crates && cargo test --doc", "reason": "mutating validation command"}),
            json!({"name": "format", "command": "cargo fmt --check # note", "reason": "command lacks deterministic evidence"}),
        ]
        .as_slice()
    );
}

/// Python's safety check accepts a commented `--check`. The shell ignores comments,
/// so the formatter would rewrite files; native refuses it on purpose.
#[test]
fn a_commented_check_flag_does_not_make_a_formatter_safe() {
    let checkout = Checkout::new();
    for command in ["cargo fmt # --check", "ruff format . # --check"] {
        let proposals = json!({"commands": {"format": {"command": command, "confidence": 0.9}}});
        let refresh = checkout.prepare(Synthesis::Auto {
            response: Some(&proposals),
            confidence_threshold: CONFIDENCE_THRESHOLD,
        });
        assert_eq!(
            refresh.rejected(),
            [json!({"name": "format", "command": command, "reason": "mutating validation command"})]
                .as_slice()
        );
    }
}

#[test]
fn synthesis_request_matches_python() {
    let checkout = Checkout::new();
    let refresh = checkout.prepare(Synthesis::Off);
    let candidates = ["endpoint:synthetic-json/synthetic-json-model".to_owned()];
    let request = refresh.synthesis_request("feature_high", &candidates, CONFIDENCE_THRESHOLD);
    let root = fs::canonicalize(checkout.root.path()).unwrap();

    assert_eq!(
        request.caller.as_deref(),
        Some("project_verification.refresh")
    );
    assert_eq!(request.cwd.as_deref(), root.to_str());
    assert_eq!(request.profile.as_deref(), Some("feature_high"));
    assert_eq!(request.candidates, [json!(candidates[0])]);
    assert_eq!(request.system_prompt.as_deref(), Some(SYSTEM_PROMPT));
    assert_eq!(request.provider, None);
    assert_eq!(
        request.total_timeout_seconds, None,
        "Python sets no timeout"
    );

    // `json.dumps(indent=2, sort_keys=True)`.
    assert!(
        request.prompt.starts_with("{\n  \"candidates\": [\n"),
        "{}",
        request.prompt
    );
    let prompt: Value = serde_json::from_str(&request.prompt).unwrap();
    let keys: Vec<&str> = prompt
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(keys, ["candidates", "evidence", "rules", "schema", "task"]);
    assert_eq!(
        prompt["task"],
        "Select verification commands for .gobby/project.json."
    );
    assert_eq!(
        prompt["rules"],
        json!([
            "Use only exact commands from candidates.",
            "Use confidence >= 0.75.",
            "Use standard names when applicable; keep frontend/manual entries as custom names.",
            "Do not return mutating commands such as --fix or formatter writes.",
        ])
    );
    assert_eq!(prompt["candidates"].as_array().unwrap().len(), 6);
    assert_eq!(
        prompt["evidence"]["project_root_name"],
        root.file_name().unwrap().to_str().unwrap()
    );
}

#[test]
fn refresh_never_executes_and_merges_latest_policy() {
    let checkout = Checkout::new();
    let sentinel = checkout.root.path().join("unexpected-execution");
    let proposals = json!({
        "commands": {
            "unit_tests": {
                "command": format!("cargo test; touch '{}'", sentinel.display()),
                "confidence": 0.99,
            },
        },
    });
    let refresh = checkout.prepare(Synthesis::Auto {
        response: Some(&proposals),
        confidence_threshold: CONFIDENCE_THRESHOLD,
    });
    let mut latest = checkout.read_marker();
    latest["tool_approvals"] = json!({"allow": ["after"], "deny": ["foreign"]});
    checkout.write_marker(&latest);

    assert!(refresh.publish().unwrap());
    latest["verification"] = refresh.verification().clone();
    assert_eq!(checkout.read_marker(), latest);
    assert_eq!(latest["verification"]["unit_tests"], "cargo nextest run");
    assert!(!sentinel.exists());
}
