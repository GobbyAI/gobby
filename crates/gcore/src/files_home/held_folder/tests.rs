use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{ErrorKind, Read as _, Write as _};
use std::path::{Path, PathBuf};

use super::{HeldEditError, HeldFolder};
use crate::files_home::{Durability, FilesHomeError};

/// A fresh temp dir by its canonical path (`/var` is a symlink on macOS), and its guard.
fn scratch() -> (tempfile::TempDir, PathBuf) {
    let temp = tempfile::tempdir().expect("a temp dir");
    let path = fs::canonicalize(temp.path()).expect("canonicalize the temp dir");
    (temp, path)
}

fn hold(path: &Path) -> HeldFolder {
    HeldFolder::hold(path).expect("hold the folder")
}

#[test]
fn admitted_owned_file_identity_follows_the_opened_object() {
    let (_temp, path) = scratch();
    let folder = hold(&path);
    let name = OsStr::new("original");
    let saved = OsStr::new("saved");
    create(&folder, "original", "same contents");
    let first = folder
        .open_owned_admitted(name)
        .expect("admit original file");

    folder
        .rename_new(name, saved)
        .expect("rename original file");
    create(&folder, "original", "same contents");
    let captured = folder.open_owned_admitted(saved).expect("admit saved file");
    let replacement = folder
        .open_owned_admitted(name)
        .expect("admit replacement file");

    assert_eq!(first.identity(), captured.identity());
    assert_ne!(first.identity(), replacement.identity());
}

#[test]
fn held_directory_identity_follows_the_opened_directory() {
    let (_temp, path) = scratch();
    let source = path.join("source");
    let saved = path.join("saved");
    fs::create_dir(&source).expect("create source directory");
    let first = hold(&source);
    fs::rename(&source, &saved).expect("rename the original directory");
    fs::create_dir(&source).expect("create replacement directory");

    assert!(
        first
            .same_directory(&hold(&saved))
            .expect("compare original directory")
    );
    assert!(
        !first
            .same_directory(&hold(&source))
            .expect("compare replacement directory")
    );
}

#[test]
fn held_edit_restores_a_different_file_with_matching_bytes() {
    let (_temp, path) = scratch();
    let folder = hold(&path);
    let name = OsStr::new("config");
    let capture = folder
        .create_edit_stage(OsStr::new("capture"))
        .expect("private capture");
    create(&folder, "config", "original");
    let admitted = folder
        .open_owned_admitted(name)
        .expect("admit original file");
    folder
        .rename_new(name, OsStr::new("old"))
        .expect("move the admitted file");
    create(&folder, "config", "original");
    let successor = folder
        .open_owned_admitted(name)
        .expect("admit the successor");

    let result = folder.edit_owned_file(name, &admitted, (&capture, name), None, |_| Ok(true));

    assert!(matches!(
        result,
        Err(HeldEditError::Restored {
            cause: FilesHomeError::IdentityChanged,
            ..
        })
    ));
    let restored = folder
        .open_owned_admitted(name)
        .expect("admit the restored file");
    assert_eq!(restored.identity(), successor.identity());
    assert!(capture.names().expect("list private capture").is_empty());
}

#[test]
fn held_edit_restores_in_place_changes_to_the_admitted_file() {
    let (_temp, path) = scratch();
    let folder = hold(&path);
    let name = OsStr::new("config");
    let capture = folder
        .create_edit_stage(OsStr::new("capture"))
        .expect("private capture");
    create(&folder, "config", "original");
    let admitted = folder
        .open_owned_admitted(name)
        .expect("admit original file");
    fs::write(path.join(name), b"changed").expect("edit existing file in place");

    let result = folder.edit_owned_file(name, &admitted, (&capture, name), None, |mut file| {
        let mut actual = Vec::new();
        file.read_to_end(&mut actual)?;
        Ok(actual == b"original")
    });

    assert!(matches!(result, Err(HeldEditError::Restored { .. })));
    assert_eq!(
        text(&folder, "config").expect("read the restored file"),
        "changed"
    );
    assert!(capture.names().expect("list private capture").is_empty());
}

#[test]
fn held_edit_keeps_the_capture_when_a_successor_takes_the_name() {
    let (_temp, path) = scratch();
    let folder = hold(&path);
    let name = OsStr::new("config");
    let stage = folder
        .create_edit_stage(OsStr::new("edit"))
        .expect("private edit stage");
    let staged = OsStr::new("staged");
    create(&folder, "config", "original");
    create(&stage, "staged", "replacement");
    let admitted = folder
        .open_owned_admitted(name)
        .expect("admit original file");

    let result = folder.edit_owned_file(
        name,
        &admitted,
        (&stage, name),
        Some((&stage, staged)),
        |mut file| {
            let mut actual = Vec::new();
            file.read_to_end(&mut actual)?;
            create(&folder, "config", "successor");
            Ok(actual == b"original")
        },
    );

    assert!(matches!(result, Err(HeldEditError::Parked { .. })));
    assert_eq!(
        text(&folder, "config").expect("read the successor"),
        "successor"
    );
    assert_eq!(
        text(&stage, "config").expect("read the captured original"),
        "original"
    );
    assert_eq!(
        text(&stage, "staged").expect("read the staged replacement"),
        "replacement"
    );
}

#[test]
fn held_edit_publishes_the_completed_replacement_and_keeps_original() {
    let (_temp, path) = scratch();
    let folder = hold(&path);
    let name = OsStr::new("config");
    let stage = folder
        .create_edit_stage(OsStr::new("edit"))
        .expect("private edit stage");
    let staged = OsStr::new("staged");
    create(&folder, "config", "original");
    let mut replacement = stage.create(staged).expect("reserve the replacement");
    replacement
        .write_all(b"replacement")
        .expect("write the replacement");
    replacement.sync_all().expect("sync the replacement");
    drop(replacement);
    let admitted = folder
        .open_owned_admitted(name)
        .expect("admit original file");

    let result = folder.edit_owned_file(
        name,
        &admitted,
        (&stage, name),
        Some((&stage, staged)),
        |mut file| {
            let mut actual = Vec::new();
            file.read_to_end(&mut actual)?;
            Ok(actual == b"original")
        },
    );

    assert_eq!(
        result.expect("publish the replacement"),
        Durability::Complete
    );
    assert_eq!(
        text(&folder, "config").expect("read the replacement"),
        "replacement"
    );
    assert_eq!(
        text(&stage, "config").expect("read the captured original"),
        "original"
    );
    assert_eq!(
        stage.names().expect("list the retained capture"),
        [name.to_os_string()]
    );
}

#[cfg(unix)]
#[test]
fn held_directory_move_never_overwrites_or_follows_links() {
    use std::os::unix::fs::symlink;

    let (_temp, base) = scratch();
    let root = hold(&base);
    let source = root
        .create_folder(OsStr::new("source"))
        .expect("source folder");
    create(&source, "note", "held");
    let destination = root
        .create_folder(OsStr::new("destination"))
        .expect("destination folder");
    destination
        .create_folder(OsStr::new("taken"))
        .expect("occupied destination");
    symlink(base.join("source"), base.join("source-link")).expect("source link");
    symlink(base.join("source"), base.join("destination/link")).expect("destination link");

    assert!(
        root.rename_folder_new_into(
            OsStr::new("source-link"),
            &destination,
            OsStr::new("unused")
        )
        .is_err()
    );
    for name in ["taken", "link"] {
        assert!(
            root.rename_folder_new_into(OsStr::new("source"), &destination, OsStr::new(name))
                .is_err()
        );
    }
    assert!(!base.join("destination/unused").exists());
    assert_eq!(text(&source, "note").as_deref(), Ok("held"));
    root.rename_folder_new_into(OsStr::new("source"), &destination, OsStr::new("moved"))
        .expect("move directory");
    assert!(!base.join("source").exists());
    let moved = destination
        .folder(OsStr::new("moved"))
        .expect("reopen moved folder");
    assert_eq!(text(&moved, "note").as_deref(), Ok("held"));
}

#[cfg(windows)]
#[test]
fn windows_held_directory_move() {
    let (_temp, base) = scratch();
    let root = hold(&base);
    root.create_folder(OsStr::new("source"))
        .expect("source folder");
    let destination = root
        .create_folder(OsStr::new("destination"))
        .expect("destination folder");
    destination
        .create_folder(OsStr::new("taken"))
        .expect("occupied destination");
    assert!(
        root.rename_folder_new_into(OsStr::new("source"), &destination, OsStr::new("taken"))
            .is_err()
    );
    root.rename_folder_new_into(OsStr::new("source"), &destination, OsStr::new("moved"))
        .expect("move directory");
    assert!(!base.join("source").exists());
    assert!(destination.folder(OsStr::new("moved")).is_ok());
}

#[test]
fn held_file_replace_publishes_complete_bytes() {
    let (_temp, base) = scratch();
    let root = hold(&base);
    let name = OsStr::new("owner.json");
    root.replace_file(name, b"old bytes")
        .expect("initial publish");
    let mut old = root.open(name).expect("hold original file");
    root.replace_file(name, b"complete new bytes")
        .expect("atomic replace");
    assert_eq!(
        text(&root, "owner.json").as_deref(),
        Ok("complete new bytes")
    );
    let mut old_bytes = Vec::new();
    old.read_to_end(&mut old_bytes).expect("read original");
    assert_eq!(old_bytes, b"old bytes");
    assert_eq!(
        root.names().expect("list after replacement"),
        vec![OsString::from(name)]
    );
}

#[cfg(unix)]
#[test]
fn held_file_replace_refuses_link_and_directory() {
    use std::os::unix::fs::symlink;

    let (_temp, base) = scratch();
    let root = hold(&base);
    create(&root, "original", "unchanged");
    symlink(base.join("original"), base.join("link")).expect("target link");
    root.create_folder(OsStr::new("directory"))
        .expect("directory target");
    let mut original_names = root.names().expect("list before refusal");
    original_names.sort();
    for name in ["link", "directory"] {
        assert!(root.replace_file(OsStr::new(name), b"replacement").is_err());
    }
    let mut names = root.names().expect("list after refusal");
    names.sort();
    assert_eq!(names, original_names);
    assert_eq!(text(&root, "original").as_deref(), Ok("unchanged"));
    assert!(
        fs::symlink_metadata(base.join("link"))
            .expect("target metadata")
            .is_symlink()
    );
}

#[test]
fn held_directory_sync_survives_rename() {
    let (_temp, base) = scratch();
    let root = hold(&base);
    let original = root
        .create_folder(OsStr::new("original"))
        .expect("create directory");
    root.rename_folder_new_into(OsStr::new("original"), &root, OsStr::new("moved"))
        .expect("rename directory");
    original.sync().expect("sync held directory");
    assert!(root.folder(OsStr::new("moved")).is_ok());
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

fn create(folder: &HeldFolder, name: &str, text: &str) {
    folder
        .create(OsStr::new(name))
        .expect("create the file")
        .write_all(text.as_bytes())
        .expect("write the file");
}

/// The kind of I/O error in `result`, or the result as text.
fn io_kind<T: std::fmt::Debug>(result: Result<T, FilesHomeError>) -> Result<ErrorKind, String> {
    match result {
        Err(FilesHomeError::Io(error)) => Ok(error.kind()),
        other => Err(format!("{other:?}")),
    }
}

#[test]
fn a_created_file_never_replaces_an_entry() {
    let (_temp, base) = scratch();
    let folder = hold(&base);
    create(&folder, "new.txt", "new");
    assert_eq!(
        io_kind(folder.create(OsStr::new("new.txt"))),
        Ok(ErrorKind::AlreadyExists)
    );
    assert_eq!(text(&folder, "new.txt"), Ok("new".to_owned()));
}

#[cfg(unix)]
#[test]
fn a_created_file_is_private() {
    use std::os::unix::fs::PermissionsExt as _;

    let (_temp, base) = scratch();
    create(&hold(&base), "new.txt", "new");
    let mode = fs::metadata(base.join("new.txt"))
        .expect("stat the file")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
}

#[test]
fn a_rename_never_replaces_an_entry() {
    let (_temp, base) = scratch();
    let folder = hold(&base);
    create(&folder, "staged", "staged");
    create(&folder, "taken", "taken");
    let rename = |to: &str| folder.rename_new(OsStr::new("staged"), OsStr::new(to));
    assert_eq!(io_kind(rename("taken")), Ok(ErrorKind::AlreadyExists));
    rename("free").expect("rename to a free name");
    assert_eq!(text(&folder, "taken"), Ok("taken".to_owned()));
    assert_eq!(text(&folder, "free"), Ok("staged".to_owned()));
    assert!(!base.join("staged").exists());
}

#[test]
fn a_removed_file_is_gone() {
    let (_temp, base) = scratch();
    fs::write(base.join("one.txt"), "one").expect("write the file");
    let folder = hold(&base);
    folder.remove(OsStr::new("one.txt")).expect("remove it");
    assert!(!base.join("one.txt").exists());
    assert_eq!(
        io_kind(folder.remove(OsStr::new("one.txt"))),
        Ok(ErrorKind::NotFound)
    );
}

#[test]
fn an_inner_folder_is_created_once() {
    let (_temp, base) = scratch();
    let folder = hold(&base);
    for name in ["one.txt", "two.txt"] {
        let inner = folder
            .create_folder(OsStr::new("inner"))
            .expect("create or hold the inner folder");
        create(&inner, name, name);
    }
    assert_eq!(
        ["one.txt", "two.txt"].map(|name| fs::read_to_string(base.join("inner").join(name)).ok()),
        ["one.txt", "two.txt"].map(|name| Some(name.to_owned()))
    );
}

#[test]
fn only_a_single_component_is_written() {
    let (_temp, base) = scratch();
    fs::write(base.join("one.txt"), "one").expect("write the file");
    let folder = hold(&base);
    let one = OsStr::new("one.txt");
    for name in ["", ".", "..", "inner/two.txt", "/"] {
        let bad = OsStr::new(name);
        let refused = [
            folder.create(bad).map(drop),
            folder.create_folder(bad).map(drop),
            folder.rename_new(one, bad),
            folder.rename_new(bad, one),
            folder.remove(bad),
            folder.create_private_folder(bad).map(drop),
            folder.rename_new_into(one, &folder, bad),
            folder.rename_new_into(bad, &folder, one),
            folder.remove_private_folder(bad, &folder).map(drop),
        ];
        for (index, result) in refused.into_iter().enumerate() {
            assert!(
                matches!(result, Err(FilesHomeError::InvalidPath)),
                "{name:?} {index}: {result:?}"
            );
        }
    }
    assert_eq!(text(&folder, "one.txt"), Ok("one".to_owned()));
}

/// A link to another folder takes the held folder's name. Every write still reaches the held
/// one.
#[cfg(unix)]
#[test]
fn writes_stay_in_the_held_folder() {
    use std::os::unix::fs::symlink;

    let (_temp, base) = scratch();
    let [path, moved, other] = ["folder", "moved", "other"].map(|name| base.join(name));
    fs::create_dir(&path).expect("create the folder");
    fs::create_dir(&other).expect("create another folder");
    let folder = hold(&path);
    fs::rename(&path, &moved).expect("move the folder");
    symlink(&other, &path).expect("link its old name to the other folder");

    create(&folder, "staged", "staged");
    folder
        .rename_new(OsStr::new("staged"), OsStr::new("final"))
        .expect("rename the file");
    folder
        .create_folder(OsStr::new("inner"))
        .expect("create the inner folder");
    let names = |path: &Path| {
        let mut names = hold(path).names().expect("list the folder");
        names.sort();
        names
    };
    assert_eq!(names(&moved), ["final", "inner"].map(OsString::from));
    assert_eq!(names(&other), Vec::<OsString>::new());
}

#[cfg(unix)]
#[test]
fn a_linked_name_is_not_written_through() {
    use std::os::unix::fs::symlink;

    let (_temp, base) = scratch();
    fs::create_dir(base.join("other")).expect("create another folder");
    symlink("other", base.join("inner")).expect("link to the other folder");
    symlink("other/absent", base.join("file")).expect("link to an absent file");
    let folder = hold(&base);
    let inner = folder.create_folder(OsStr::new("inner"));
    assert!(matches!(inner, Err(FilesHomeError::Symlink)), "{inner:?}");
    assert_eq!(
        io_kind(folder.create(OsStr::new("file"))),
        Ok(ErrorKind::AlreadyExists)
    );
    assert!(!base.join("other/absent").exists());
}

#[test]
fn a_private_folder_is_always_new() {
    let (_temp, base) = scratch();
    let folder = hold(&base);
    let stage = folder
        .create_private_folder(OsStr::new("stage"))
        .expect("create the private folder");
    create(&stage, "inside.txt", "inside");
    assert_eq!(
        io_kind(folder.create_private_folder(OsStr::new("stage"))),
        Ok(ErrorKind::AlreadyExists)
    );
    assert_eq!(text(&stage, "inside.txt"), Ok("inside".to_owned()));
}

#[cfg(unix)]
#[test]
fn a_private_folder_is_owner_only() {
    use std::os::unix::fs::PermissionsExt as _;

    let (_temp, base) = scratch();
    hold(&base)
        .create_private_folder(OsStr::new("stage"))
        .expect("create the private folder");
    let mode = fs::metadata(base.join("stage"))
        .expect("stat the folder")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o700);
}

#[cfg(unix)]
#[test]
fn a_private_folder_never_takes_a_linked_name() {
    use std::os::unix::fs::symlink;

    let (_temp, base) = scratch();
    fs::create_dir(base.join("other")).expect("create another folder");
    symlink("other", base.join("linked")).expect("link to the other folder");
    assert_eq!(
        io_kind(hold(&base).create_private_folder(OsStr::new("linked"))),
        Ok(ErrorKind::AlreadyExists)
    );
    assert_eq!(
        hold(&base.join("other")).names().expect("list"),
        Vec::<OsString>::new()
    );
}

#[test]
fn a_rename_into_another_folder_never_replaces_an_entry() {
    let (_temp, base) = scratch();
    let folder = hold(&base);
    let stage = folder
        .create_private_folder(OsStr::new("stage"))
        .expect("create the stage");
    create(&stage, "staged", "staged");
    create(&folder, "taken", "taken");
    let rename = |to: &str| stage.rename_new_into(OsStr::new("staged"), &folder, OsStr::new(to));
    assert_eq!(io_kind(rename("taken")), Ok(ErrorKind::AlreadyExists));
    rename("free").expect("move to a free name");
    assert_eq!(text(&folder, "taken"), Ok("taken".to_owned()));
    assert_eq!(text(&folder, "free"), Ok("staged".to_owned()));
    assert_eq!(
        stage.names().expect("list the stage"),
        Vec::<OsString>::new()
    );
}

#[test]
fn only_an_empty_private_folder_is_removed() {
    let (_temp, base) = scratch();
    let folder = hold(&base);
    let stage = folder
        .create_private_folder(OsStr::new("stage"))
        .expect("create the stage");
    create(&stage, "staged", "staged");
    let kept = folder.remove_private_folder(OsStr::new("stage"), &stage);
    assert!(matches!(kept, Err(FilesHomeError::Io(_))), "{kept:?}");
    assert_eq!(text(&stage, "staged"), Ok("staged".to_owned()));
    stage.remove(OsStr::new("staged")).expect("empty the stage");
    let removed = folder
        .remove_private_folder(OsStr::new("stage"), &stage)
        .expect("remove the empty stage");
    drop(stage);
    assert!(removed);
    assert!(!base.join("stage").exists());
}

/// In a folder others may write, they could rename the stage away and put another folder under
/// its name, so the stage is kept. A sticky folder of ours lets nobody else rename it.
#[cfg(unix)]
#[test]
fn a_private_folder_is_removed_only_where_its_name_cannot_be_swapped() {
    use std::os::unix::fs::PermissionsExt as _;

    let (_temp, base) = scratch();
    for (mode, removed) in [(0o777, false), (0o1777, true), (0o755, true)] {
        let parent = base.join(format!("{mode:o}"));
        fs::create_dir(&parent).expect("create the parent");
        fs::set_permissions(&parent, fs::Permissions::from_mode(mode)).expect("set its mode");
        let folder = hold(&parent);
        let stage = folder
            .create_private_folder(OsStr::new("stage"))
            .expect("create the stage");
        let outcome = folder
            .remove_private_folder(OsStr::new("stage"), &stage)
            .expect("remove or keep the stage");
        assert_eq!(outcome, removed, "{mode:o}");
        assert_eq!(parent.join("stage").exists(), !removed, "{mode:o}");
    }
}

/// Only the held folder itself is removed: a folder swapped in under its name, or any other
/// name, is left alone.
#[cfg(unix)]
#[test]
fn a_private_folder_removal_never_reaches_another_folder() {
    let (_temp, base) = scratch();
    let folder = hold(&base);
    let stage = folder
        .create_private_folder(OsStr::new("stage"))
        .expect("create the stage");
    fs::create_dir(base.join("sibling")).expect("create a sibling");
    let sibling = folder.remove_private_folder(OsStr::new("sibling"), &stage);
    assert!(matches!(sibling, Ok(false)), "{sibling:?}");
    fs::rename(base.join("stage"), base.join("moved")).expect("move the stage away");
    fs::create_dir(base.join("stage")).expect("put another folder at its name");
    let swapped = folder.remove_private_folder(OsStr::new("stage"), &stage);
    assert!(matches!(swapped, Ok(false)), "{swapped:?}");
    for name in ["sibling", "moved", "stage"] {
        assert!(base.join(name).is_dir(), "{name} kept");
    }
}

/// An inherited extended ACL could grant others what mode 0700 denies.
#[cfg(target_os = "macos")]
#[test]
fn a_private_folder_refuses_an_inherited_acl() {
    let (_temp, base) = scratch();
    let parent = base.join("shared");
    fs::create_dir(&parent).expect("create the parent");
    let status = std::process::Command::new("/bin/chmod")
        .arg("+a")
        .arg("everyone allow list,search,add_file,add_subdirectory,delete_child,file_inherit,directory_inherit")
        .arg(&parent)
        .status()
        .expect("run chmod");
    assert!(status.success(), "add an inheritable ACL");
    let created = hold(&parent).create_private_folder(OsStr::new("stage"));
    assert!(
        matches!(created, Err(FilesHomeError::Untrusted(_))),
        "{created:?}"
    );
}
