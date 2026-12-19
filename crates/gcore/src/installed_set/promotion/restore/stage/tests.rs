use std::fs;
use std::path::{Path, PathBuf};

use tempfile::TempDir;

use super::*;
use crate::installed_set::native_bin_name;
use crate::installed_set::promotion::release::file_digest;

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

    fn member(&self, name: &'static str) -> RetainedMember {
        let binary = self.retained.join(native_bin_name(name));
        let sidecar = self.retained.join(format!(".{name}-version"));
        fs::write(&binary, format!("retained {name}")).unwrap();
        fs::write(&sidecar, format!("{VERSION}\n")).unwrap();
        let sha256 = file_digest(&binary).unwrap();
        RetainedMember {
            name,
            version: VERSION.to_owned(),
            sha256,
            files: vec![binary, sidecar],
        }
    }

    fn stage(
        &self,
        members: Vec<RetainedMember>,
        probe: impl FnMut(&Path) -> Option<String>,
    ) -> Result<RestoreStage, String> {
        stage_checked_restore(&self.bin, GENERATION, members, probe)
    }

    fn assert_no_staging(&self) {
        let entries = fs::read_dir(&self.bin)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        assert_eq!(entries, ["generations"]);
    }

    /// A probed restore stage stays for the sweep beside the generations, private.
    fn assert_kept_stage(&self) {
        let mut entries = fs::read_dir(&self.bin)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        entries.sort();
        assert_eq!(entries.len(), 2, "{entries:?}");
        assert_eq!(entries[1], "generations");
        let suffix = entries[0].strip_prefix(".gobby-restore-").unwrap();
        assert!(suffix.len() == 32 && suffix.bytes().all(|byte| byte.is_ascii_hexdigit()));
        let metadata = fs::metadata(self.bin.join(&entries[0])).unwrap();
        assert_eq!(
            std::os::unix::fs::PermissionsExt::mode(&metadata.permissions()) & 0o777,
            0o700
        );
    }
}

fn must_not_probe(_: &Path) -> Option<String> {
    panic!("invalid stage must not run any retained executable")
}

#[test]
fn creates_detached_stage_for_exact_members_and_sidecars_and_keeps_it_after_the_probe() {
    let fixture = Fixture::new();
    let member = fixture.member("gterm");
    let binary = fixture.retained.join(native_bin_name("gterm"));
    let sidecar = fixture.retained.join(".gterm-version");
    let mut probed = Vec::new();
    let stage = fixture
        .stage(vec![member], |path| {
            probed.push(path.to_path_buf());
            Some(VERSION.into())
        })
        .unwrap();
    let directory = stage.directory().to_path_buf();
    assert_eq!(directory.parent(), Some(fixture.bin.as_path()));
    assert_eq!(stage.members()[0].name, "gterm");
    let staged_binary = directory.join(native_bin_name("gterm"));
    let staged_sidecar = directory.join(".gterm-version");
    assert_eq!(
        stage.members()[0].files,
        [staged_binary.clone(), staged_sidecar.clone()]
    );
    assert_eq!(probed.as_slice(), std::slice::from_ref(&staged_binary));
    fs::write(binary, b"changed retained binary").unwrap();
    fs::write(sidecar, b"changed retained sidecar").unwrap();
    assert_eq!(fs::read(staged_binary).unwrap(), b"retained gterm");
    assert_eq!(
        fs::read_to_string(staged_sidecar).unwrap(),
        format!("{VERSION}\n")
    );
    drop(stage);
    assert!(
        directory.exists(),
        "a probed restore stage is kept for the sweep"
    );
    fixture.assert_kept_stage();
}

#[test]
fn omits_the_unverified_gobby_executable_alias() {
    let fixture = Fixture::new();
    let mut member = fixture.member("gclient");
    let alias_name = native_bin_name("gobby");
    let retained_alias = fixture.retained.join(&alias_name);
    fs::write(&retained_alias, b"different executable bytes").unwrap();
    member.files.push(retained_alias.clone());

    let stage = fixture
        .stage(vec![member], |_| Some(VERSION.into()))
        .unwrap();
    assert_eq!(stage.members()[0].files.len(), 2);
    assert!(!stage.directory().join(alias_name).exists());
    assert_eq!(
        fs::read(retained_alias).unwrap(),
        b"different executable bytes"
    );
}

#[cfg(unix)]
#[test]
fn preserves_retained_modes_under_private_stage_directory() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new();
    let member = fixture.member("gdaemon");
    fs::set_permissions(&member.files[0], fs::Permissions::from_mode(0o751)).unwrap();
    fs::set_permissions(&member.files[1], fs::Permissions::from_mode(0o640)).unwrap();
    let stage = fixture
        .stage(vec![member], |_| Some(VERSION.into()))
        .unwrap();
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(stage.directory()), 0o700);
    assert_eq!(mode(&stage.members()[0].files[0]), 0o751);
    assert_eq!(mode(&stage.members()[0].files[1]), 0o640);
}

#[test]
fn rejects_changed_later_executable_before_any_probe_and_cleans_partial_stage() {
    let fixture = Fixture::new();
    let first = fixture.member("gterm");
    let later = fixture.member("gdaemon");
    fs::write(&later.files[0], b"changed bytes").unwrap();
    let error = fixture
        .stage(vec![first, later], must_not_probe)
        .err()
        .unwrap();
    assert!(error.contains("sha256"), "{error}");
    fixture.assert_no_staging();
}

#[cfg(unix)]
#[test]
fn rejects_same_bytes_through_retained_symlink_before_probe() {
    let fixture = Fixture::new();
    let member = fixture.member("gdaemon");
    let outside = fixture.bin.join("outside");
    fs::rename(&member.files[0], &outside).unwrap();
    std::os::unix::fs::symlink(&outside, &member.files[0]).unwrap();
    let error = fixture.stage(vec![member], must_not_probe).err().unwrap();
    assert!(error.contains("regular retained file"), "{error}");
    assert_eq!(fs::read(&outside).unwrap(), b"retained gdaemon");
    fs::remove_file(outside).unwrap();
    fixture.assert_no_staging();
}

#[test]
fn refuses_redirected_generation_directory_before_staging() {
    let fixture = Fixture::new();
    let member = fixture.member("gdaemon");
    let outside = fixture.bin.join("outside");
    fs::rename(&fixture.retained, &outside).unwrap();
    std::os::unix::fs::symlink(&outside, &fixture.retained).unwrap();
    let error = fixture.stage(vec![member], must_not_probe).err().unwrap();
    assert!(error.contains("retained generation directory"), "{error}");
    fs::remove_dir_all(outside).unwrap();
    fixture.assert_no_staging();
}

#[test]
fn copies_the_whole_selection_before_first_probe_and_cleans_on_later_missing_file() {
    let fixture = Fixture::new();
    let first = fixture.member("gterm");
    let later = fixture.member("gdaemon");
    fs::remove_file(&later.files[1]).unwrap();
    let error = fixture
        .stage(vec![first, later], must_not_probe)
        .err()
        .unwrap();
    assert!(error.contains(".gdaemon-version"), "{error}");
    fixture.assert_no_staging();
}

#[test]
fn refuses_wrong_staged_version_and_keeps_the_probed_stage() {
    let fixture = Fixture::new();
    let member = fixture.member("gdaemon");
    let error = fixture
        .stage(vec![member], |_| Some("9.1.3".into()))
        .err()
        .unwrap();
    assert!(
        error.contains("version") && error.contains("9.1.3"),
        "{error}"
    );
    fixture.assert_kept_stage();
}
