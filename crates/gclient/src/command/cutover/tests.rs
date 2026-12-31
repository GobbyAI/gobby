use std::cell::RefCell;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use gobby_core::installed_set::promotion::release::native::probe_native_version;
use gobby_core::installed_set::promotion::release::{
    check_binary_release, write_release_identity, ReleaseIdentity,
};
use gobby_core::installed_set::promotion::swap::{SwapFailure, SwapReport};
use gobby_core::installed_set::{validate_identity, Identity, SET_MEMBERS};
use serde_json::json;

use super::promote::{promotion_error, workspace, AdmittedMember, WorkspacePromotion};

#[path = "tests/verb.rs"]
mod verb;

const VERSION: &str = "1.2.3";
const SOURCE: &str = "workspace:fixture-source";

#[test]
fn promotion_errors_preserve_progress_and_warnings() {
    let report = SwapReport {
        promoted: vec!["gcode", "gdaemon"],
        warnings: vec!["could not record the promotion".into()],
        failure: Some(SwapFailure::Swap {
            member: "ghook",
            cause: std::io::Error::other("replacement denied"),
        }),
    };
    let failure = report.failure.as_ref().unwrap().to_string();
    for error in [failure.as_str(), "daemon start failed"] {
        let message = promotion_error(error, &report);
        assert!(message.starts_with(error), "{message}");
        assert!(
            message.contains("Already replaced gcode, gdaemon."),
            "{message}"
        );
        assert!(
            message.contains("Warning: could not record the promotion"),
            "{message}"
        );
        assert!(message.contains("`gobby start`"), "{message}");
    }
}

struct Fixture {
    _root: tempfile::TempDir,
    bin: PathBuf,
    identity: Identity,
    members: [(PathBuf, ReleaseIdentity); SET_MEMBERS.len()],
}

impl Fixture {
    fn open() -> Self {
        let root = tempfile::tempdir().expect("create the private cutover fixture");
        let bin = root.path().join("bin");
        fs::create_dir(&bin).expect("create the fixture bin directory");
        let identity = validate_identity(&json!({
            "assets_root_hash": "root", "baseline_checksum": "base", "baseline_version": 1,
            "latest_checksum": "latest", "latest_version": 2, "runner_protocol": 3,
        }))
        .expect("fixture schema identity is valid");
        let members = SET_MEMBERS.map(|name| {
            let candidate = root.path().join(name);
            executable(&candidate, name, "candidate");
            let receipt = check_binary_release(
                name,
                &candidate,
                &bin,
                true,
                Some(SOURCE),
                probe_native_version,
                |_, _| false,
            )
            .expect("admit the stub build before installing an outgoing copy");
            executable(&bin.join(name), name, "outgoing");
            write_release_identity(&bin, name, &receipt)
                .expect("install the fixture's existing release receipt");
            (candidate, receipt)
        });
        Self {
            _root: root,
            bin,
            identity,
            members,
        }
    }

    fn promote(
        &self,
        hold_token: Option<&str>,
        stop: impl FnOnce() -> Result<(), String>,
        start: impl FnOnce() -> Result<(), String>,
    ) -> Result<(), String> {
        workspace(
            WorkspacePromotion {
                bin_dir: &self.bin,
                members: self
                    .members
                    .each_ref()
                    .map(|(artifact, receipt)| AdmittedMember { artifact, receipt }),
                identity: &self.identity,
                hold_token,
                signing_identity: None,
                metadata: None,
            },
            stop,
            start,
        )
        .map(drop)
    }

    fn member_bytes(&self) -> Vec<Vec<u8>> {
        SET_MEMBERS
            .map(|name| fs::read(self.bin.join(name)).expect("read a fixture member"))
            .into()
    }

    fn python_state(&self, bytes: &[u8]) {
        let generations = self.bin.join("generations");
        fs::create_dir(&generations).expect("create the fixture generations store");
        fs::write(generations.join("state.json"), bytes).expect("write Python's recorded state");
    }
}

fn executable(path: &Path, name: &str, label: &str) {
    fs::write(
        path,
        format!(
            "#!/bin/sh\n# {label}\ncase \"$1\" in\n--version) printf '%s\\n' '{name} {VERSION}' ;;\n--runtime-stamp) printf '%s\\n' '{{\"ghook_version\":\"{VERSION}\",\"schema_version\":1,\"response_capability\":true}}' ;;\n*) exit 2 ;;\nesac\n"
        ),
    )
    .expect("write a synthetic candidate probe");
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).expect("arm the fixture probe");
}

#[test]
fn same_version_is_decided_under_the_lock() {
    let admitted = Fixture::open();
    let before = fs::metadata(admitted.bin.join("gdaemon")).unwrap().ino();
    let events = RefCell::new(Vec::new());
    let result = admitted.promote(
        None,
        || {
            events.borrow_mut().push("stop");
            Ok(())
        },
        || {
            events.borrow_mut().push("start");
            Ok(())
        },
    );
    assert!(result.is_ok(), "same-source admission and swap: {result:?}");
    assert_eq!(events.into_inner(), ["stop", "start"]);
    assert_ne!(
        fs::metadata(admitted.bin.join("gdaemon")).unwrap().ino(),
        before
    );

    let raced = Fixture::open();
    let outgoing = raced.member_bytes();
    let calls = RefCell::new(Vec::new());
    let result = raced.promote(
        None,
        || {
            calls.borrow_mut().push("stop");
            write_release_identity(
                &raced.bin,
                "gdaemon",
                &ReleaseIdentity {
                    artifact_sha256: "a".repeat(64),
                    source_identity: "workspace:different-source".into(),
                    version: VERSION.into(),
                },
            )
            .map_err(|error| error.to_string())
        },
        || {
            calls.borrow_mut().push("start");
            Ok(())
        },
    );
    assert!(
        matches!(result, Err(ref error) if error.contains("changed or unverified source under installed version")),
        "{result:?}"
    );
    assert_eq!(calls.into_inner(), ["stop"]);
    assert_eq!(raced.member_bytes(), outgoing);
}

#[test]
fn python_holds_and_burns_are_honored() {
    // Captured using Python's set_hold and burn_version on two disposable bin directories.
    for (state, expected) in [
        (include_bytes!("python_hold_state.json").as_slice(), "hold"),
        (
            include_bytes!("python_burn_state.json").as_slice(),
            "burned",
        ),
    ] {
        let fixture = Fixture::open();
        fixture.python_state(state);
        let outgoing = fixture.member_bytes();
        let events = RefCell::new(Vec::new());
        let result = fixture.promote(
            None,
            || {
                events.borrow_mut().push("stop");
                Ok(())
            },
            || {
                events.borrow_mut().push("start");
                Ok(())
            },
        );
        assert!(
            matches!(result, Err(ref error) if error.contains(expected)),
            "{result:?}"
        );
        assert!(
            events.into_inner().is_empty(),
            "policy refusal must precede stop"
        );
        assert_eq!(fixture.member_bytes(), outgoing);
        assert_eq!(
            fs::read(fixture.bin.join("generations/state.json")).unwrap(),
            state
        );
    }
}
