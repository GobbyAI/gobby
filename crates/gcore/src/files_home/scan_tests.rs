//! The held root scan, directory identity and checked tree removal.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::num::NonZeroUsize;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};

use super::hook::{Action, Hook, Point};
use super::{CaptureStep, DirectoryScan, FilesHome, FilesHomeError, Identity, RelPath, Unlinked};

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// A fresh temp dir by its canonical path (`/var` is a symlink on macOS), and its guard.
fn scratch() -> (tempfile::TempDir, PathBuf) {
    let temp = tempfile::tempdir().expect("a temp dir");
    let path = fs::canonicalize(temp.path()).expect("canonicalize the temp dir");
    (temp, path)
}

/// A private 0700 root named `root` under a 0755 `parent` in `base`.
fn private_root(base: &Path) -> PathBuf {
    let parent = base.join("parent");
    let root = parent.join("root");
    fs::create_dir_all(&root).expect("create the root");
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o755)).expect("chmod parent");
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).expect("chmod root");
    root
}

fn rel(raw: &str) -> RelPath {
    RelPath::new(raw).expect("a plain relative path parses")
}

/// The sibling capture directory `hold` places beside `root`.
fn capture_dir(root: &Path) -> PathBuf {
    let name = root.file_name().expect("root has a name").to_string_lossy();
    root.with_file_name(format!(".{name}.gobby-capture"))
}

fn identity_of(path: &Path) -> Identity {
    let metadata = fs::symlink_metadata(path).expect("stat the fixture");
    Identity {
        dev: metadata.dev(),
        ino: metadata.ino(),
    }
}

fn set(names: &[&str]) -> BTreeSet<OsString> {
    names.iter().map(OsString::from).collect()
}

/// Every name `scan` yields, read one name per page.
fn drain(home: &FilesHome, scan: &mut DirectoryScan) -> Result<BTreeSet<OsString>, FilesHomeError> {
    let mut names = BTreeSet::new();
    loop {
        let page = home.next_directory_page(scan, NonZeroUsize::MIN)?;
        names.extend(page.names);
        if page.complete {
            return Ok(names);
        }
    }
}

/// `dir/one`, `dir/two` and `dir/sub/three`.
fn tree(dir: &Path) {
    fs::create_dir_all(dir.join("sub")).expect("create the tree");
    for (name, bytes) in [("one", b"1"), ("two", b"2"), ("sub/three", b"3")] {
        fs::write(dir.join(name), bytes).expect("write a tree file");
    }
}

/// Every path below `dir`, relative and sorted, without following a symlink.
fn listing(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(next) = pending.pop() {
        for entry in fs::read_dir(&next).expect("list a tree directory") {
            let path = entry.expect("a tree entry").path();
            if fs::symlink_metadata(&path).expect("stat an entry").is_dir() {
                pending.push(path.clone());
            }
            found.push(
                path.strip_prefix(dir)
                    .expect("below the tree")
                    .to_path_buf(),
            );
        }
    }
    found.sort();
    found
}

/// A hook that fails the `nth` (from 0) firing of `point` and proceeds everywhere else.
fn fail_at(point: Point, nth: usize) -> Hook {
    let mut seen = 0;
    Box::new(move |at| {
        if at != point {
            return Action::Proceed;
        }
        seen += 1;
        if seen == nth + 1 {
            Action::Fail(io::Error::other("injected tree removal failure"))
        } else {
            Action::Proceed
        }
    })
}

/// The root's identity is that of the held directory, also once its path names another one.
#[test]
fn root_identity_stays_with_the_held_directory() -> TestResult {
    let (_scratch, base) = scratch();
    let root = private_root(&base);
    let held = identity_of(&root);
    let home = FilesHome::hold(&root)?;
    assert_eq!(home.root_identity(), held);
    fs::rename(&root, root.with_file_name("moved"))?;
    fs::create_dir(&root)?;
    assert_ne!(identity_of(&root), held);
    assert_eq!(home.root_identity(), held);
    Ok(())
}

/// Listing streams immediate names through independent cursors; a symlink root is refused for
/// identity and removal; an interior symlink is removed as a leaf without being followed; a
/// stale identity removes nothing.
#[test]
fn held_scan_and_tree_removal_refuse_symlink_and_changed_identity() -> TestResult {
    let (_scratch, base) = scratch();
    let root = private_root(&base);
    let outside = base.join("outside");
    fs::create_dir(&outside)?;
    fs::write(outside.join("sentinel"), b"keep")?;
    let home = FilesHome::hold(&root)?;
    tree(&root.join("doomed"));
    symlink(&outside, root.join("doomed/sub/link"))?;
    symlink(&outside, root.join("linked"))?;
    fs::write(root.join("unrelated"), b"stay")?;

    let top = set(&["doomed", "linked", "unrelated"]);
    let mut first = home.scan_root()?;
    let mut second = home.scan_root()?;
    let early = home.next_directory_page(&mut first, NonZeroUsize::MIN)?;
    assert_eq!(drain(&home, &mut second)?, top, "an independent cursor");
    let mut rest = drain(&home, &mut first)?;
    rest.extend(early.names);
    assert_eq!(rest, top);
    let mut nested = home.scan_directory(&rel("doomed/sub"))?;
    assert_eq!(drain(&home, &mut nested)?, set(&["link", "three"]));

    let doomed = home.dir_identity(&rel("doomed"))?;
    assert_eq!(doomed, identity_of(&root.join("doomed")));
    assert!(matches!(
        home.dir_identity(&rel("linked")),
        Err(FilesHomeError::Symlink)
    ));
    assert!(matches!(
        home.remove_tree_if(&rel("linked"), doomed),
        Err(FilesHomeError::Symlink)
    ));
    assert!(fs::symlink_metadata(root.join("linked"))?.is_symlink());

    fs::rename(root.join("doomed"), root.join("moved"))?;
    tree(&root.join("doomed"));
    assert_eq!(
        home.remove_tree_if(&rel("doomed"), doomed)?,
        Unlinked::Changed
    );
    assert_eq!(
        listing(&root.join("doomed")).len(),
        4,
        "the replacement stays"
    );

    assert_eq!(
        home.remove_tree_if(&rel("moved"), doomed)?,
        Unlinked::Removed
    );
    assert!(fs::symlink_metadata(root.join("moved")).is_err());
    assert_eq!(fs::read(outside.join("sentinel"))?, b"keep");
    assert_eq!(fs::read(root.join("unrelated"))?, b"stay");
    assert_eq!(
        home.remove_tree_if(&rel("moved"), doomed)?,
        Unlinked::Missing
    );
    assert_eq!(fs::read_dir(capture_dir(&root))?.count(), 0);
    Ok(())
}

/// A failure after a descendant was removed leaves the partial tree parked, never restored
/// over its original name, and the next hold lists it.
#[test]
fn partial_tree_removal_parks_surviving_entries() -> TestResult {
    let (_scratch, base) = scratch();
    let root = private_root(&base);
    let mut home = FilesHome::hold(&root)?;
    tree(&root.join("doomed"));
    let expected = home.dir_identity(&rel("doomed"))?;
    home.set_hook(fail_at(Point::TreeRemove, 1));

    let outcome = home.remove_tree_if(&rel("doomed"), expected);
    let Err(FilesHomeError::AfterCapture {
        step: CaptureStep::TreeRemove,
        parked: Some(parked),
        restored: false,
    }) = outcome
    else {
        return Err(format!("expected a parked partial tree: {outcome:?}").into());
    };
    assert!(fs::symlink_metadata(root.join("doomed")).is_err());
    let kept = capture_dir(&root).join(parked.as_str());
    assert_eq!(identity_of(&kept), expected);
    assert_eq!(
        listing(&kept).len(),
        3,
        "exactly one descendant was removed"
    );
    drop(home);
    assert!(FilesHome::hold(&root)?.parked().contains(&parked));
    Ok(())
}

/// A failure before the first descendant is removed restores the whole tree to its name.
#[test]
fn tree_removal_restores_before_any_destruction() -> TestResult {
    let (_scratch, base) = scratch();
    let root = private_root(&base);
    let mut home = FilesHome::hold(&root)?;
    tree(&root.join("doomed"));
    let before = listing(&root.join("doomed"));
    let expected = home.dir_identity(&rel("doomed"))?;
    home.set_hook(fail_at(Point::TreeRemove, 0));

    let outcome = home.remove_tree_if(&rel("doomed"), expected);
    assert!(
        matches!(
            outcome,
            Err(FilesHomeError::AfterCapture {
                step: CaptureStep::TreeRemove,
                parked: None,
                restored: true,
            })
        ),
        "{outcome:?}"
    );
    assert_eq!(identity_of(&root.join("doomed")), expected);
    assert_eq!(listing(&root.join("doomed")), before);
    assert_eq!(fs::read_dir(capture_dir(&root))?.count(), 0);
    Ok(())
}

/// A descendant replaced through access held from before the capture is never removed: the
/// replacement stays and the untouched tree is restored to its name.
#[test]
fn a_replaced_descendant_is_kept_and_the_tree_restored() -> TestResult {
    let (_scratch, base) = scratch();
    let root = private_root(&base);
    let mut home = FilesHome::hold(&root)?;
    fs::create_dir(root.join("doomed"))?;
    fs::write(root.join("doomed/only"), b"original")?;
    let expected = home.dir_identity(&rel("doomed"))?;
    let capture = capture_dir(&root);
    let aside = base.join("aside");
    let mut fired = false;
    home.set_hook(Box::new(move |at| {
        if at == Point::TreeRemove && !fired {
            fired = true;
            let captured = fs::read_dir(&capture)
                .expect("list the capture")
                .next()
                .expect("the captured tree")
                .expect("a capture entry")
                .path();
            fs::rename(captured.join("only"), &aside).expect("move the descendant aside");
            fs::write(captured.join("only"), b"replacement").expect("write the replacement");
        }
        Action::Proceed
    }));

    let outcome = home.remove_tree_if(&rel("doomed"), expected);
    assert!(
        matches!(
            outcome,
            Err(FilesHomeError::AfterCapture {
                step: CaptureStep::TreeRemove,
                parked: None,
                restored: true,
            })
        ),
        "{outcome:?}"
    );
    assert_eq!(identity_of(&root.join("doomed")), expected);
    assert_eq!(fs::read(root.join("doomed/only"))?, b"replacement");
    assert_eq!(fs::read(base.join("aside"))?, b"original");
    assert_eq!(fs::read_dir(capture_dir(&root))?.count(), 0);
    Ok(())
}

/// A captured tree that is not the expected one is never traversed: when a competitor takes
/// its name before the restore, it stays parked and the competitor is kept.
#[test]
fn a_mismatched_tree_capture_parks_without_loss() -> TestResult {
    let (_scratch, base) = scratch();
    let root = private_root(&base);
    let mut home = FilesHome::hold(&root)?;
    tree(&root.join("doomed"));
    let stale = home.dir_identity(&rel("doomed"))?;
    fs::rename(root.join("doomed"), root.join("moved"))?;
    tree(&root.join("doomed"));
    let replacement = identity_of(&root.join("doomed"));
    let competitor = root.join("doomed");
    let mut fired = false;
    home.set_hook(Box::new(move |at| {
        if at == Point::AfterCapture && !fired {
            fired = true;
            fs::create_dir(&competitor).expect("take the vacated name");
            fs::write(competitor.join("competitor"), b"c").expect("mark the competitor");
        }
        Action::Proceed
    }));

    let outcome = home.remove_tree_if(&rel("doomed"), stale)?;
    let Unlinked::Conflict { parked } = outcome else {
        return Err(format!("expected a parked conflict: {outcome:?}").into());
    };
    assert_eq!(fs::read(root.join("doomed/competitor"))?, b"c");
    let kept = capture_dir(&root).join(parked.as_str());
    assert_eq!(identity_of(&kept), replacement);
    assert_eq!(listing(&kept).len(), 4, "the parked tree is intact");
    assert_eq!(listing(&root.join("moved")).len(), 4);
    Ok(())
}
