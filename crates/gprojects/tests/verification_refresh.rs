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
