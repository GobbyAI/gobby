//! The Windows carrier: every root path form, reparse refusal, checked handles and tree capture.
//!
//! These run only on Windows. Under ruling 31 the carrier is compiled for both MSVC targets and
//! reviewed here; its runtime proof comes from release CI.

use std::fs::{self, OpenOptions};
use std::io;
use std::num::NonZeroUsize;
use std::os::windows::fs::OpenOptionsExt as _;
use std::path::{Component, Path, PathBuf, Prefix};
use std::process::Command;

use super::hook::{Action, Hook, Point};
use super::{
    Cancel, CaptureStep, DirectoryScan, FilesHome, FilesHomeError, Published, RelPath, Unlinked,
    Untrusted,
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn rel(raw: &str) -> RelPath {
    RelPath::new(raw).expect("a plain relative path parses")
}

/// A junction at `link` to `target`; `mklink /J` needs no symlink privilege.
fn junction(link: &Path, target: &Path) -> io::Result<()> {
    let status = Command::new("cmd")
        .arg("/C")
        .arg("mklink")
        .arg("/J")
        .arg(link)
        .arg(target)
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other("mklink /J failed"))
    }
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
            Action::Fail(io::Error::other("injected carrier failure"))
        } else {
            Action::Proceed
        }
    })
}

fn write(home: &FilesHome, rel: &RelPath, bytes: &[u8]) -> Result<Published, FilesHomeError> {
    home.write_stream(rel, bytes, 1 << 20, &Cancel::new())
}

fn read(home: &FilesHome, rel: &RelPath) -> Result<Vec<u8>, FilesHomeError> {
    let file = home.open_read(rel)?;
    let mut out = Vec::new();
    home.read_range(&file, 0..file.len(), &mut out)?;
    Ok(out)
}

fn names(home: &FilesHome, scan: &mut DirectoryScan) -> Result<Vec<String>, FilesHomeError> {
    let mut found = Vec::new();
    loop {
        let page = home.next_directory_page(scan, NonZeroUsize::MIN)?;
        found.extend(
            page.names
                .into_iter()
                .map(|name| name.to_string_lossy().into_owned()),
        );
        if page.complete {
            found.sort();
            return Ok(found);
        }
    }
}

/// The drive letter and the path below the drive root of a drive-absolute `path`.
fn split_drive(path: &Path) -> (char, PathBuf) {
    let mut components = path.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        panic!("a drive-absolute temp dir");
    };
    let drive = match prefix.kind() {
        Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => char::from(letter),
        other => panic!("a drive temp dir, not {other:?}"),
    };
    let below: PathBuf = components
        .filter(|component| !matches!(component, Component::RootDir))
        .collect();
    (drive, below)
}

/// Every root form Win32 makes absolute reaches the same root: drive-absolute, drive-relative
/// (climbing past any drive current directory), UNC through the admin share, verbatim and
/// device paths.
fn every_root_form_reaches_the_root(base: &Path, root: &Path) -> TestResult {
    let (drive, below) = split_drive(root);
    let below = below.display().to_string();
    let forms = [
        root.display().to_string(),
        format!("{drive}:{}{below}", "..\\".repeat(64)),
        format!("\\\\localhost\\{drive}$\\{below}"),
        format!("\\\\?\\{drive}:\\{below}"),
        format!("\\\\.\\{drive}:\\{below}"),
    ];
    for (index, form) in forms.iter().enumerate() {
        let home = FilesHome::hold(Path::new(form))?;
        write(&home, &rel(&format!("form-{index}")), form.as_bytes())?;
        assert_eq!(
            fs::read(root.join(format!("form-{index}")))?,
            form.as_bytes()
        );
    }
    let file = base.join("plain-file");
    fs::write(&file, b"x")?;
    assert!(matches!(
        FilesHome::hold(&file),
        Err(FilesHomeError::Untrusted(Untrusted::NotDirectory))
    ));
    Ok(())
}

/// A junction is refused as the root, as an intermediate root component and as a descendant,
/// and nothing is written through it.
fn reparse_points_are_refused(base: &Path, root: &Path, home: &FilesHome) -> TestResult {
    let outside = base.join("outside");
    fs::create_dir(&outside)?;
    fs::write(outside.join("sentinel"), b"keep")?;
    junction(&base.join("root-link"), root)?;
    assert!(matches!(
        FilesHome::hold(&base.join("root-link")),
        Err(FilesHomeError::Symlink)
    ));
    fs::create_dir_all(outside.join("inner"))?;
    junction(&base.join("middle"), &outside)?;
    assert!(matches!(
        FilesHome::hold(&base.join("middle").join("inner")),
        Err(FilesHomeError::Symlink)
    ));
    junction(&root.join("link"), &outside)?;
    assert!(matches!(
        home.open_read(&rel("link/sentinel")),
        Err(FilesHomeError::Symlink)
    ));
    assert!(matches!(
        write(home, &rel("link/sentinel"), b"through"),
        Err(FilesHomeError::Symlink)
    ));
    assert!(matches!(
        home.scan_directory(&rel("link")),
        Err(FilesHomeError::Symlink)
    ));
    assert!(matches!(
        home.dir_identity(&rel("link")),
        Err(FilesHomeError::Symlink)
    ));
    assert_eq!(fs::read(outside.join("sentinel"))?, b"keep");
    fs::remove_dir(root.join("link"))?;
    Ok(())
}

/// Ranged reads, streamed replacement below a created directory, a staged failure and a
/// sharing refusal that both keep the old bytes, and the checked unlink outcomes.
fn files_are_written_read_and_unlinked_through_checked_handles(
    root: &Path,
    home: &mut FilesHome,
) -> TestResult {
    let name = rel("d/e/f");
    home.ensure_dir(&rel("d/e"))?;
    write(home, &name, b"0123456789")?;
    let file = home.open_read(&name)?;
    let mut out = Vec::new();
    home.read_range(&file, 2..5, &mut out)?;
    assert_eq!(out, b"234");
    drop(file);
    let published = write(home, &name, b"second")?;
    assert_eq!(read(home, &name)?, b"second");

    home.set_hook(fail_at(Point::FileSync, 0));
    assert!(write(home, &name, b"lost").is_err());
    home.set_hook(Box::new(|_| Action::Proceed));
    assert_eq!(read(home, &name)?, b"second");
    assert_eq!(
        fs::read_dir(root.join("d/e"))?.count(),
        1,
        "no staged temp remains"
    );

    let mut staged = None;
    let refused =
        home.write_stream_before_publish(&name, &b"held back"[..], 64, &Cancel::new(), |stage| {
            staged = Some(stage);
            Err(io::Error::other("refused before publication").into())
        });
    assert!(refused.is_err(), "{refused:?}");
    assert!(staged.is_some(), "the callback sees the synced stage");
    assert_eq!(read(home, &name)?, b"second");
    assert_eq!(fs::read_dir(root.join("d/e"))?.count(), 1);

    let locked = OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(root.join("d/e/f"))?;
    assert!(write(home, &name, b"blocked").is_err());
    assert!(home.unlink_if(&name, published.identity).is_err());
    drop(locked);
    assert_eq!(read(home, &name)?, b"second");

    let stale = published.identity;
    let fresh = write(home, &name, b"third")?;
    assert_eq!(home.unlink_if(&name, stale)?, Unlinked::Changed);
    assert_eq!(read(home, &name)?, b"third");
    assert_eq!(home.unlink_if(&name, fresh.identity)?, Unlinked::Removed);
    assert_eq!(home.unlink_if(&name, fresh.identity)?, Unlinked::Missing);
    Ok(())
}

/// Independent enumeration cursors, directory identity, and tree capture: a mismatched tree
/// root is `Changed` with nothing moved (its held handle pins it), a first `TreeRemove` failure
/// restores the tree, and a later one leaves it parked for the next hold.
fn trees_are_enumerated_and_removed_by_identity(root: &Path, home: &mut FilesHome) -> TestResult {
    for tree in ["doomed", "partial"] {
        fs::create_dir_all(root.join(tree).join("sub"))?;
        for leaf in ["one", "two", "sub/three"] {
            fs::write(root.join(tree).join(leaf), leaf.as_bytes())?;
        }
    }
    let mut first = home.scan_directory(&rel("doomed"))?;
    let mut second = home.scan_directory(&rel("doomed"))?;
    let early = home.next_directory_page(&mut first, NonZeroUsize::MIN)?;
    assert_eq!(names(home, &mut second)?, ["one", "sub", "two"]);
    let mut rest = names(home, &mut first)?;
    rest.extend(
        early
            .names
            .into_iter()
            .map(|name| name.to_string_lossy().into_owned()),
    );
    rest.sort();
    assert_eq!(rest, ["one", "sub", "two"]);
    assert!(names(home, &mut home.scan_root()?)?.contains(&"doomed".to_owned()));

    let doomed = home.dir_identity(&rel("doomed"))?;
    assert_eq!(home.dir_identity(&rel("doomed"))?, doomed);
    assert_ne!(home.dir_identity(&rel("partial"))?, doomed);

    fs::rename(root.join("doomed"), root.join("moved"))?;
    fs::create_dir(root.join("doomed"))?;
    fs::write(root.join("doomed/replacement"), b"r")?;
    assert_eq!(
        home.remove_tree_if(&rel("doomed"), doomed)?,
        Unlinked::Changed
    );
    assert_eq!(fs::read(root.join("doomed/replacement"))?, b"r");

    home.set_hook(fail_at(Point::TreeRemove, 0));
    let first_failure = home.remove_tree_if(&rel("moved"), doomed);
    assert!(
        matches!(
            first_failure,
            Err(FilesHomeError::AfterCapture {
                step: CaptureStep::TreeRemove,
                parked: None,
                restored: true,
            })
        ),
        "{first_failure:?}"
    );
    assert_eq!(fs::read(root.join("moved/sub/three"))?, b"sub/three");

    let partial = home.dir_identity(&rel("partial"))?;
    home.set_hook(fail_at(Point::TreeRemove, 1));
    let later_failure = home.remove_tree_if(&rel("partial"), partial);
    let Err(FilesHomeError::AfterCapture {
        step: CaptureStep::TreeRemove,
        parked: Some(parked),
        restored: false,
    }) = later_failure
    else {
        return Err(format!("expected a parked partial tree: {later_failure:?}").into());
    };
    assert!(fs::symlink_metadata(root.join("partial")).is_err());
    assert!(FilesHome::hold(root)?.parked().contains(&parked));

    home.set_hook(Box::new(|_| Action::Proceed));
    assert_eq!(
        home.remove_tree_if(&rel("moved"), doomed)?,
        Unlinked::Removed
    );
    assert!(fs::symlink_metadata(root.join("moved")).is_err());
    assert_eq!(
        home.remove_tree_if(&rel("moved"), doomed)?,
        Unlinked::Missing
    );
    Ok(())
}

#[test]
fn windows_carrier_contains_paths_and_mutates_checked_handles() -> TestResult {
    let temp = tempfile::tempdir()?;
    let base = temp.path().to_path_buf();
    let root = base.join("root");
    fs::create_dir(&root)?;
    every_root_form_reaches_the_root(&base, &root)?;
    let mut home = FilesHome::hold(&root)?;
    reparse_points_are_refused(&base, &root, &home)?;
    files_are_written_read_and_unlinked_through_checked_handles(&root, &mut home)?;
    trees_are_enumerated_and_removed_by_identity(&root, &mut home)
}
