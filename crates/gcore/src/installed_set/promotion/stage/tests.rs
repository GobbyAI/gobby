use std::cell::RefCell;
use std::fs;
use std::path::{Path, PathBuf};

use super::{
    ComponentStageRequest, StageRequest, stage_candidate, stage_component_with, stage_with,
};
use crate::installed_set::native_bin_name;
use crate::installed_set::promotion::release::{ReleaseIdentity, file_digest};

const STAMP: &[u8] =
    b"{\"schema_version\":1,\"response_capability\":true,\"ghook_version\":\"9.8.7+test\"}\n";

struct Fixture {
    _root: tempfile::TempDir,
    source: PathBuf,
    bin_dir: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let bin_dir = root.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        fs::write(&source, b"candidate").unwrap();
        Self {
            _root: root,
            source,
            bin_dir,
        }
    }

    fn request<'a>(&'a self, member: &'a str, allow_unstamped_ghook: bool) -> StageRequest<'a> {
        StageRequest {
            member,
            source: &self.source,
            bin_dir: &self.bin_dir,
            version: "9.8.7",
            allow_unstamped_ghook,
        }
    }

    fn component_request<'a>(
        &'a self,
        member: &'a str,
        identity: &'a ReleaseIdentity,
    ) -> ComponentStageRequest<'a> {
        ComponentStageRequest {
            member,
            source: &self.source,
            bin_dir: &self.bin_dir,
            identity,
        }
    }

    fn component_identity(&self) -> ReleaseIdentity {
        ReleaseIdentity {
            artifact_sha256: file_digest(&self.source).unwrap(),
            source_identity: "fixture-source".to_owned(),
            version: "9.8.7".to_owned(),
        }
    }
}

fn must_not_probe(_: &Path) -> Result<(i32, Vec<u8>), String> {
    panic!("this candidate must not be probed for a runtime stamp")
}

fn must_not_sign_component(_: &Path) -> Result<(), String> {
    panic!("component staging must refuse before signing")
}

fn must_not_probe_component(_: &Path) -> Option<String> {
    panic!("component staging must refuse before version probing")
}

#[test]
fn stages_only_a_private_signed_copy_of_each_companion() {
    let fixture = Fixture::new();
    let identity = fixture.component_identity();
    for member in ["gclient", "gmcp", "gterm"] {
        let filename = native_bin_name(member);
        let installed = fixture.bin_dir.join(&filename);
        fs::write(&installed, b"installed").unwrap();
        let staged = stage_component_with(
            fixture.component_request(member, &identity),
            |path| {
                assert_eq!(fs::read(path).unwrap(), b"candidate");
                fs::write(path, b"signed candidate").unwrap();
                Ok(())
            },
            |path| {
                assert_eq!(fs::read(path).unwrap(), b"signed candidate");
                Some(identity.version.clone())
            },
        )
        .unwrap();
        let path = staged.path();
        let directory = path.parent().unwrap().to_path_buf();
        // Staging runs under the canonical bin dir that the trust check returned.
        assert_eq!(
            directory.parent(),
            Some(fixture.bin_dir.canonicalize().unwrap().as_path())
        );
        assert_eq!(path.file_name().unwrap(), filename.as_str());
        assert_eq!(staged.member, member);
        assert_eq!(staged.version, identity.version);
        assert_eq!(staged.artifact_sha256, identity.artifact_sha256);
        assert_eq!(staged.runtime_stamp(), None);
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let metadata = fs::metadata(path).unwrap();
            assert_ne!(metadata.ino(), fs::metadata(&fixture.source).unwrap().ino());
            assert_eq!(metadata.mode() & 0o777, 0o755);
            assert_eq!(fs::metadata(&directory).unwrap().mode() & 0o777, 0o700);
        }
        drop(staged);
        assert!(!directory.exists());
        assert_eq!(fs::read(installed).unwrap(), b"installed");
        assert_eq!(fs::read(&fixture.source).unwrap(), b"candidate");
    }
}

#[test]
fn refuses_coherent_and_unmanaged_members_before_touching_the_destination() {
    let fixture = Fixture::new();
    let identity = fixture.component_identity();
    let missing = fixture.bin_dir.join("uncreated");
    for member in ["gcode", "gdaemon", "ghook", "gobby", "unknown"] {
        let request = ComponentStageRequest {
            bin_dir: &missing,
            ..fixture.component_request(member, &identity)
        };
        let error =
            stage_component_with(request, must_not_sign_component, must_not_probe_component)
                .unwrap_err();
        assert!(error.contains("unknown companion component"), "{error}");
        assert!(!missing.exists());
    }
}

#[test]
fn refuses_changed_unsigned_bytes_before_signing_or_probing() {
    let fixture = Fixture::new();
    let identity = fixture.component_identity();
    fs::write(&fixture.source, b"changed source").unwrap();
    let error = stage_component_with(
        fixture.component_request("gmcp", &identity),
        must_not_sign_component,
        must_not_probe_component,
    )
    .unwrap_err();
    assert!(error.contains("sha256"), "{error}");
    assert_eq!(fs::read_dir(&fixture.bin_dir).unwrap().count(), 0);
}

#[test]
fn refuses_a_signed_copy_reporting_a_different_version_and_cleans_up() {
    let fixture = Fixture::new();
    let identity = fixture.component_identity();
    let error = stage_component_with(
        fixture.component_request("gclient", &identity),
        |_| Ok(()),
        |_| Some("9.8.8".into()),
    )
    .unwrap_err();
    assert!(
        error.contains("version") && error.contains("9.8.8"),
        "{error}"
    );
    assert_eq!(fs::read_dir(&fixture.bin_dir).unwrap().count(), 0);
}

#[test]
fn signer_refusal_removes_the_companion_copy_before_version_probing() {
    let fixture = Fixture::new();
    let identity = fixture.component_identity();
    let error = stage_component_with(
        fixture.component_request("gterm", &identity),
        |_| Err("fixture signer refused".to_owned()),
        must_not_probe_component,
    )
    .unwrap_err();
    assert!(error.contains("fixture signer refused"), "{error}");
    assert_eq!(fs::read_dir(&fixture.bin_dir).unwrap().count(), 0);
}

#[test]
fn stages_a_fresh_executable_in_a_private_sibling_directory() {
    let fixture = Fixture::new();
    let installed = fixture.bin_dir.join(native_bin_name("gcode"));
    fs::write(&installed, b"installed").unwrap();
    let staged = stage_with(
        fixture.request("gcode", false),
        |_| Ok(()),
        must_not_probe,
        |_| Ok(()),
    )
    .expect("stage a fresh copy");
    let path = staged.path();
    let directory = path.parent().unwrap().to_path_buf();
    assert_eq!(
        directory.parent(),
        Some(fixture.bin_dir.canonicalize().unwrap().as_path())
    );
    assert_eq!(path.file_name().unwrap(), native_bin_name("gcode").as_str());
    assert_eq!(fs::read(path).unwrap(), b"candidate");
    assert_eq!(fs::read(&installed).unwrap(), b"installed");
    assert_eq!(staged.runtime_stamp(), None);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = fs::metadata(path).unwrap();
        assert_ne!(metadata.ino(), fs::metadata(&fixture.source).unwrap().ino());
        assert_eq!(metadata.mode() & 0o777, 0o755);
        assert_eq!(fs::metadata(&directory).unwrap().mode() & 0o777, 0o700);
    }
    drop(staged);
    assert!(!directory.exists());
    assert_eq!(fs::read(&installed).unwrap(), b"installed");
}

#[test]
fn signs_then_probes_then_prepares_the_staged_ghook() {
    let fixture = Fixture::new();
    let events = RefCell::new(Vec::new());
    let staged = stage_with(
        fixture.request("ghook", false),
        |path| {
            events.borrow_mut().push("sign");
            assert_eq!(fs::read(path).unwrap(), b"candidate");
            fs::write(path, b"signed").unwrap();
            Ok(())
        },
        |path| {
            events.borrow_mut().push("probe");
            assert_eq!(fs::read(path).unwrap(), b"signed");
            Ok((0, STAMP.to_vec()))
        },
        |path| {
            events.borrow_mut().push("prepare");
            assert_eq!(fs::read(path).unwrap(), b"signed");
            Ok(())
        },
    )
    .expect("stage signed ghook");
    assert_eq!(events.into_inner(), ["sign", "probe", "prepare"]);
    assert_eq!(staged.runtime_stamp(), Some(STAMP));
    assert_eq!(fs::read(&fixture.source).unwrap(), b"candidate");
}

#[test]
fn signer_failure_removes_the_private_copy() {
    let fixture = Fixture::new();
    let result = stage_with(
        fixture.request("gcode", false),
        |_| Err("signer refused candidate".into()),
        must_not_probe,
        |_| panic!("prepare must not run after signing failed"),
    );
    assert_eq!(result.unwrap_err(), "signer refused candidate");
    assert_eq!(fs::read_dir(&fixture.bin_dir).unwrap().count(), 0);
}

#[test]
fn preparation_failure_removes_the_private_copy() {
    let fixture = Fixture::new();
    let result = stage_with(
        fixture.request("gcode", false),
        |_| Ok(()),
        must_not_probe,
        |_| Err("preparation refused candidate".into()),
    );
    assert_eq!(result.unwrap_err(), "preparation refused candidate");
    assert_eq!(fs::read_dir(&fixture.bin_dir).unwrap().count(), 0);
}

#[test]
fn refuses_unsupported_ghook_runtime_stamp_without_restore_permission() {
    let fixture = Fixture::new();
    let result = stage_with(
        fixture.request("ghook", false),
        |_| Ok(()),
        |_| Ok((0, b"{\"ghook_version\":\"9.8.7\"}".to_vec())),
        |_| panic!("prepare must wait for a valid stamp"),
    );
    assert_eq!(
        result.unwrap_err(),
        "ghook does not support --runtime-stamp (exit 0); rebuild ghook from this workspace"
    );
    assert_eq!(fs::read_dir(&fixture.bin_dir).unwrap().count(), 0);
}

#[test]
fn restore_can_stage_ghook_when_runtime_stamp_is_unsupported() {
    let fixture = Fixture::new();
    let staged = stage_with(
        fixture.request("ghook", true),
        |_| Ok(()),
        |_| Ok((2, Vec::new())),
        |_| Ok(()),
    )
    .expect("stage a permitted unstamped restore");
    assert_eq!(staged.runtime_stamp(), None);
    assert_eq!(fs::read(staged.path()).unwrap(), b"candidate");
}

#[test]
fn restore_cannot_bypass_a_runtime_stamp_version_mismatch() {
    let fixture = Fixture::new();
    let result = stage_with(
        fixture.request("ghook", true),
        |_| Ok(()),
        |_| {
            Ok((
                0,
                b"{\"schema_version\":1,\"response_capability\":true,\"ghook_version\":\"9.8.8\"}"
                    .to_vec(),
            ))
        },
        |_| panic!("prepare must not run after a version mismatch"),
    );
    assert_eq!(
        result.unwrap_err(),
        "ghook --runtime-stamp reports 9.8.8, but the candidate reports 9.8.7"
    );
    assert_eq!(fs::read_dir(&fixture.bin_dir).unwrap().count(), 0);
}

#[test]
fn restore_cannot_bypass_a_runtime_probe_execution_failure() {
    let fixture = Fixture::new();
    let result = stage_with(
        fixture.request("ghook", true),
        |_| Ok(()),
        |_| Err("ghook --runtime-stamp timed out after 10 seconds".into()),
        |_| panic!("prepare must not run after a probe timeout"),
    );
    assert_eq!(
        result.unwrap_err(),
        "ghook --runtime-stamp timed out after 10 seconds"
    );
    assert_eq!(fs::read_dir(&fixture.bin_dir).unwrap().count(), 0);
}

#[test]
fn rejects_unknown_workspace_members_before_touching_the_destination() {
    let fixture = Fixture::new();
    let result = stage_candidate(fixture.request("../foreign", false), |_| {
        panic!("no preparation for an unknown member")
    });
    assert_eq!(
        result.unwrap_err(),
        "unknown workspace binary set member: ../foreign"
    );
    assert_eq!(fs::read_dir(&fixture.bin_dir).unwrap().count(), 0);
}

#[test]
#[cfg(unix)]
fn workspace_stage_refuses_missing_bin_dir_without_creating_it() {
    let fixture = Fixture::new();
    let missing = fixture.bin_dir.with_file_name("absent");

    let error = refused_workspace_stage(&fixture, &missing);

    assert!(error.contains("bin directory does not exist"), "{error}");
    assert!(!missing.exists());
}

#[test]
#[cfg(unix)]
fn workspace_stage_refuses_untrusted_ancestor_before_writing() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new();
    let root = fixture.bin_dir.parent().unwrap();
    fs::set_permissions(root, fs::Permissions::from_mode(0o777)).unwrap();

    let error = refused_workspace_stage(&fixture, &fixture.bin_dir);

    assert!(error.contains("writable only by its owner"), "{error}");
    assert_eq!(fs::read_dir(&fixture.bin_dir).unwrap().count(), 0);
}

#[cfg(unix)]
fn refused_workspace_stage(fixture: &Fixture, bin_dir: &Path) -> String {
    stage_with(
        StageRequest {
            member: "gcode",
            source: &fixture.source,
            bin_dir,
            version: "9.8.7",
            allow_unstamped_ghook: false,
        },
        |_| Ok(()),
        must_not_probe,
        |_| Ok(()),
    )
    .expect_err("an untrusted bin dir must refuse workspace staging")
}

#[test]
fn refuses_positional_runtime_stamp_json() {
    let fixture = Fixture::new();
    let result = stage_with(
        fixture.request("ghook", false),
        |_| Ok(()),
        |_| Ok((0, br#"["9.8.7", 1, true]"#.to_vec())),
        |_| Ok(()),
    );
    assert_eq!(
        result.err().as_deref(),
        Some("ghook does not support --runtime-stamp (exit 0); rebuild ghook from this workspace")
    );
    assert_eq!(fs::read_dir(&fixture.bin_dir).unwrap().count(), 0);
}
