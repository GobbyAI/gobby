use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::{ReleaseIdentity, check_binary_release, write_release_identity};
use crate::installed_set::native_bin_name;

const NAME: &str = "gcode";
const VERSION: &str = "9.8.7";
const TREE: &str = "tree:synthetic";
const SHA: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

struct Fixture {
    root: tempfile::TempDir,
    candidate: PathBuf,
    installed: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let candidate = root.path().join("candidate");
        let installed = root.path().join(native_bin_name(NAME));
        fs::write(&candidate, b"abc").unwrap();
        Self {
            root,
            candidate,
            installed,
        }
    }

    fn receipt(&self) -> PathBuf {
        self.root.path().join(".gcode-release-identity.json")
    }

    fn legacy_stamp(&self) -> PathBuf {
        self.root.path().join(".gcode-source-sha256")
    }

    fn save_receipt(&self, source_identity: &str) {
        let record = json!({
            "version": VERSION,
            "source_identity": source_identity,
            "artifact_sha256": "historical-artifact",
        });
        fs::write(self.receipt(), format!("{record}\n")).unwrap();
    }

    fn check(
        &self,
        installed_version: Option<&str>,
        source_identity: Option<&str>,
        compare: impl FnOnce(&Path, &Path) -> bool,
    ) -> Result<ReleaseIdentity, String> {
        check_binary_release(
            NAME,
            &self.candidate,
            self.root.path(),
            source_identity.is_some(),
            source_identity,
            |path| {
                if path == self.candidate {
                    Some(VERSION.into())
                } else {
                    assert_eq!(path, self.installed);
                    installed_version.map(str::to_owned)
                }
            },
            compare,
        )
    }
}

fn must_not_compare(_: &Path, _: &Path) -> bool {
    panic!("legacy executable comparison must be guarded by stronger evidence")
}

fn identity(source_identity: &str) -> ReleaseIdentity {
    ReleaseIdentity {
        version: VERSION.into(),
        source_identity: source_identity.into(),
        artifact_sha256: SHA.into(),
    }
}

#[test]
fn first_install_records_workspace_identity_and_candidate_hash() {
    let fixture = Fixture::new();
    assert_eq!(
        fixture.check(None, Some(TREE), must_not_compare),
        Ok(identity(TREE))
    );
}

#[test]
fn different_version_uses_artifact_identity_without_a_workspace_source() {
    let fixture = Fixture::new();
    fs::write(&fixture.installed, b"previous release").unwrap();
    fs::write(fixture.receipt(), b"invalid old JSON").unwrap();
    assert_eq!(
        fixture.check(Some("9.8.6"), None, must_not_compare),
        Ok(identity(&format!("artifact:{SHA}")))
    );
}

#[test]
fn refuses_a_candidate_that_did_not_report_a_version() {
    let fixture = Fixture::new();
    assert_eq!(
        check_binary_release(
            NAME,
            &fixture.candidate,
            fixture.root.path(),
            true,
            Some(TREE),
            |_| None,
            must_not_compare,
        ),
        Err("gcode: candidate did not report a version; rebuild it".into())
    );
}

#[test]
fn refuses_an_installed_binary_with_an_unverifiable_version() {
    let fixture = Fixture::new();
    fs::write(&fixture.installed, b"abc").unwrap();
    assert_eq!(
        fixture.check(None, Some(TREE), must_not_compare),
        Err("gcode: installed version cannot be verified; remove the unverified installed binary, then rebuild and install".into())
    );
}

#[test]
fn same_workspace_source_can_repromote_changed_artifact_bytes() {
    let fixture = Fixture::new();
    fs::write(&fixture.installed, b"signed previous artifact").unwrap();
    fixture.save_receipt(TREE);
    assert_eq!(
        fixture.check(Some(VERSION), Some(TREE), must_not_compare),
        Ok(identity(TREE))
    );
}

#[test]
fn same_artifact_receipt_does_not_upgrade_to_workspace_identity() {
    let fixture = Fixture::new();
    let artifact = format!("artifact:{SHA}");
    fs::write(&fixture.installed, b"signed previous artifact").unwrap();
    fixture.save_receipt(&artifact);
    assert_eq!(
        fixture.check(Some(VERSION), Some(TREE), must_not_compare),
        Ok(identity(&artifact))
    );
}

#[test]
fn changed_workspace_source_cannot_fall_back_to_identical_bytes() {
    let fixture = Fixture::new();
    fs::write(&fixture.installed, b"abc").unwrap();
    fixture.save_receipt("tree:previous");
    assert_eq!(
        fixture.check(Some(VERSION), Some(TREE), must_not_compare),
        Err("gcode: changed or unverified source under installed version 9.8.7; bump its patch version before promotion".into())
    );
}

#[test]
fn malformed_receipt_cannot_fall_back_to_a_matching_sidecar() {
    let fixture = Fixture::new();
    fs::write(&fixture.installed, b"abc").unwrap();
    fs::write(fixture.receipt(), b"{").unwrap();
    fs::write(fixture.legacy_stamp(), SHA).unwrap();
    assert_eq!(
        fixture.check(Some(VERSION), None, must_not_compare),
        Err("gcode: changed or unverified source under installed version 9.8.7; the publisher must bump its patch version; install a newer published release".into())
    );
}

#[test]
fn legacy_hash_sidecar_proves_artifact_identity_for_signed_bytes() {
    let fixture = Fixture::new();
    fs::write(&fixture.installed, b"signed previous artifact").unwrap();
    fs::write(fixture.legacy_stamp(), format!(" {SHA}\n")).unwrap();
    assert_eq!(
        fixture.check(Some(VERSION), Some(TREE), must_not_compare),
        Ok(identity(&format!("artifact:{SHA}")))
    );
}

#[test]
fn mismatched_legacy_sidecar_cannot_fall_back_to_an_executable_comparison() {
    let fixture = Fixture::new();
    fs::write(&fixture.installed, b"abc").unwrap();
    fs::write(fixture.legacy_stamp(), b"previous digest").unwrap();
    assert_eq!(
        fixture.check(Some(VERSION), Some(TREE), must_not_compare),
        Err("gcode: changed or unverified source under installed version 9.8.7; bump its patch version before promotion".into())
    );
}

#[test]
fn legacy_identical_bytes_prove_artifact_identity() {
    let fixture = Fixture::new();
    fs::write(&fixture.installed, b"abc").unwrap();
    assert_eq!(
        fixture.check(Some(VERSION), Some(TREE), must_not_compare),
        Ok(identity(&format!("artifact:{SHA}")))
    );
}

#[test]
fn unstamped_legacy_binary_accepts_signature_normalized_comparison() {
    let fixture = Fixture::new();
    fs::write(&fixture.installed, b"signed previous artifact").unwrap();
    let compare = |source: &Path, installed: &Path| {
        assert_eq!(source, fixture.candidate);
        assert_eq!(installed, fixture.installed);
        true
    };
    assert_eq!(
        fixture.check(Some(VERSION), Some(TREE), compare),
        Ok(identity(&format!("artifact:{SHA}")))
    );
}

#[test]
fn failed_legacy_comparison_refuses_changed_artifact() {
    let fixture = Fixture::new();
    fs::write(&fixture.installed, b"previous artifact").unwrap();
    assert_eq!(
        fixture.check(Some(VERSION), Some(TREE), |_, _| false),
        Err("gcode: changed or unverified source under installed version 9.8.7; bump its patch version before promotion".into())
    );
}

#[test]
fn writes_a_python_compatible_receipt_with_owner_permissions() {
    let fixture = Fixture::new();
    fs::write(fixture.receipt(), b"old receipt").unwrap();
    let result = write_release_identity(fixture.root.path(), NAME, &identity(TREE));
    assert_eq!(result.map_err(|error| error.kind()), Ok(()));
    let receipt = fs::read_to_string(fixture.receipt()).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&receipt).unwrap(),
        json!({"artifact_sha256": SHA, "source_identity": TREE, "version": VERSION})
    );
    assert!(receipt.ends_with('\n'));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(fixture.receipt())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
