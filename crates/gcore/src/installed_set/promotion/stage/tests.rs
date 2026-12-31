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
        assert!(
            directory.exists(),
            "a probed companion stage is kept for the sweep"
        );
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
fn refuses_a_signed_copy_reporting_a_different_version_and_keeps_its_probed_stage() {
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
    assert_kept_stage(&fixture.bin_dir, "gclient");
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
    assert_kept_stage(&fixture.bin_dir, "ghook");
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
    assert_kept_stage(&fixture.bin_dir, "ghook");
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
    assert_kept_stage(&fixture.bin_dir, "ghook");
}

#[test]
fn rejects_unknown_workspace_members_before_touching_the_destination() {
    let fixture = Fixture::new();
    let result = stage_candidate(fixture.request("../foreign", false), None, |_| {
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
    assert_kept_stage(&fixture.bin_dir, "ghook");
}

/// A stage whose copy was exec'd stays for the sweep: a deferred Gatekeeper exec scan must
/// still find the path. It is the only entry, private, and named for its member.
fn assert_kept_stage(bin_dir: &Path, member: &str) {
    let entries: Vec<_> = fs::read_dir(bin_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(entries.len(), 1, "{entries:?}");
    let name = entries[0].file_name().unwrap().to_str().unwrap().to_owned();
    let prefix = format!(".{}-staging-", native_bin_name(member));
    let suffix = name
        .strip_prefix(&prefix)
        .unwrap_or_else(|| panic!("{name}"));
    assert!(suffix.len() == 32 && suffix.bytes().all(|byte| byte.is_ascii_hexdigit()));
    assert!(entries[0].join(native_bin_name(member)).is_file());
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(fs::metadata(&entries[0]).unwrap().mode() & 0o777, 0o700);
    }
}

#[test]
fn a_successfully_probed_ghook_stage_outlives_its_candidate() {
    let fixture = Fixture::new();
    let staged = stage_with(
        fixture.request("ghook", false),
        |_| Ok(()),
        |_| Ok((0, STAMP.to_vec())),
        |_| Ok(()),
    )
    .expect("stage signed ghook");
    drop(staged);
    assert_kept_stage(&fixture.bin_dir, "ghook");
}

#[cfg(unix)]
mod sweep {
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::{Path, PathBuf};
    use std::time::{Duration, SystemTime};

    use super::super::{STAGE_SWEEP_AGE, sweep_stale_stages};

    const HEX: &str = "0123456789abcdef0123456789abcdef";

    fn stage(bin_dir: &Path, name: &str, mode: u32) -> PathBuf {
        let directory = bin_dir.join(name);
        fs::create_dir(&directory).unwrap();
        fs::write(directory.join("payload"), b"staged").unwrap();
        fs::set_permissions(&directory, fs::Permissions::from_mode(mode)).unwrap();
        directory
    }

    fn after_grace() -> SystemTime {
        SystemTime::now() + STAGE_SWEEP_AGE + Duration::from_secs(60)
    }

    #[test]
    fn the_stage_sweep_age_outlasts_the_deferred_exec_scan() {
        assert_eq!(STAGE_SWEEP_AGE, Duration::from_secs(60 * 60));
    }

    #[test]
    fn removes_only_private_exec_stages_older_than_the_sweep_age() {
        let root = tempfile::tempdir().unwrap();
        let bin_dir = root.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        let swept = [
            stage(&bin_dir, &format!(".ghook-staging-{HEX}"), 0o700),
            stage(&bin_dir, &format!(".gclient-staging-{HEX}"), 0o700),
            stage(&bin_dir, &format!(".gobby-restore-{HEX}"), 0o700),
        ];
        let kept = [
            // Group or world access: not a stage this code made.
            stage(&bin_dir, &format!(".gcode-staging-{HEX}"), 0o755),
            // Not exactly 32 lowercase hex digits after the prefix.
            stage(&bin_dir, ".gdaemon-staging-0123", 0o700),
            stage(
                &bin_dir,
                &format!(".gdaemon-staging-{}", HEX.to_uppercase()),
                0o700,
            ),
            // Receipt backups and generations are never exec stages.
            stage(&bin_dir, &format!(".release-receipt-backup-{HEX}"), 0o700),
            stage(&bin_dir, &format!(".unknown-staging-{HEX}"), 0o700),
            stage(&bin_dir, "generations", 0o700),
        ];
        let target = root.path().join("outside");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("payload"), b"outside").unwrap();
        let linked = bin_dir.join(format!(".gterm-staging-{HEX}"));
        symlink(&target, &linked).unwrap();
        let stamp = bin_dir.join(".gdaemon-schema-identity.json");
        let receipt = bin_dir.join(".ghook-release-identity.json");
        fs::write(&stamp, b"{}").unwrap();
        fs::write(&receipt, b"{}").unwrap();

        assert_eq!(sweep_stale_stages(&bin_dir, SystemTime::now()).unwrap(), 0);
        assert!(swept.iter().all(|directory| directory.exists()));

        assert_eq!(
            sweep_stale_stages(&bin_dir, after_grace()).unwrap(),
            swept.len()
        );
        assert!(swept.iter().all(|directory| !directory.exists()));
        assert!(
            kept.iter()
                .all(|directory| directory.join("payload").exists())
        );
        assert!(
            fs::symlink_metadata(&linked)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read(target.join("payload")).unwrap(), b"outside");
        assert!(stamp.exists() && receipt.exists());
    }

    #[test]
    fn a_missing_bin_dir_sweeps_nothing() {
        let root = tempfile::tempdir().unwrap();
        let missing = root.path().join("bin");
        assert_eq!(sweep_stale_stages(&missing, after_grace()).unwrap(), 0);
        assert!(!missing.exists());
    }
}

#[cfg(windows)]
mod windows_sweep {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, SystemTime};

    use windows_sys::Win32::Storage::FileSystem::{DELETE, FILE_LIST_DIRECTORY, FILE_TRAVERSE};

    use super::super::{StagingDirectory, sweep_stale_stages};
    use crate::files_home::windows::nt;
    use crate::windows_security::test_fixtures::{
        assert_owner_only, dir_with_dacl, foreign_owned_dir, held_handle, junction,
        with_group_default_owner,
    };

    const HEX: &str = "0123456789abcdef0123456789abcdef";
    const SWEEP_AGE: Duration = Duration::from_secs(60 * 60);

    /// The owner is set explicitly: an elevated process may create for Administrators.
    fn stage(bin_dir: &Path, name: &str) -> PathBuf {
        let directory = bin_dir.join(name);
        dir_with_dacl("owned stage", &directory, "D:P(A;;FA;;;OW)");
        fs::write(directory.join("payload"), b"staged").unwrap();
        directory
    }

    fn after_grace() -> SystemTime {
        SystemTime::now() + SWEEP_AGE + Duration::from_secs(60)
    }

    #[test]
    fn removes_only_stages_this_user_owns_older_than_the_sweep_age() {
        let root = tempfile::tempdir().unwrap();
        let bin_dir = root.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        let swept = [
            stage(&bin_dir, &format!(".ghook.exe-staging-{HEX}")),
            stage(&bin_dir, &format!(".gclient.exe-staging-{HEX}")),
            stage(&bin_dir, &format!(".gobby-restore-{HEX}")),
        ];
        let foreign = bin_dir.join(format!(".gcode.exe-staging-{HEX}"));
        foreign_owned_dir("foreign stage", &foreign);
        fs::write(foreign.join("payload"), b"foreign").unwrap();
        let kept = [
            foreign,
            // Not exactly 32 lowercase hex digits after the prefix.
            stage(&bin_dir, ".gdaemon.exe-staging-0123"),
            stage(
                &bin_dir,
                &format!(".gdaemon.exe-staging-{}", HEX.to_uppercase()),
            ),
            // Receipt backups and generations are never exec stages.
            stage(&bin_dir, &format!(".release-receipt-backup-{HEX}")),
            stage(&bin_dir, &format!(".unknown-staging-{HEX}")),
            stage(&bin_dir, "generations"),
        ];
        let target = stage(root.path(), "outside");
        let linked = bin_dir.join(format!(".gterm.exe-staging-{HEX}"));
        junction("linked stage", &linked, &target);
        let file = bin_dir.join(format!(".gmcp.exe-staging-{HEX}"));
        fs::write(&file, b"file").unwrap();

        assert_eq!(sweep_stale_stages(&bin_dir, SystemTime::now()).unwrap(), 0);
        assert!(swept.iter().all(|directory| directory.exists()));

        assert_eq!(
            sweep_stale_stages(&bin_dir, after_grace()).unwrap(),
            swept.len()
        );
        assert!(swept.iter().all(|directory| !directory.exists()));
        assert!(
            kept.iter()
                .all(|directory| directory.join("payload").exists())
        );
        assert!(fs::symlink_metadata(&linked).is_ok());
        assert_eq!(fs::read(target.join("payload")).unwrap(), b"staged");
        assert_eq!(fs::read(&file).unwrap(), b"file");
    }

    #[test]
    fn removal_of_a_deeply_nested_stage_needs_no_deep_stack() {
        const LEVELS: usize = 4_000;
        let root = tempfile::tempdir().unwrap();
        let deep = stage(root.path(), "deep");
        let access = FILE_LIST_DIRECTORY | FILE_TRAVERSE;
        let name = nt::entry_name("d".as_ref()).unwrap();
        // Built below held handles, because the full path is too long for the path functions.
        let mut level = held_handle("deep stage", &deep, access);
        for _ in 0..LEVELS {
            level = nt::create_private_folder_at(&level, &name, access).unwrap();
        }
        drop(level);

        let held = held_handle("deep stage", &deep, DELETE);
        // Fewer than 70 bytes of stack for each level.
        std::thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(move || nt::delete_tree(&held))
            .unwrap()
            .join()
            .unwrap()
            .unwrap();

        assert!(!deep.exists());
    }

    #[test]
    fn removal_follows_the_checked_stage_and_never_its_name_or_a_link() {
        let root = tempfile::tempdir().unwrap();
        let outside = stage(root.path(), "outside");
        let checked = stage(root.path(), "checked");
        fs::create_dir_all(checked.join("nested").join("deeper")).unwrap();
        fs::write(checked.join("nested").join("payload"), b"nested").unwrap();
        junction(
            "nested link",
            &checked.join("nested").join("link"),
            &outside,
        );

        let held = held_handle("checked stage", &checked, DELETE);
        let moved = root.path().join("moved");
        fs::rename(&checked, &moved).unwrap();
        let replacement = stage(root.path(), "checked");
        nt::delete_tree(&held).unwrap();
        drop(held);

        assert!(!moved.exists());
        assert_eq!(fs::read(replacement.join("payload")).unwrap(), b"staged");
        assert_eq!(fs::read(outside.join("payload")).unwrap(), b"staged");
    }

    #[test]
    fn a_staging_directory_is_owner_only_and_the_sweep_removes_it() {
        let root = tempfile::tempdir().unwrap();
        // The parent grants an inheritable entry that a new directory must not take.
        let bin_dir = root.path().join("bin");
        dir_with_dacl(
            "shared bin directory",
            &bin_dir,
            "D:P(A;OICI;FA;;;OW)(A;OICI;FR;;;WD)",
        );
        let dropped = StagingDirectory::create(&bin_dir, "ghook.exe-staging").unwrap();
        let path = dropped.path().to_owned();
        assert_owner_only(&path);
        fs::write(path.join("payload"), b"staged").unwrap();
        drop(dropped);
        assert!(!path.exists());

        let mut kept = with_group_default_owner("staging default owner", || {
            StagingDirectory::create(&bin_dir, "ghook.exe-staging").unwrap()
        });
        assert_owner_only(kept.path());
        kept.keep_for_exec_scan();
        let path = kept.path().to_owned();
        drop(kept);
        assert_eq!(sweep_stale_stages(&bin_dir, after_grace()).unwrap(), 1);
        assert!(!path.exists());
    }

    #[test]
    fn a_stage_that_others_may_read_is_kept() {
        let root = tempfile::tempdir().unwrap();
        let shared = root.path().join(format!(".ghook.exe-staging-{HEX}"));
        dir_with_dacl("shared stage", &shared, "D:P(A;;FA;;;OW)(A;;FR;;;WD)");

        assert_eq!(sweep_stale_stages(root.path(), after_grace()).unwrap(), 0);
        assert!(shared.exists());
    }

    #[test]
    fn a_stage_whose_owner_cannot_be_read_is_kept_and_the_sweep_goes_on() {
        let root = tempfile::tempdir().unwrap();
        let bin_dir = root.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        // DELETE and SYNCHRONIZE only, so READ_CONTROL is refused and cleanup still works.
        let unreadable = bin_dir.join(format!(".gcode.exe-staging-{HEX}"));
        dir_with_dacl("unreadable stage", &unreadable, "D:P(A;;0x110000;;;OW)");
        let swept = stage(&bin_dir, &format!(".ghook.exe-staging-{HEX}"));

        assert_eq!(sweep_stale_stages(&bin_dir, after_grace()).unwrap(), 1);
        assert!(!swept.exists());
        fs::remove_dir(&unreadable).unwrap();
    }

    #[test]
    fn a_linked_bin_dir_is_refused_and_a_missing_one_sweeps_nothing() {
        let root = tempfile::tempdir().unwrap();
        let bin_dir = root.path().join("bin");
        assert_eq!(sweep_stale_stages(&bin_dir, after_grace()).unwrap(), 0);
        assert!(!bin_dir.exists());

        let target = root.path().join("outside");
        fs::create_dir(&target).unwrap();
        let kept = stage(&target, &format!(".ghook.exe-staging-{HEX}"));
        junction("linked bin directory", &bin_dir, &target);
        assert!(sweep_stale_stages(&bin_dir, after_grace()).is_err());
        assert!(kept.join("payload").exists());
    }
}
