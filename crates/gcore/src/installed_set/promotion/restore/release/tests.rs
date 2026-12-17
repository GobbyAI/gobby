use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use serde_json::json;
use tempfile::TempDir;

use super::*;
use crate::installed_set::native_bin_name;
use crate::installed_set::promotion::release::{file_digest, write_release_identity};
use crate::installed_set::promotion::restore::{RetainedMember, stage::stage_checked_restore};

const GENERATION: &str = "000001-20261217T130000Z";
const VERSION: &str = "9.1.2";

struct Fixture {
    _root: TempDir,
    bin: PathBuf,
    retained: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("bin");
        let retained = bin.join("generations").join(GENERATION);
        fs::create_dir_all(&retained).unwrap();
        Self {
            _root: root,
            bin,
            retained,
        }
    }

    fn staged(&self, names: &[&'static str]) -> RestoreStage {
        let members = names
            .iter()
            .map(|&name| {
                let binary = self.retained.join(native_bin_name(name));
                write_executable(&binary, name);
                RetainedMember {
                    name,
                    version: VERSION.to_owned(),
                    sha256: file_digest(&binary).unwrap(),
                    files: vec![binary],
                }
            })
            .collect();
        stage_checked_restore(&self.bin, GENERATION, members, |_| Some(VERSION.to_owned())).unwrap()
    }

    fn install(&self, name: &str, source: &str) -> [PathBuf; 2] {
        let binary = self.bin.join(native_bin_name(name));
        write_executable(&binary, name);
        let identity = ReleaseIdentity {
            artifact_sha256: file_digest(&binary).unwrap(),
            source_identity: source.to_owned(),
            version: VERSION.to_owned(),
        };
        write_release_identity(&self.bin, name, &identity).unwrap();
        let receipt = self.bin.join(format!(".{name}-release-identity.json"));
        [binary, receipt]
    }

    fn state(&self, state: serde_json::Value) {
        fs::write(
            self.bin.join("generations/state.json"),
            serde_json::to_vec(&state).unwrap(),
        )
        .unwrap();
    }
}

fn write_executable(path: &Path, name: &str) {
    fs::write(
        path,
        format!("#!/bin/sh\nprintf '%s\\n' '{name} {VERSION}'\n"),
    )
    .unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

fn request<'a>(
    stage: &'a RestoreStage,
    sources: &'a BTreeMap<&'a str, &'a str>,
) -> RestoreReleaseRequest<'a> {
    RestoreReleaseRequest {
        stage,
        source_identities: sources,
        hold_token: None,
        now: SystemTime::UNIX_EPOCH,
    }
}

fn must_not_admit(_: AdmissionRequest<'_>) -> Result<ReleaseIdentity, String> {
    panic!("release checks cannot run before the complete stage and policy are validated")
}

#[test]
fn admits_a_checked_stage_with_the_installed_source_and_version() {
    let fixture = Fixture::new();
    fixture.install("gdaemon", "trusted-daemon-source");
    let stage = fixture.staged(&["gdaemon"]);
    let sources = BTreeMap::from([("gdaemon", "trusted-daemon-source")]);
    let admitted = preflight_restore_release(request(&stage, &sources)).unwrap();
    assert_eq!(admitted.len(), 1);
    assert_eq!(admitted["gdaemon"].version, VERSION);
    assert_eq!(admitted["gdaemon"].source_identity, "trusted-daemon-source");
    assert_eq!(
        admitted["gdaemon"].artifact_sha256,
        stage.members()[0].sha256
    );
}

#[test]
fn refuses_a_missing_later_trusted_source_before_release_checks() {
    let fixture = Fixture::new();
    let stage = fixture.staged(&["gdaemon", "gterm"]);
    let sources = BTreeMap::from([("gdaemon", "trusted-daemon-source")]);
    let error = preflight_with(request(&stage, &sources), must_not_admit).unwrap_err();
    assert!(
        error.contains("gterm") && error.contains("source identity"),
        "{error}"
    );
}

#[test]
fn refuses_changed_bytes_of_a_later_member_before_release_checks() {
    let fixture = Fixture::new();
    let stage = fixture.staged(&["gdaemon", "gterm"]);
    fs::write(&stage.members()[1].files[0], b"changed staged binary").unwrap();
    let sources = BTreeMap::from([
        ("gdaemon", "trusted-daemon-source"),
        ("gterm", "trusted-term-source"),
    ]);
    let error = preflight_with(request(&stage, &sources), must_not_admit).unwrap_err();
    assert!(
        error.contains("gterm") && error.contains("sha256"),
        "{error}"
    );
}

#[test]
fn refuses_a_hold_without_its_token_before_any_release_checks() {
    let fixture = Fixture::new();
    let stage = fixture.staged(&["gdaemon"]);
    fixture.state(json!({"format": 1, "hold": {"token": "fixture-token", "task_id": "fixture", "session_id": "fixture", "expires_at": "2099-01-01T00:00:00Z", "first_seq": 1}}));
    let sources = BTreeMap::from([("gdaemon", "trusted-daemon-source")]);
    let error = preflight_with(request(&stage, &sources), must_not_admit).unwrap_err();
    assert!(
        error.contains("hold token") && !error.contains("fixture-token"),
        "{error}"
    );
    let allowed = RestoreReleaseRequest {
        hold_token: Some("fixture-token"),
        ..request(&stage, &sources)
    };
    assert_eq!(preflight_restore_release(allowed).unwrap().len(), 1);
}

#[test]
fn refuses_a_later_burned_member_before_any_release_checks() {
    let fixture = Fixture::new();
    let stage = fixture.staged(&["gdaemon", "gterm"]);
    fixture.state(json!({"format": 1, "burned": {"gterm": {VERSION: {}}}}));
    let sources = BTreeMap::from([
        ("gdaemon", "trusted-daemon-source"),
        ("gterm", "trusted-term-source"),
    ]);
    let error = preflight_with(request(&stage, &sources), must_not_admit).unwrap_err();
    assert!(
        error.contains("gterm") && error.contains("burned"),
        "{error}"
    );
}

#[test]
fn later_same_version_changed_source_refuses_the_whole_selection_without_writes() {
    let fixture = Fixture::new();
    let installed = [
        fixture.install("gdaemon", "trusted-daemon-source"),
        fixture.install("gterm", "previous-term-source"),
    ];
    let original = installed
        .each_ref()
        .map(|paths| paths.each_ref().map(|path| fs::read(path).unwrap()));
    let stage = fixture.staged(&["gdaemon", "gterm"]);
    let sources = BTreeMap::from([
        ("gdaemon", "trusted-daemon-source"),
        ("gterm", "different-term-source"),
    ]);
    let error = preflight_restore_release(request(&stage, &sources)).unwrap_err();
    assert!(
        error.contains("gterm") && error.contains("changed or unverified source"),
        "{error}"
    );
    let after = installed
        .each_ref()
        .map(|paths| paths.each_ref().map(|path| fs::read(path).unwrap()));
    assert_eq!(after, original);
}

#[test]
fn refuses_an_unverifiable_installed_member_and_leaves_its_files_in_place() {
    let fixture = Fixture::new();
    let installed = fixture.install("gdaemon", "trusted-daemon-source");
    fs::write(
        &installed[0],
        b"#!/bin/sh\nprintf '%s\\n' 'version unavailable'\n",
    )
    .unwrap();
    let original = installed.each_ref().map(|path| fs::read(path).unwrap());
    let stage = fixture.staged(&["gdaemon"]);
    let sources = BTreeMap::from([("gdaemon", "trusted-daemon-source")]);
    let error = preflight_restore_release(request(&stage, &sources)).unwrap_err();
    assert!(
        error.contains("gdaemon") && error.contains("installed version cannot be verified"),
        "{error}"
    );
    assert_eq!(
        installed.each_ref().map(|path| fs::read(path).unwrap()),
        original
    );
}

#[test]
fn refuses_an_identical_staged_executable_replaced_by_a_symlink() {
    let fixture = Fixture::new();
    let stage = fixture.staged(&["gdaemon"]);
    let candidate = &stage.members()[0].files[0];
    fs::remove_file(candidate).unwrap();
    std::os::unix::fs::symlink(fixture.retained.join(native_bin_name("gdaemon")), candidate)
        .unwrap();
    let sources = BTreeMap::from([("gdaemon", "trusted-daemon-source")]);
    let error = preflight_with(request(&stage, &sources), must_not_admit).unwrap_err();
    assert!(
        error.contains("gdaemon") && error.contains("sha256"),
        "{error}"
    );
}
