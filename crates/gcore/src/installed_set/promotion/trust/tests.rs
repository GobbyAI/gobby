use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use tempfile::TempDir;

use super::trusted_bin_dir;

const OWNER_REASON: &str =
    "must be a directory owned by the user or root and writable only by its owner";
const MISSING_REASON: &str = "bin directory does not exist";

struct Chain {
    root: TempDir,
    parent: PathBuf,
    bin: PathBuf,
}

impl Chain {
    fn new() -> Self {
        Self::within(tempfile::tempdir().unwrap())
    }

    fn within(root: TempDir) -> Self {
        let parent = root.path().join("parent");
        let bin = parent.join("bin");
        fs::create_dir_all(&bin).unwrap();
        for directory in [&parent, &bin] {
            set_mode(directory, 0o755);
        }
        Self { root, parent, bin }
    }
}

fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

#[test]
fn accepts_owner_only_chain_and_returns_canonical_path() {
    let chain = Chain::new();
    let open = chain.root.path().join("open");
    fs::create_dir(&open).unwrap();
    set_mode(&open, 0o777);
    let link = open.join("link");
    symlink(&chain.bin, &link).unwrap();
    let canonical = chain.bin.canonicalize().unwrap();

    assert_eq!(trusted_bin_dir(&chain.bin).unwrap(), canonical);
    // A later operation never crosses the foreign-writable directory that held the link.
    assert_eq!(trusted_bin_dir(&link).unwrap(), canonical);
}

#[test]
fn accepts_root_owned_sticky_ancestor() {
    let chain = Chain::within(tempfile::tempdir_in("/tmp").unwrap());

    assert_eq!(
        trusted_bin_dir(&chain.bin).unwrap(),
        chain.bin.canonicalize().unwrap()
    );
}

#[test]
fn refuses_group_or_other_writable_bin_dir() {
    for mode in [0o775, 0o757, 0o1777] {
        let chain = Chain::new();
        set_mode(&chain.bin, mode);
        let error = trusted_bin_dir(&chain.bin).expect_err("writable bin dir must refuse");

        assert!(
            error.to_string().contains(OWNER_REASON),
            "{mode:o}: {error}"
        );
    }
}

#[test]
fn refuses_writable_ancestor_unless_root_owned_and_sticky() {
    for mode in [0o777, 0o775, 0o1777] {
        let chain = Chain::new();
        set_mode(&chain.parent, mode);
        let error = trusted_bin_dir(&chain.bin).expect_err("writable ancestor must refuse");

        assert!(
            error.to_string().contains(OWNER_REASON),
            "{mode:o}: {error}"
        );
    }
}

#[test]
fn refuses_ancestors_owned_by_another_user() {
    use std::os::unix::fs::MetadataExt;

    let chain = Chain::new();
    let foreign = fs::metadata(chain.root.path()).unwrap().uid() + 1;
    let error = super::trusted_bin_dir_as(&chain.bin, foreign)
        .expect_err("directories owned by another user must refuse");

    assert!(error.to_string().contains(OWNER_REASON), "{error}");
}

#[test]
fn refuses_missing_bin_dir_without_creating_it() {
    let chain = Chain::new();
    let missing = chain.parent.join("absent");
    let error = trusted_bin_dir(&missing).expect_err("missing bin dir must refuse");

    assert!(error.to_string().contains(MISSING_REASON), "{error}");
    assert!(!missing.exists());
}

#[test]
fn refuses_a_bin_path_that_is_not_a_directory() {
    let chain = Chain::new();
    let file = chain.parent.join("file");
    fs::write(&file, b"").unwrap();
    let error = trusted_bin_dir(&file).expect_err("a file is not a bin dir");

    assert!(error.to_string().contains(OWNER_REASON), "{error}");
}

#[cfg(target_os = "macos")]
mod acl {
    use std::process::Command;

    use super::*;

    const ACL_REASON: &str = "must not grant write access through an ACL entry";

    fn add_acl(path: &Path, entry: &str) {
        let status = Command::new("/bin/chmod")
            .args(["+a", entry])
            .arg(path)
            .status()
            .unwrap();
        assert!(status.success(), "chmod +a {entry}");
    }

    #[test]
    fn refuses_allow_write_entry_on_bin_dir_or_ancestor() {
        for (on_parent, entry) in [
            (false, "group:everyone allow add_file"),
            (false, "group:everyone allow delete_child"),
            (true, "group:everyone allow add_subdirectory"),
            (true, "group:everyone allow writesecurity"),
        ] {
            let chain = Chain::new();
            add_acl(if on_parent { &chain.parent } else { &chain.bin }, entry);
            let error = trusted_bin_dir(&chain.bin).expect_err("write ACL must refuse");

            assert!(error.to_string().contains(ACL_REASON), "{entry}: {error}");
            assert!(!error.to_string().contains("everyone"), "{error}");
        }
    }

    #[test]
    fn accepts_deny_entries_and_read_only_allow_entries() {
        let chain = Chain::new();
        for path in [&chain.parent, &chain.bin] {
            add_acl(path, "group:everyone deny delete");
            add_acl(path, "group:everyone allow list,search,readattr");
        }

        assert_eq!(
            trusted_bin_dir(&chain.bin).unwrap(),
            chain.bin.canonicalize().unwrap()
        );
    }
}
