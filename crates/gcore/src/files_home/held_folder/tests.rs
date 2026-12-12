use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{ErrorKind, Read as _};
use std::path::{Path, PathBuf};

use super::HeldFolder;
use crate::files_home::FilesHomeError;

/// A fresh temp dir by its canonical path (`/var` is a symlink on macOS), and its guard.
fn scratch() -> (tempfile::TempDir, PathBuf) {
    let temp = tempfile::tempdir().expect("a temp dir");
    let path = fs::canonicalize(temp.path()).expect("canonicalize the temp dir");
    (temp, path)
}

fn hold(path: &Path) -> HeldFolder {
    HeldFolder::hold(path).expect("hold the folder")
}

/// The text of `name` in `folder`, or the refusal as text.
fn text(folder: &HeldFolder, name: &str) -> Result<String, String> {
    let mut file = folder
        .open(OsStr::new(name))
        .map_err(|error| format!("{error:?}"))?;
    let mut text = String::new();
    file.read_to_string(&mut text)
        .map_err(|error| error.to_string())?;
    Ok(text)
}

#[test]
fn each_open_reads_the_file_from_its_start() {
    let (_temp, base) = scratch();
    fs::write(base.join("one.txt"), "one").expect("write the file");
    let folder = hold(&base);
    assert_eq!(text(&folder, "one.txt"), Ok("one".to_owned()));
    assert_eq!(text(&folder, "one.txt"), Ok("one".to_owned()));
}

#[test]
fn an_absent_name_is_not_found() {
    let (_temp, base) = scratch();
    let folder = hold(&base);
    let opened = folder.open(OsStr::new("absent"));
    assert!(
        matches!(&opened, Err(FilesHomeError::Io(error)) if error.kind() == ErrorKind::NotFound),
        "{opened:?}"
    );
    let held = folder.folder(OsStr::new("absent"));
    assert!(
        matches!(&held, Err(FilesHomeError::Io(error)) if error.kind() == ErrorKind::NotFound),
        "{held:?}"
    );
}

#[test]
fn names_lists_the_folder_each_time() {
    let (_temp, base) = scratch();
    fs::write(base.join("one.txt"), "one").expect("write the file");
    fs::create_dir(base.join("inner")).expect("create the inner folder");
    let folder = hold(&base);
    for _ in 0..2 {
        let mut names = folder.names().expect("list the folder");
        names.sort();
        assert_eq!(names, ["inner", "one.txt"].map(OsString::from));
    }
}

#[test]
fn an_inner_folder_is_held_by_name() {
    let (_temp, base) = scratch();
    fs::create_dir(base.join("inner")).expect("create the inner folder");
    fs::write(base.join("inner/two.txt"), "two").expect("write the file");
    let inner = hold(&base)
        .folder(OsStr::new("inner"))
        .expect("hold the inner folder");
    assert_eq!(text(&inner, "two.txt"), Ok("two".to_owned()));
}

#[test]
fn only_a_single_component_is_a_name() {
    let (_temp, base) = scratch();
    fs::create_dir(base.join("inner")).expect("create the inner folder");
    fs::write(base.join("inner/two.txt"), "two").expect("write the file");
    let folder = hold(&base);
    for name in ["", ".", "..", "inner/two.txt", "/"] {
        let opened = folder.open(OsStr::new(name));
        assert!(
            matches!(opened, Err(FilesHomeError::InvalidPath)),
            "{name:?}: {opened:?}"
        );
        let held = folder.folder(OsStr::new(name));
        assert!(
            matches!(held, Err(FilesHomeError::InvalidPath)),
            "{name:?}: {held:?}"
        );
    }
    for path in [Path::new("inner"), &base.join("inner/..")] {
        let held = HeldFolder::hold(path);
        assert!(
            matches!(held, Err(FilesHomeError::InvalidPath)),
            "{path:?}: {held:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn a_held_folder_outlives_its_name() {
    let (_temp, base) = scratch();
    let path = base.join("folder");
    fs::create_dir(&path).expect("create the folder");
    fs::write(path.join("one.txt"), "one").expect("write the file");
    let folder = hold(&path);
    fs::rename(&path, base.join("moved")).expect("move the folder");
    fs::create_dir(&path).expect("create another folder");
    fs::write(path.join("one.txt"), "other").expect("write the other file");
    assert_eq!(text(&folder, "one.txt"), Ok("one".to_owned()));
}

#[cfg(unix)]
#[test]
fn only_a_regular_file_with_one_link_opens() {
    use std::os::unix::fs::symlink;

    let (_temp, base) = scratch();
    fs::write(base.join("one.txt"), "one").expect("write the file");
    symlink("one.txt", base.join("link")).expect("link to the file");
    fs::write(base.join("pair"), "pair").expect("write the paired file");
    fs::hard_link(base.join("pair"), base.join("pair-2")).expect("pair the file");
    fs::create_dir(base.join("inner")).expect("create the inner folder");
    let folder = hold(&base);

    let link = folder.open(OsStr::new("link"));
    assert!(matches!(link, Err(FilesHomeError::Symlink)), "{link:?}");
    let pair = folder.open(OsStr::new("pair"));
    assert!(matches!(pair, Err(FilesHomeError::HardLinked)), "{pair:?}");
    let inner = folder.open(OsStr::new("inner"));
    assert!(
        matches!(inner, Err(FilesHomeError::NotRegular)),
        "{inner:?}"
    );
}

#[cfg(unix)]
#[test]
fn a_folder_is_reached_without_links() {
    use std::os::unix::fs::symlink;

    let (_temp, base) = scratch();
    fs::create_dir_all(base.join("folder/inner")).expect("create the folders");
    symlink("folder", base.join("link")).expect("link to the folder");

    for path in ["link", "link/inner"] {
        let held = HeldFolder::hold(&base.join(path));
        assert!(
            matches!(held, Err(FilesHomeError::Symlink)),
            "{path}: {held:?}"
        );
    }
    let held = hold(&base).folder(OsStr::new("link"));
    assert!(matches!(held, Err(FilesHomeError::Symlink)), "{held:?}");
}
