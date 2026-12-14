use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read};
use std::ops::Range;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use super::hook::{Action, Hook, Point};
use super::{
    Cancel, CaptureStep, Durability, FilesHome, FilesHomeError, Identity, Published,
    ReadOnlyFilesHome, RelPath, Unlinked, Untrusted,
};

const OLD_BYTES: &[u8] = b"predecessor bytes\n";
const NEW_BYTES: &[u8] = b"replacement bytes\n";
const LIMIT: u64 = 8 * 1024 * 1024;

/// A fresh temp dir by its canonical path (`/var` is a symlink on macOS), and its guard.
fn scratch() -> (tempfile::TempDir, PathBuf) {
    let temp = tempfile::tempdir().expect("a temp dir");
    let path = fs::canonicalize(temp.path()).expect("canonicalize the temp dir");
    (temp, path)
}

/// Creates `path` as a directory with exactly `mode`.
fn dir_with_mode(path: &Path, mode: u32) -> PathBuf {
    fs::create_dir_all(path).unwrap_or_else(|error| panic!("mkdir {}: {error}", path.display()));
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
        .unwrap_or_else(|error| panic!("chmod {}: {error}", path.display()));
    path.to_path_buf()
}

/// A private 0700 root named `root` under a 0755 `parent` in `base`.
fn private_root(base: &Path) -> PathBuf {
    let parent = dir_with_mode(&base.join("parent"), 0o755);
    dir_with_mode(&parent.join("root"), 0o700)
}

fn rel(raw: &str) -> RelPath {
    RelPath::new(raw).expect("a plain relative path parses")
}

/// The sibling capture directory `hold` places beside `root`.
fn capture_dir(root: &Path) -> PathBuf {
    let name = root.file_name().expect("root has a name").to_string_lossy();
    root.with_file_name(format!(".{name}.gobby-capture"))
}

/// The names in `dir`, sorted; a missing directory lists as empty.
fn names(dir: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .map(|entry| {
            entry
                .expect("a directory entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    names.sort();
    names
}

fn identity_of(path: &Path) -> Identity {
    let metadata = fs::symlink_metadata(path)
        .unwrap_or_else(|error| panic!("lstat {}: {error}", path.display()));
    Identity {
        dev: metadata.dev(),
        ino: metadata.ino(),
    }
}

fn bytes_at(path: &Path) -> Option<Vec<u8>> {
    fs::read(path).ok()
}

fn mode_of(path: &Path) -> Option<u32> {
    fs::symlink_metadata(path)
        .ok()
        .map(|metadata| metadata.permissions().mode() & 0o7777)
}

/// Replaces the entry at `path` with a fresh file holding `bytes`, by rename from a scratch name.
fn swap_in(path: &Path, bytes: &[u8]) {
    let staged = path.with_file_name(".swap-staged");
    fs::write(&staged, bytes).expect("stage a replacement");
    fs::rename(&staged, path).expect("swap the replacement in");
}

/// A hook that runs `action` the first time `point` fires and proceeds everywhere else.
fn once_at(point: Point, mut action: impl FnMut() -> Action + Send + 'static) -> Hook {
    let mut fired = false;
    Box::new(move |at| {
        if at == point && !fired {
            fired = true;
            action()
        } else {
            Action::Proceed
        }
    })
}

/// A hook that runs one action per listed point, each the first time it fires.
fn at_points(mut steps: Vec<(Point, Box<dyn FnMut() -> Action + Send>)>) -> Hook {
    Box::new(
        move |at| match steps.iter().position(|(point, _)| *point == at) {
            Some(index) => (steps.remove(index).1)(),
            None => Action::Proceed,
        },
    )
}

/// A hook that runs `action` at `HoldAncestor` for the root's immediate parent and proceeds
/// everywhere else, so every other ancestor reads its real owner.
fn at_parent(root: &Path, mut action: impl FnMut() -> Action + Send + 'static) -> Hook {
    let parent = root.parent().expect("the root has a parent");
    // One anchor per component of the parent path, `/` included; the last one is the parent.
    let parent_index = parent.components().count() - 1;
    let mut seen = 0;
    Box::new(move |at| {
        if at != Point::HoldAncestor {
            return Action::Proceed;
        }
        let index = seen;
        seen += 1;
        if index == parent_index {
            action()
        } else {
            Action::Proceed
        }
    })
}

fn eio() -> Action {
    Action::Fail(io::Error::from_raw_os_error(libc::EIO))
}

fn mkfifo(path: &Path) {
    let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())
        .expect("a temp path has no NUL");
    // SAFETY: `name` is a valid NUL-terminated C string that outlives the call.
    let status = unsafe { libc::mkfifo(name.as_ptr(), 0o600) };
    assert_eq!(status, 0, "make {} a FIFO", path.display());
}

/// The number of descriptors this process holds open.
fn open_descriptors() -> usize {
    fs::read_dir("/dev/fd").expect("list /dev/fd").count()
}

/// Set in the child process `in_isolated_process` starts.
const ISOLATED_ENV: &str = "GOBBY_FILES_HOME_ISOLATED_TEST";

/// Runs the test `name` of this module alone in a fresh run of this test binary, with one test
/// thread, so no concurrent test opens or closes a descriptor while it counts them. Returns true
/// inside that child, where the caller runs its body. In the parent it asserts that the child
/// ran exactly that one test and it passed, then returns false.
fn in_isolated_process(name: &str) -> bool {
    if std::env::var_os(ISOLATED_ENV).is_some() {
        return true;
    }
    let module = module_path!()
        .split_once("::")
        .map_or(module_path!(), |(_, rest)| rest);
    let test = format!("{module}::{name}");
    let output = std::process::Command::new(std::env::current_exe().expect("the test binary"))
        .args([test.as_str(), "--exact", "--test-threads=1", "--nocapture"])
        .env(ISOLATED_ENV, "1")
        .output()
        .expect("run the test binary");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("test result: ok. 1 passed;"),
        "{test} alone in its own process passes: {}\n{stdout}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    false
}

/// Holds `root` and streams `bytes` to `rel` with no cancellation.
fn write_through(home: &FilesHome, path: &str, bytes: &[u8]) -> Result<Published, FilesHomeError> {
    home.write_stream(&rel(path), bytes, LIMIT, &Cancel::new())
}

/// A source that yields `bytes` in `chunk`-sized reads and cancels `cancel` after the first.
struct CancellingSource<'a> {
    bytes: &'a [u8],
    chunk: usize,
    cancel: &'a Cancel,
}

impl Read for CancellingSource<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let take = self.chunk.min(buf.len()).min(self.bytes.len());
        buf[..take].copy_from_slice(&self.bytes[..take]);
        self.bytes = &self.bytes[take..];
        self.cancel.cancel();
        Ok(take)
    }
}

/// A source that yields some bytes and then fails.
struct FailingSource {
    sent: bool,
}

impl Read for FailingSource {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.sent {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        }
        self.sent = true;
        let take = buf.len().min(4);
        buf[..take].copy_from_slice(&b"part"[..take]);
        Ok(take)
    }
}

/// Every byte value, repeated to `len` bytes.
fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|index| (index % 251) as u8).collect()
}

#[test]
fn directory_scan_pages_are_bounded_and_exact() {
    let (_scratch, base) = scratch();
    let root = private_root(&base);
    let home = FilesHome::hold(&root).expect("trusted root");
    let subtree = rel("cron");
    home.ensure_dir(&subtree).expect("create cron directory");
    #[cfg(target_os = "linux")]
    let raw_name = <OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(b"raw-\xff");
    #[cfg(not(target_os = "linux"))]
    let raw_name = OsStr::new("raw-雪");
    let expected = [
        OsStr::new("first"),
        OsStr::new("fourth"),
        raw_name,
        OsStr::new("second"),
        OsStr::new("third"),
    ];
    for name in expected {
        fs::create_dir(root.join("cron").join(name)).expect("fixture directory");
    }
    let mut scan = home.scan_directory(&subtree).expect("hold scan");
    let limit = std::num::NonZeroUsize::new(2).expect("nonzero page limit");
    let first = home
        .next_directory_page(&mut scan, limit)
        .expect("first page");
    assert_eq!(first.names.len(), 2);
    assert!(!first.complete);
    let second = home
        .next_directory_page(&mut scan, limit)
        .expect("second page");
    assert_eq!(second.names.len(), 2);
    assert!(!second.complete);
    let last = home
        .next_directory_page(&mut scan, limit)
        .expect("last page");
    assert_eq!(last.names.len(), 1);
    assert!(last.complete);
    let mut names = [first.names, second.names, last.names].concat();
    names.sort();
    assert_eq!(names, expected);
}

#[test]
fn directory_scan_refuses_a_subtree_moved_between_pages() {
    let (_scratch, base) = scratch();
    let root = private_root(&base);
    let home = FilesHome::hold(&root).expect("trusted root");
    let subtree = rel("cron/active");
    home.ensure_dir(&subtree).expect("create scan directory");
    fs::create_dir(root.join("cron/active/run")).expect("fixture directory");
    let mut scan = home.scan_directory(&subtree).expect("hold scan");
    let limit = std::num::NonZeroUsize::MIN;
    let first = home
        .next_directory_page(&mut scan, limit)
        .expect("first page");
    assert_eq!(first.names, ["run"]);
    assert!(!first.complete);
    fs::rename(root.join("cron"), root.join("moved")).expect("move ancestor");
    assert!(matches!(
        home.next_directory_page(&mut scan, limit),
        Err(FilesHomeError::IdentityChanged)
    ));
    assert!(root.join("moved/active/run").is_dir());
}

#[test]
fn directory_scan_refuses_replaced_anchors() {
    for replace_root in [false, true] {
        let (_scratch, base) = scratch();
        let root = private_root(&base);
        let home = FilesHome::hold(&root).expect("trusted root");
        let subtree = rel("cron");
        home.ensure_dir(&subtree).expect("create cron directory");
        let mut scan = home.scan_directory(&subtree).expect("hold scan");
        let directory = if replace_root {
            root.clone()
        } else {
            root.join("cron")
        };
        fs::rename(&directory, directory.with_extension("original")).expect("move original");
        dir_with_mode(&directory, 0o700);
        if replace_root {
            dir_with_mode(&root.join("cron"), 0o700);
        }
        let limit = std::num::NonZeroUsize::new(1).expect("nonzero page limit");
        assert!(matches!(
            home.next_directory_page(&mut scan, limit),
            Err(FilesHomeError::IdentityChanged)
        ));
    }
}

// ---------------------------------------------------------------------------------------------
// The writer boundary at hold.
// ---------------------------------------------------------------------------------------------

/// A private root under a normal 0755 parent is held, and `hold` creates the 0700 sibling
/// capture directory on the root's device, outside the root, with nothing parked.
#[test]
fn hold_accepts_a_private_root_under_a_normal_0755_parent_and_creates_the_sibling_capture() {
    let (_temp, base) = scratch();
    let root = private_root(&base);

    let held = FilesHome::hold(&root);

    assert!(
        held.is_ok(),
        "a 0700 root under a 0755 parent is held: {held:?}"
    );
    let capture = capture_dir(&root);
    assert_eq!(
        mode_of(&capture),
        Some(0o700),
        "the capture directory is a 0700 directory"
    );
    assert!(
        fs::symlink_metadata(&capture).is_ok_and(|m| m.is_dir()),
        "capture is a directory"
    );
    assert_eq!(
        identity_of(&capture).dev,
        identity_of(&root).dev,
        "capture is on root's device"
    );
    assert!(
        !capture.starts_with(&root),
        "the capture directory lies outside the root"
    );
    assert!(
        held.is_ok_and(|home| home.parked().is_empty()),
        "nothing is parked"
    );
}

/// A root owned by the effective uid but with group or other mode bits is refused.
#[test]
fn hold_refuses_a_root_with_group_or_other_mode_bits() {
    let (_temp, base) = scratch();
    let mut outcomes = Vec::new();
    for mode in [0o755, 0o701, 0o770] {
        let root = dir_with_mode(&base.join(format!("root-{mode:o}")), mode);
        outcomes.push((
            mode,
            FilesHome::hold(&root)
                .map(|_| ())
                .map_err(|e| e.to_string()),
        ));
    }

    let refused = Err(FilesHomeError::Untrusted(Untrusted::RootMode).to_string());
    assert_eq!(
        outcomes,
        vec![
            (0o755, refused.clone()),
            (0o701, refused.clone()),
            (0o770, refused)
        ],
        "a root with any of 0o077 set is refused as RootMode"
    );
}

/// A root owned by another uid is refused; the owner comes from a stub on the root's fstat.
#[test]
fn hold_refuses_a_foreign_owned_root() {
    let (_temp, base) = scratch();
    let root = private_root(&base);

    let held = FilesHome::hold_hooked(&root, once_at(Point::HoldRoot, || Action::ForeignOwner));

    assert!(
        matches!(held, Err(FilesHomeError::Untrusted(Untrusted::RootOwner))),
        "a root another uid owns is refused as RootOwner: {held:?}"
    );
}

/// An ancestor owned by neither uid 0 nor the effective uid is refused; the owner of the root's
/// immediate parent comes from a stub on that ancestor's fstat, and every other ancestor reads
/// its real owner.
#[test]
fn hold_refuses_an_ancestor_owned_by_neither_uid_0_nor_the_effective_uid() {
    let (_temp, base) = scratch();
    let root = private_root(&base);

    let held = FilesHome::hold_hooked(&root, at_parent(&root, || Action::ForeignOwner));

    assert!(
        matches!(
            held,
            Err(FilesHomeError::Untrusted(Untrusted::AncestorOwner))
        ),
        "a parent another uid owns is refused as AncestorOwner: {held:?}"
    );
    assert!(
        !capture_dir(&root).exists(),
        "the refusal comes before the capture directory is created"
    );
}

/// A root that is a symlink to a private directory, a regular file or missing is refused.
#[test]
fn hold_refuses_a_symlinked_regular_or_missing_root() {
    let (_temp, base) = scratch();
    let target = private_root(&base);
    let link = base.join("parent").join("link");
    std::os::unix::fs::symlink(&target, &link).expect("symlink the root");
    let file = base.join("parent").join("file");
    fs::write(&file, b"x").expect("a regular file");
    fs::set_permissions(&file, fs::Permissions::from_mode(0o700)).expect("chmod the file");
    let missing = base.join("parent").join("missing");

    let outcomes: Vec<bool> = [&link, &file, &missing]
        .into_iter()
        .map(|path| {
            matches!(
                FilesHome::hold(path),
                Err(FilesHomeError::Untrusted(Untrusted::NotDirectory))
            )
        })
        .collect();

    assert_eq!(
        outcomes,
        vec![true, true, true],
        "symlink, file and missing root: NotDirectory"
    );
}

/// A root under a parent writable by group or other, without the sticky bit, is refused.
#[test]
fn hold_refuses_a_root_under_a_group_or_other_writable_parent_without_sticky() {
    let (_temp, base) = scratch();
    let mut outcomes = Vec::new();
    for mode in [0o777, 0o775, 0o757] {
        let parent = dir_with_mode(&base.join(format!("parent-{mode:o}")), 0o755);
        let root = dir_with_mode(&parent.join("root"), 0o700);
        fs::set_permissions(&parent, fs::Permissions::from_mode(mode)).expect("chmod parent");
        let refused = matches!(
            FilesHome::hold(&root),
            Err(FilesHomeError::Untrusted(Untrusted::AncestorWritable))
        );
        outcomes.push((mode, refused));
    }

    assert_eq!(
        outcomes,
        vec![(0o777, true), (0o775, true), (0o757, true)],
        "a writable non-sticky ancestor is refused as AncestorWritable"
    );
}

/// A sticky writable parent is trusted only when uid 0 owns it: one a non-root effective uid owns
/// is refused. The parent's owner comes from a stub on its fstat that reads it as the effective
/// uid, with a non-zero stand-in when the tests run as uid 0, so the refusal is exercised under
/// any uid.
#[test]
fn hold_refuses_a_root_under_a_sticky_writable_parent_the_effective_uid_owns() {
    let (_temp, base) = scratch();
    let parent = dir_with_mode(&base.join("sticky"), 0o755);
    let root = dir_with_mode(&parent.join("root"), 0o700);
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o1777)).expect("chmod 1777");
    assert_eq!(
        mode_of(&parent),
        Some(0o1777),
        "the parent is sticky and world-writable"
    );

    let held = FilesHome::hold_hooked(&root, at_parent(&root, || Action::EffectiveOwner));

    assert!(
        matches!(
            held,
            Err(FilesHomeError::Untrusted(Untrusted::AncestorWritable))
        ),
        "a sticky ancestor the effective uid owns is refused: {held:?}"
    );
}

/// A sticky world-writable ancestor owned by uid 0, such as `/tmp`, is accepted.
#[test]
fn hold_accepts_a_root_below_the_root_owned_sticky_tmp() {
    let tmp = fs::canonicalize("/tmp").expect("canonicalize /tmp");
    let metadata = fs::metadata(&tmp).expect("stat /tmp");
    assert_eq!(metadata.uid(), 0, "/tmp is owned by uid 0");
    assert_eq!(
        metadata.mode() & 0o1002,
        0o1002,
        "/tmp is sticky and other-writable"
    );
    let temp = tempfile::tempdir_in(&tmp).expect("a temp dir in /tmp");
    let base = fs::canonicalize(temp.path()).expect("canonicalize the temp dir");
    let root = dir_with_mode(&base.join("root"), 0o700);

    let held = FilesHome::hold(&root);

    assert!(
        held.is_ok(),
        "a private root below the root-owned sticky /tmp is held: {held:?}"
    );
}

// ---------------------------------------------------------------------------------------------
// The capture directory's availability.
// ---------------------------------------------------------------------------------------------

/// A capture directory on another device is not used: `unlink_if` answers CaptureUnavailable,
/// and reads and writes still work. The device comes from a stub on the capture's fstat.
#[test]
fn a_capture_directory_on_another_device_leaves_unlink_unavailable_and_io_working() {
    let (_temp, base) = scratch();
    let root = private_root(&base);

    let outcome =
        FilesHome::hold_hooked(&root, once_at(Point::HoldCapture, || Action::ForeignDevice))
            .and_then(|home| {
                let published = write_through(&home, "f.txt", NEW_BYTES)?;
                let admitted = home.open_read(&rel("f.txt"))?;
                let unlinked = home.unlink_if(&rel("f.txt"), published.identity);
                Ok((admitted.len(), unlinked))
            });

    assert!(
        matches!(outcome, Ok((len, Err(FilesHomeError::CaptureUnavailable))) if len == NEW_BYTES.len() as u64),
        "reads and writes work and unlink_if is CaptureUnavailable: {outcome:?}"
    );
    assert_eq!(
        bytes_at(&root.join("f.txt")).as_deref(),
        Some(NEW_BYTES),
        "nothing deleted"
    );
}

/// A capture path `hold` cannot use (a regular file, a symlink, or a directory with group or
/// other bits) leaves `unlink_if` CaptureUnavailable, and reads and writes still work.
#[test]
fn an_unusable_capture_path_leaves_unlink_unavailable_and_io_working() {
    let mut outcomes = Vec::new();
    for kind in ["file", "symlink", "open directory"] {
        let (_temp, base) = scratch();
        let root = private_root(&base);
        let capture = capture_dir(&root);
        match kind {
            "file" => fs::write(&capture, b"occupied").expect("occupy the capture path"),
            "symlink" => {
                let elsewhere = dir_with_mode(&base.join("elsewhere"), 0o700);
                std::os::unix::fs::symlink(&elsewhere, &capture).expect("symlink capture");
            }
            _ => {
                dir_with_mode(&capture, 0o755);
            }
        }
        fs::write(root.join("f.txt"), OLD_BYTES).expect("seed f.txt");
        let expected = identity_of(&root.join("f.txt"));

        let outcome = FilesHome::hold(&root).and_then(|home| {
            write_through(&home, "g.txt", NEW_BYTES)?;
            home.open_read(&rel("f.txt"))?;
            Ok(home.unlink_if(&rel("f.txt"), expected))
        });
        outcomes.push((
            kind,
            matches!(outcome, Ok(Err(FilesHomeError::CaptureUnavailable))),
            bytes_at(&root.join("f.txt")).as_deref() == Some(OLD_BYTES),
            bytes_at(&root.join("g.txt")).as_deref() == Some(NEW_BYTES),
        ));
    }

    assert_eq!(
        outcomes,
        vec![
            ("file", true, true, true),
            ("symlink", true, true, true),
            ("open directory", true, true, true),
        ],
        "each unusable capture path: CaptureUnavailable, f.txt kept, g.txt written"
    );
}

// ---------------------------------------------------------------------------------------------
// Root and ancestor anchors.
// ---------------------------------------------------------------------------------------------

/// A root swapped for a new directory after `hold` refuses reads and writes, and nothing is
/// written in either directory.
#[test]
fn a_root_swapped_after_hold_refuses_reads_and_writes() {
    let (_temp, base) = scratch();
    let root = private_root(&base);
    fs::write(root.join("a.txt"), OLD_BYTES).expect("seed a.txt");
    let held = FilesHome::hold(&root);
    let moved = root.with_file_name("root.old");
    fs::rename(&root, &moved).expect("move the root away");
    dir_with_mode(&root, 0o700);
    fs::write(root.join("a.txt"), NEW_BYTES).expect("seed the impostor");

    let outcome = held.map(|home| {
        let read = home.open_read(&rel("a.txt")).map(|_| ());
        let wrote = write_through(&home, "b.txt", NEW_BYTES).map(|_| ());
        (read, wrote)
    });

    assert!(
        matches!(
            outcome,
            Ok((
                Err(FilesHomeError::IdentityChanged),
                Err(FilesHomeError::IdentityChanged)
            ))
        ),
        "a swapped root refuses the read and the write: {outcome:?}"
    );
    assert_eq!(
        names(&root),
        vec!["a.txt"],
        "nothing written in the impostor root"
    );
    assert_eq!(
        names(&moved),
        vec!["a.txt"],
        "nothing written in the moved root"
    );
}

/// An ancestor swapped after `hold` refuses writes, and nothing is written.
#[test]
fn an_ancestor_swapped_after_hold_refuses_writes() {
    let (_temp, base) = scratch();
    let ancestor = dir_with_mode(&base.join("bind"), 0o755);
    let root = dir_with_mode(&ancestor.join("root"), 0o700);
    let held = FilesHome::hold(&root);
    let moved = base.join("bind.old");
    fs::rename(&ancestor, &moved).expect("move the ancestor away");
    dir_with_mode(&ancestor, 0o755);
    dir_with_mode(&root, 0o700);

    let outcome = held.map(|home| write_through(&home, "notes.md", NEW_BYTES).map(|_| ()));

    assert!(
        matches!(outcome, Ok(Err(FilesHomeError::IdentityChanged))),
        "a swapped ancestor refuses the write: {outcome:?}"
    );
    assert!(names(&root).is_empty(), "nothing written in the new root");
    assert!(
        names(&moved.join("root")).is_empty(),
        "nothing written in the held root"
    );
}

/// An ancestor swapped between the temp fsync and the rename refuses publication: staging is
/// removed and the predecessor keeps its bytes.
#[test]
fn an_ancestor_swapped_before_publication_refuses_it_and_removes_staging() {
    let (_temp, base) = scratch();
    let ancestor = dir_with_mode(&base.join("bind"), 0o755);
    let root = dir_with_mode(&ancestor.join("root"), 0o700);
    fs::write(root.join("f.txt"), OLD_BYTES).expect("seed the predecessor");
    let moved = base.join("bind.old");
    let (swap_from, swap_to, swap_root) = (ancestor.clone(), moved.clone(), root.clone());
    let hook = once_at(Point::BeforeRevalidate, move || {
        fs::rename(&swap_from, &swap_to).expect("move the ancestor away");
        dir_with_mode(&swap_from, 0o755);
        dir_with_mode(&swap_root, 0o700);
        Action::Proceed
    });

    let outcome = FilesHome::hold_hooked(&root, hook)
        .map(|home| write_through(&home, "f.txt", NEW_BYTES).map(|_| ()));

    assert!(
        matches!(outcome, Ok(Err(FilesHomeError::IdentityChanged))),
        "publication after an ancestor swap is refused: {outcome:?}"
    );
    let held_root = moved.join("root");
    assert_eq!(names(&held_root), vec!["f.txt"], "staging is removed");
    assert_eq!(
        bytes_at(&held_root.join("f.txt")).as_deref(),
        Some(OLD_BYTES),
        "predecessor kept"
    );
    assert!(names(&root).is_empty(), "nothing lands in the new root");
}

/// A parent moved within the root between revalidation and rename: the file is published into
/// the moved directory and the write reports Moved.
#[test]
fn a_parent_moved_within_the_root_after_revalidation_reports_moved() {
    let (_temp, base) = scratch();
    let root = private_root(&base);
    dir_with_mode(&root.join("a"), 0o700);
    let (from, to) = (root.join("a"), root.join("b"));
    let hook = once_at(Point::AfterRevalidate, move || {
        fs::rename(&from, &to).expect("move the parent within the root");
        Action::Proceed
    });

    let outcome = FilesHome::hold_hooked(&root, hook)
        .map(|home| write_through(&home, "a/f.txt", NEW_BYTES).map(|_| ()));

    assert!(
        matches!(
            outcome,
            Ok(Err(FilesHomeError::Moved {
                durability: Durability::Complete
            }))
        ),
        "a parent moved after revalidation reports Moved: {outcome:?}"
    );
    assert_eq!(
        bytes_at(&root.join("b/f.txt")).as_deref(),
        Some(NEW_BYTES),
        "file is kept"
    );
    assert_eq!(
        names(&root.join("b")),
        vec!["f.txt"],
        "no staging left at the moved location"
    );
}

/// The published name replaced after the rename: the write reports Replaced.
#[test]
fn a_name_replaced_after_the_rename_reports_replaced() {
    let (_temp, base) = scratch();
    let root = private_root(&base);
    let target = root.join("f.txt");
    let hook = once_at(Point::AfterRename, move || {
        swap_in(&target, OLD_BYTES);
        Action::Proceed
    });

    let outcome = FilesHome::hold_hooked(&root, hook)
        .map(|home| write_through(&home, "f.txt", NEW_BYTES).map(|_| ()));

    assert!(
        matches!(outcome, Ok(Err(FilesHomeError::Replaced))),
        "a name replaced after the rename reports Replaced: {outcome:?}"
    );
}

#[test]
fn publication_interrupted_at_rename_has_a_durable_identity_receipt() -> Result<(), FilesHomeError>
{
    let (_temp, base) = scratch();
    let root = private_root(&base);
    let raw = rel("output.raw");
    let receipt = rel("output.identity");
    let writer = FilesHome::hold(&root)?;
    let interrupted = FilesHome::hold_hooked(
        &root,
        once_at(Point::AfterRename, || {
            std::panic::resume_unwind(Box::new(()))
        }),
    )?;
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        interrupted.write_stream_before_publish(
            &raw,
            NEW_BYTES,
            LIMIT,
            &Cancel::new(),
            |identity| {
                let record = format!("{}:{}", identity.dev, identity.ino);
                let published =
                    writer.write_stream(&receipt, record.as_bytes(), LIMIT, &Cancel::new())?;
                assert_eq!(published.durability, Durability::Complete);
                Ok(())
            },
        )
    }));
    assert!(result.is_err(), "fixture must stop after the raw rename");

    let recovered = FilesHome::hold(&root)?;
    let raw_file = recovered.open_read(&raw)?;
    let recorded = recovered.open_read(&receipt);
    assert!(
        recorded.is_ok(),
        "renamed raw file must already have its receipt: {recorded:?}"
    );
    let mut text = String::new();
    recorded?.get().read_to_string(&mut text)?;
    let identity = raw_file.identity();
    assert_eq!(text, format!("{}:{}", identity.dev, identity.ino));
    assert_eq!(recovered.unlink_if(&raw, identity)?, Unlinked::Removed);
    Ok(())
}

#[test]
fn prepublication_callback_error_preserves_old_file_and_cleans_stage() -> Result<(), FilesHomeError>
{
    let (_temp, base) = scratch();
    let root = private_root(&base);
    let raw = rel("output.raw");
    let home = FilesHome::hold(&root)?;
    home.write_stream(&raw, OLD_BYTES, LIMIT, &Cancel::new())?;

    let rejected = home.write_stream_before_publish(&raw, NEW_BYTES, LIMIT, &Cancel::new(), |id| {
        assert_eq!(
            bytes_at(&root.join(raw.as_str())).as_deref(),
            Some(OLD_BYTES)
        );
        let staged = names(&root)
            .into_iter()
            .map(|name| root.join(name))
            .find(|path| identity_of(path) == id)
            .expect("staged file must exist when the callback runs");
        assert_eq!(bytes_at(&staged).as_deref(), Some(NEW_BYTES));
        Err(io::Error::new(io::ErrorKind::PermissionDenied, "receipt refused").into())
    });
    assert!(
        matches!(rejected, Err(FilesHomeError::Io(ref error))
            if error.kind() == io::ErrorKind::PermissionDenied && error.to_string() == "receipt refused"),
        "callback error must propagate: {rejected:?}"
    );
    assert_eq!(
        bytes_at(&root.join(raw.as_str())).as_deref(),
        Some(OLD_BYTES)
    );
    assert_eq!(names(&root), [raw.as_str()]);
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Symlinks, special files and hard links.
// ---------------------------------------------------------------------------------------------

/// A leaf symlink to a file outside the root is refused for reads and never followed.
#[test]
fn a_leaf_symlink_is_refused_for_reads_and_never_followed() {
    let (_temp, base) = scratch();
    let root = private_root(&base);
    let secret = base.join("secret.txt");
    fs::write(&secret, OLD_BYTES).expect("an outside file");
    std::os::unix::fs::symlink(&secret, root.join("link")).expect("a leaf symlink");

    let outcome = FilesHome::hold(&root).map(|home| home.open_read(&rel("link")).map(|_| ()));

    assert!(
        matches!(outcome, Ok(Err(FilesHomeError::Symlink))),
        "a leaf symlink is refused: {outcome:?}"
    );
}

/// A directory component that is a symlink is refused for reads, writes and `ensure_dir`, and
/// nothing is written through it.
#[test]
fn a_symlinked_directory_component_is_refused_for_reads_writes_and_ensure_dir() {
    let (_temp, base) = scratch();
    let root = private_root(&base);
    let outside = dir_with_mode(&base.join("outside"), 0o700);
    fs::write(outside.join("x.txt"), OLD_BYTES).expect("an outside file");
    std::os::unix::fs::symlink(&outside, root.join("sub")).expect("a directory symlink");

    let outcome = FilesHome::hold(&root).map(|home| {
        let read = home.open_read(&rel("sub/x.txt")).map(|_| ());
        let wrote = write_through(&home, "sub/new.txt", NEW_BYTES).map(|_| ());
        let made = home.ensure_dir(&rel("sub/deeper"));
        (read, wrote, made)
    });

    assert!(
        matches!(
            outcome,
            Ok((
                Err(FilesHomeError::Symlink),
                Err(FilesHomeError::Symlink),
                Err(FilesHomeError::Symlink)
            ))
        ),
        "every operation through a symlinked component is refused: {outcome:?}"
    );
    assert_eq!(
        names(&outside),
        vec!["x.txt"],
        "nothing written through the symlink"
    );
}

/// `ensure_dir` with `plant` run on the first missing component after its open found no entry
/// and before its `mkdirat`, as a concurrent caller would.
fn ensure_dir_raced(
    root: &Path,
    raw: &str,
    plant: impl FnOnce() + Send + 'static,
) -> Result<(), FilesHomeError> {
    let mut plant = Some(plant);
    let hook = once_at(Point::BeforeCreate, move || {
        if let Some(plant) = plant.take() {
            plant();
        }
        Action::Proceed
    });
    FilesHome::hold_hooked(root, hook).and_then(|home| home.ensure_dir(&rel(raw)))
}

/// A directory another caller creates between `ensure_dir`'s failed open and its `mkdirat` is
/// opened and the walk continues below it, while a symlink or a regular file planted in that
/// window is still refused by the reopen and nothing is created through the symlink.
#[test]
fn ensure_dir_opens_a_directory_a_concurrent_caller_created_and_refuses_a_planted_link_or_file() {
    let (_temp, base) = scratch();
    let root = private_root(&base);
    let outside = dir_with_mode(&base.join("outside"), 0o700);

    let raced_dir = root.join("raced");
    let made = ensure_dir_raced(&root, "raced/deeper", move || {
        fs::create_dir(&raced_dir)
            .unwrap_or_else(|error| panic!("plant {}: {error}", raced_dir.display()));
    });
    let link = root.join("linked");
    let link_target = outside.clone();
    let linked = ensure_dir_raced(&root, "linked/deeper", move || {
        let _ = std::os::unix::fs::symlink(&link_target, &link);
    });
    let file = root.join("filed");
    let filed = ensure_dir_raced(&root, "filed/deeper", move || {
        let _ = fs::write(&file, OLD_BYTES);
    });
    let outcomes = (made, linked, filed);

    assert!(
        matches!(
            &outcomes,
            (
                Ok(()),
                Err(FilesHomeError::Symlink),
                Err(FilesHomeError::Io(error))
            ) if error.raw_os_error() == Some(libc::ENOTDIR)
        ),
        "the raced directory is opened, the planted symlink is refused and the planted file \
         is refused as not a directory: {outcomes:?}"
    );
    assert_eq!(
        mode_of(&root.join("raced/deeper")),
        Some(0o700),
        "the walk continued below the raced directory"
    );
    assert!(
        names(&outside).is_empty(),
        "nothing is created through the planted symlink"
    );
    assert_eq!(
        bytes_at(&root.join("filed")),
        Some(OLD_BYTES.to_vec()),
        "the planted file is left as it was"
    );
}

/// A FIFO, a socket and a directory are refused as not regular, and the FIFO open never blocks.
#[test]
fn a_fifo_socket_or_directory_is_refused_without_blocking() {
    let (_temp, base) = scratch();
    let root = private_root(&base);
    mkfifo(&root.join("fifo"));
    let _listener =
        std::os::unix::net::UnixListener::bind(root.join("sock")).expect("bind a socket");
    dir_with_mode(&root.join("dir"), 0o700);
    let (sender, receiver) = mpsc::channel();
    let held_root = root.clone();
    std::thread::spawn(move || {
        let outcome = FilesHome::hold(&held_root).map(|home| {
            ["fifo", "sock", "dir"]
                .map(|name| matches!(home.open_read(&rel(name)), Err(FilesHomeError::NotRegular)))
        });
        let _ = sender.send(outcome.map_err(|error| error.to_string()));
    });

    let outcome = receiver.recv_timeout(Duration::from_secs(10));

    assert_eq!(
        outcome,
        Ok(Ok([true, true, true])),
        "the FIFO, socket and directory are refused NotRegular, promptly"
    );
}

/// A file with a second hard link is refused under either name.
#[test]
fn a_hard_linked_file_is_refused_under_either_name() {
    let (_temp, base) = scratch();
    let root = private_root(&base);
    fs::write(root.join("f.txt"), OLD_BYTES).expect("a file");
    fs::hard_link(root.join("f.txt"), root.join("g.txt")).expect("a hard link");

    let outcome = FilesHome::hold(&root).map(|home| {
        ["f.txt", "g.txt"]
            .map(|name| matches!(home.open_read(&rel(name)), Err(FilesHomeError::HardLinked)))
    });

    assert!(
        matches!(outcome, Ok([true, true])),
        "both names of a hard-linked file are refused HardLinked: {outcome:?}"
    );
}

// ---------------------------------------------------------------------------------------------
// Reads.
// ---------------------------------------------------------------------------------------------

/// `read_range` copies exactly the requested bytes, and a range outside the admitted object is
/// refused with nothing written.
#[test]
fn read_range_copies_exact_bytes_and_refuses_a_range_outside_the_file() {
    let (_temp, base) = scratch();
    let root = private_root(&base);
    let content = pattern(70_000);
    fs::write(root.join("blob.bin"), &content).expect("seed the blob");
    let ranges = [0..70_000u64, 0..0, 10..20, 65_530..70_000];

    let outcome = FilesHome::hold(&root).and_then(|home| {
        let admitted = home.open_read(&rel("blob.bin"))?;
        let mut copies = Vec::new();
        for range in ranges.clone() {
            let mut out = Vec::new();
            let count = home.read_range(&admitted, range, &mut out)?;
            copies.push((count, out));
        }
        let mut beyond = Vec::new();
        let past_end = home.read_range(&admitted, 69_990..70_001, &mut beyond);
        let backwards = Range { start: 20, end: 10 };
        let reversed = home.read_range(&admitted, backwards, &mut beyond);
        Ok((
            admitted.len(),
            copies,
            past_end.map_err(|e| e.to_string()),
            reversed.is_err(),
            beyond,
        ))
    });

    let expected: Vec<(u64, Vec<u8>)> = ranges
        .iter()
        .map(|range| {
            let slice = content[range.start as usize..range.end as usize].to_vec();
            (slice.len() as u64, slice)
        })
        .collect();
    assert!(
        matches!(&outcome, Ok((70_000, copies, Err(past), true, beyond))
            if *copies == expected
                && *past == FilesHomeError::Range.to_string()
                && beyond.is_empty()),
        "exact ranges copy exactly and out-of-file ranges are refused: {:?}",
        outcome
            .as_ref()
            .map(|(len, copies, past, reversed, beyond)| {
                (
                    len,
                    copies.iter().map(|(count, _)| *count).collect::<Vec<_>>(),
                    past,
                    reversed,
                    beyond.len(),
                )
            })
    );
}

// ---------------------------------------------------------------------------------------------
// Streamed writes.
// ---------------------------------------------------------------------------------------------

/// `ensure_dir` creates each missing directory 0700, and `write_stream` publishes a 0600 file
/// with every byte, replaces a predecessor, and leaves no staging behind.
#[test]
fn write_stream_publishes_a_0600_file_with_every_byte_and_leaves_no_staging() {
    let (_temp, base) = scratch();
    let root = private_root(&base);
    let content = pattern(3 * 1024 * 1024 + 1);

    let outcome = FilesHome::hold(&root).and_then(|home| {
        home.ensure_dir(&rel("notes/2026"))?;
        let first = write_through(&home, "notes/2026/x.md", OLD_BYTES)?;
        let second =
            home.write_stream(&rel("notes/2026/x.md"), &content[..], LIMIT, &Cancel::new())?;
        Ok((first, second))
    });

    let target = root.join("notes/2026/x.md");
    assert!(
        matches!(&outcome, Ok((_, second))
            if second.durability == Durability::Complete && second.identity == identity_of(&target)),
        "the write publishes durably and returns the target's identity: {outcome:?}"
    );
    assert_eq!(
        mode_of(&root.join("notes")),
        Some(0o700),
        "notes is created 0700"
    );
    assert_eq!(
        mode_of(&root.join("notes/2026")),
        Some(0o700),
        "notes/2026 is created 0700"
    );
    assert_eq!(mode_of(&target), Some(0o600), "the published file is 0600");
    assert!(
        bytes_at(&target) == Some(content),
        "every streamed byte is published"
    );
    assert_eq!(
        names(&root.join("notes/2026")),
        vec!["x.md"],
        "no staging is left behind"
    );
}

/// A write cancelled mid-stream leaves no partial file and keeps the predecessor's bytes.
#[test]
fn a_cancelled_write_leaves_no_partial_file_and_keeps_the_predecessor() {
    let (_temp, base) = scratch();
    let root = private_root(&base);
    fs::write(root.join("kept.txt"), OLD_BYTES).expect("seed the predecessor");
    let content = pattern(256 * 1024);

    let outcome = FilesHome::hold(&root).map(|home| {
        ["kept.txt", "fresh.txt"].map(|name| {
            let cancel = Cancel::new();
            let source = CancellingSource {
                bytes: &content,
                chunk: 4096,
                cancel: &cancel,
            };
            matches!(
                home.write_stream(&rel(name), source, LIMIT, &cancel),
                Err(FilesHomeError::Cancelled)
            )
        })
    });

    assert!(
        matches!(outcome, Ok([true, true])),
        "both writes report Cancelled: {outcome:?}"
    );
    assert_eq!(
        bytes_at(&root.join("kept.txt")).as_deref(),
        Some(OLD_BYTES),
        "predecessor kept"
    );
    assert_eq!(
        names(&root),
        vec!["kept.txt"],
        "no partial file or staging is left"
    );
}

/// A write past its limit, or from a failing source, is refused, keeps the predecessor and
/// leaves no staging.
#[test]
fn a_write_over_its_limit_or_from_a_failing_source_leaves_no_staging() {
    let (_temp, base) = scratch();
    let root = private_root(&base);
    fs::write(root.join("kept.txt"), OLD_BYTES).expect("seed the predecessor");
    let content = pattern(4096);

    let outcome = FilesHome::hold(&root).map(|home| {
        let over = home.write_stream(&rel("kept.txt"), &content[..], 4095, &Cancel::new());
        let failed = home.write_stream(
            &rel("kept.txt"),
            FailingSource { sent: false },
            LIMIT,
            &Cancel::new(),
        );
        (
            matches!(over, Err(FilesHomeError::LimitExceeded)),
            matches!(failed, Err(FilesHomeError::Io(_))),
        )
    });

    assert!(
        matches!(outcome, Ok((true, true))),
        "the oversized write is LimitExceeded and the failing source is Io: {outcome:?}"
    );
    assert_eq!(
        bytes_at(&root.join("kept.txt")).as_deref(),
        Some(OLD_BYTES),
        "predecessor kept"
    );
    assert_eq!(names(&root), vec!["kept.txt"], "no staging is left");
}

/// A directory fsync that fails after the rename returns Uncertain, with the new bytes in place.
#[test]
fn a_directory_fsync_failure_after_rename_returns_uncertain() {
    let (_temp, base) = scratch();
    let root = private_root(&base);
    fs::write(root.join("f.txt"), OLD_BYTES).expect("seed the predecessor");

    let outcome = FilesHome::hold_hooked(&root, once_at(Point::DirectorySync, eio))
        .and_then(|home| write_through(&home, "f.txt", NEW_BYTES));

    assert!(
        matches!(&outcome, Ok(published) if published.durability == Durability::Uncertain),
        "a post-rename directory fsync failure is Uncertain: {outcome:?}"
    );
    assert_eq!(
        bytes_at(&root.join("f.txt")).as_deref(),
        Some(NEW_BYTES),
        "the new bytes are in place"
    );
    assert_eq!(names(&root), vec!["f.txt"], "no staging is left");
}

/// An Io refusal means nothing was published, so a failed `fstat` of the written file must come
/// before the rename.
#[test]
fn a_failed_stat_of_the_written_file_publishes_nothing() {
    let (_temp, base) = scratch();
    let root = private_root(&base);
    fs::write(root.join("f.txt"), OLD_BYTES).expect("seed the predecessor");

    let outcome = FilesHome::hold_hooked(&root, once_at(Point::WrittenStat, eio))
        .and_then(|home| write_through(&home, "f.txt", NEW_BYTES));

    assert!(
        matches!(outcome, Err(FilesHomeError::Io(_))),
        "the failed fstat is reported: {outcome:?}"
    );
    assert_eq!(
        bytes_at(&root.join("f.txt")).as_deref(),
        Some(OLD_BYTES),
        "predecessor kept"
    );
    assert_eq!(names(&root), vec!["f.txt"], "no staging is left");
}

// ---------------------------------------------------------------------------------------------
// Conditional unlink through the capture namespace.
// ---------------------------------------------------------------------------------------------

/// `unlink_if` removes the expected object and leaves the capture directory empty; a missing
/// name is Missing.
#[test]
fn unlink_if_removes_the_expected_object_and_reports_a_missing_name() {
    let (_temp, base) = scratch();
    let root = private_root(&base);

    let outcome = FilesHome::hold(&root).and_then(|home| {
        let published = write_through(&home, "f.txt", NEW_BYTES)?;
        let removed = home.unlink_if(&rel("f.txt"), published.identity)?;
        let missing = home.unlink_if(&rel("f.txt"), published.identity)?;
        Ok((removed, missing))
    });

    assert!(
        matches!(outcome, Ok((Unlinked::Removed, Unlinked::Missing))),
        "the expected object is Removed, then the name is Missing: {outcome:?}"
    );
    assert!(names(&root).is_empty(), "f.txt is gone");
    assert!(
        names(&capture_dir(&root)).is_empty(),
        "nothing is left in the capture directory"
    );
}

/// A replacement that took the name before the capture is restored there and reported Changed.
#[test]
fn a_replacement_captured_before_the_check_is_restored_and_reported_changed() {
    let (_temp, base) = scratch();
    let root = private_root(&base);
    let target = root.join("f.txt");
    fs::write(&target, OLD_BYTES).expect("seed f.txt");
    let expected = identity_of(&target);
    let swapped = target.clone();
    let hook = once_at(Point::BeforeCapture, move || {
        swap_in(&swapped, NEW_BYTES);
        Action::Proceed
    });

    let outcome = FilesHome::hold_hooked(&root, hook)
        .and_then(|home| home.unlink_if(&rel("f.txt"), expected));

    assert!(
        matches!(outcome, Ok(Unlinked::Changed)),
        "a captured replacement is Changed: {outcome:?}"
    );
    assert_eq!(
        bytes_at(&target).as_deref(),
        Some(NEW_BYTES),
        "the replacement is restored"
    );
    assert!(
        names(&capture_dir(&root)).is_empty(),
        "nothing is left in the capture directory"
    );
}

/// A failed `fstatat` or `unlinkat` after the capture restores the entry and reports
/// AfterCapture; nothing is deleted.
#[test]
fn a_failed_stat_or_unlink_after_capture_restores_the_entry() {
    let mut outcomes = Vec::new();
    for (point, step) in [
        (Point::CaptureStat, CaptureStep::Stat),
        (Point::CaptureUnlink, CaptureStep::Unlink),
    ] {
        let (_temp, base) = scratch();
        let root = private_root(&base);
        let target = root.join("f.txt");
        fs::write(&target, OLD_BYTES).expect("seed f.txt");
        let expected = identity_of(&target);

        let outcome = FilesHome::hold_hooked(&root, once_at(point, eio))
            .and_then(|home| home.unlink_if(&rel("f.txt"), expected));

        outcomes.push((
            step,
            matches!(
                outcome,
                Err(FilesHomeError::AfterCapture { step: failed, parked: None, restored: true }) if failed == step
            ),
            bytes_at(&target).as_deref() == Some(OLD_BYTES),
            names(&capture_dir(&root)).is_empty(),
        ));
    }

    assert_eq!(
        outcomes,
        vec![
            (CaptureStep::Stat, true, true, true),
            (CaptureStep::Unlink, true, true, true)
        ],
        "each failure is AfterCapture with the entry restored and the capture directory empty"
    );
}

/// A failed unlink whose restore also fails leaves the entry parked outside the root, reports
/// it, and the next `hold` lists it.
#[test]
fn a_failed_restore_leaves_the_entry_parked_and_the_next_hold_lists_it() {
    let (_temp, base) = scratch();
    let root = private_root(&base);
    let target = root.join("f.txt");
    fs::write(&target, OLD_BYTES).expect("seed f.txt");
    let expected = identity_of(&target);
    let hook = at_points(vec![
        (Point::CaptureUnlink, Box::new(eio)),
        (Point::CaptureRestore, Box::new(eio)),
    ]);

    let outcome = FilesHome::hold_hooked(&root, hook)
        .and_then(|home| home.unlink_if(&rel("f.txt"), expected))
        .map(|_| ());
    let later = FilesHome::hold(&root).map(|home| home.parked().to_vec());

    assert!(
        matches!(
            &outcome,
            Err(FilesHomeError::AfterCapture {
                step: CaptureStep::Unlink,
                parked: Some(_),
                restored: false,
            })
        ),
        "a failed restore reports the parked entry: {outcome:?}"
    );
    let Err(FilesHomeError::AfterCapture {
        parked: Some(parked),
        ..
    }) = &outcome
    else {
        unreachable!("asserted above");
    };
    let parked_path = capture_dir(&root).join(parked.as_str());
    assert_eq!(
        bytes_at(&parked_path).as_deref(),
        Some(OLD_BYTES),
        "the entry is parked intact"
    );
    assert!(
        !parked_path.starts_with(&root),
        "the parked entry lies outside the root"
    );
    assert!(
        matches!(&later, Ok(listed) if listed == std::slice::from_ref(parked)),
        "{later:?}"
    );
}

/// A restore that finds the name taken by a third object parks the capture and reports
/// Conflict; the third object keeps the name and no object is deleted.
#[test]
fn a_restore_that_finds_the_name_taken_reports_conflict_with_the_entry_parked() {
    let (_temp, base) = scratch();
    let root = private_root(&base);
    let target = root.join("f.txt");
    fs::write(&target, OLD_BYTES).expect("seed f.txt");
    let expected = identity_of(&target);
    let (before, after) = (target.clone(), target.clone());
    let hook = at_points(vec![
        (
            Point::BeforeCapture,
            Box::new(move || {
                swap_in(&before, NEW_BYTES);
                Action::Proceed
            }),
        ),
        (
            Point::AfterCapture,
            Box::new(move || {
                fs::write(&after, b"third writer\n").expect("take the name");
                Action::Proceed
            }),
        ),
    ]);

    let outcome = FilesHome::hold_hooked(&root, hook)
        .and_then(|home| home.unlink_if(&rel("f.txt"), expected));
    let later = FilesHome::hold(&root).map(|home| home.parked().to_vec());

    assert!(
        matches!(&outcome, Ok(Unlinked::Conflict { .. })),
        "a taken name is a Conflict: {outcome:?}"
    );
    let Ok(Unlinked::Conflict { parked }) = &outcome else {
        unreachable!("asserted above");
    };
    let parked_path = capture_dir(&root).join(parked.as_str());
    assert_eq!(
        bytes_at(&parked_path).as_deref(),
        Some(NEW_BYTES),
        "the capture is parked"
    );
    assert_eq!(
        bytes_at(&target).as_deref(),
        Some(&b"third writer\n"[..]),
        "the third keeps it"
    );
    assert!(
        !parked_path.starts_with(&root),
        "the parked entry lies outside the root"
    );
    assert!(
        matches!(&later, Ok(listed) if listed == std::slice::from_ref(parked)),
        "{later:?}"
    );
}

/// An op that dies between the capture and the check (a hook panic, standing in for a crash,
/// with nothing restoring on unwind) leaves the entry parked, and the next `hold` lists it.
#[test]
fn an_unlink_interrupted_after_capture_is_listed_parked_by_the_next_hold() {
    let (_temp, base) = scratch();
    let root = private_root(&base);
    let target = root.join("f.txt");
    fs::write(&target, OLD_BYTES).expect("seed f.txt");
    let expected = identity_of(&target);
    let hook = once_at(Point::AfterCapture, || {
        panic!("the op dies after the capture")
    });

    let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        FilesHome::hold_hooked(&root, hook).and_then(|home| home.unlink_if(&rel("f.txt"), expected))
    }));
    let later = FilesHome::hold(&root).map(|home| home.parked().to_vec());

    assert!(crashed.is_err(), "the op died after the capture");
    assert!(
        matches!(&later, Ok(listed) if listed.len() == 1),
        "the next hold lists exactly one parked entry: {later:?}"
    );
    let parked = later
        .as_ref()
        .map(|listed| listed[0].clone())
        .expect("asserted above");
    let parked_path = capture_dir(&root).join(parked.as_str());
    assert_eq!(
        bytes_at(&parked_path).as_deref(),
        Some(OLD_BYTES),
        "the entry is never lost"
    );
    assert!(
        !parked_path.starts_with(&root),
        "the parked entry lies outside the root"
    );
}

// ---------------------------------------------------------------------------------------------
// Descriptor hygiene and RelPath.
// ---------------------------------------------------------------------------------------------

/// Refused operations close every descriptor they opened: repeated refusals at a deep symlinked
/// component, a FIFO and a hard link leave the process's descriptor count unchanged. The count
/// is taken in a child process that runs only this test.
#[test]
fn refused_operations_close_every_descriptor() {
    if !in_isolated_process("refused_operations_close_every_descriptor") {
        return;
    }
    let (_temp, base) = scratch();
    let root = private_root(&base);
    let deep = dir_with_mode(&root.join("a/b/c"), 0o700);
    let outside = dir_with_mode(&base.join("outside"), 0o700);
    std::os::unix::fs::symlink(&outside, deep.join("link")).expect("a deep symlink");
    mkfifo(&root.join("fifo"));
    fs::write(root.join("f.txt"), OLD_BYTES).expect("a file");
    fs::hard_link(root.join("f.txt"), root.join("g.txt")).expect("a hard link");

    let outcome = FilesHome::hold(&root).map(|home| {
        let before = open_descriptors();
        let mut refusals = Vec::new();
        for _ in 0..32 {
            refusals.push(matches!(
                home.open_read(&rel("a/b/c/link/x")),
                Err(FilesHomeError::Symlink)
            ));
            refusals.push(matches!(
                write_through(&home, "a/b/c/link/y", NEW_BYTES),
                Err(FilesHomeError::Symlink)
            ));
            refusals.push(matches!(
                home.ensure_dir(&rel("a/b/c/link/z")),
                Err(FilesHomeError::Symlink)
            ));
            refusals.push(matches!(
                home.open_read(&rel("fifo")),
                Err(FilesHomeError::NotRegular)
            ));
            refusals.push(matches!(
                home.open_read(&rel("f.txt")),
                Err(FilesHomeError::HardLinked)
            ));
        }
        (
            refusals.iter().all(|refused| *refused),
            before,
            open_descriptors(),
        )
    });

    assert!(
        matches!(outcome, Ok((true, before, after)) if before == after),
        "every refusal is the expected one and no descriptor leaks: {outcome:?}"
    );
    assert!(
        names(&outside).is_empty(),
        "nothing written through the symlink"
    );
}

/// `RelPath` refuses absolute, empty, `.`, `..` and NUL paths and empty components, and accepts
/// plain relative paths including dotted names.
#[test]
fn rel_path_refuses_absolute_empty_dot_dotdot_nul_and_empty_components() {
    let refused = [
        "",
        "/",
        "/etc/passwd",
        ".",
        "..",
        "a/..",
        "../a",
        "a/../b",
        "a/./b",
        "./a",
        "a//b",
        "a/",
        "a\0b",
    ];
    let accepted = ["a", "a/b.txt", ".hidden", "a..b/c...d", "notes/2026/x.md"];

    let refusals: Vec<(&str, bool)> = refused
        .iter()
        .map(|raw| {
            (
                *raw,
                matches!(RelPath::new(raw), Err(FilesHomeError::InvalidPath)),
            )
        })
        .collect();
    let acceptances: Vec<(&str, bool)> = accepted
        .iter()
        .map(|raw| {
            (
                *raw,
                RelPath::new(raw).is_ok_and(|path| path.as_str() == *raw),
            )
        })
        .collect();

    assert_eq!(
        refusals,
        refused.iter().map(|raw| (*raw, true)).collect::<Vec<_>>(),
        "each non-descendant path is refused InvalidPath"
    );
    assert_eq!(
        acceptances,
        accepted.iter().map(|raw| (*raw, true)).collect::<Vec<_>>(),
        "each plain relative path is accepted unchanged"
    );
}

// ---------------------------------------------------------------------------------------------
// Read-only hold.
// ---------------------------------------------------------------------------------------------

/// A read-only hold of a trusted root creates nothing beside it: no capture directory appears.
#[test]
fn read_only_hold_creates_no_capture_directory() {
    let (_temp, base) = scratch();
    let root = private_root(&base);
    let before = names(&base.join("parent"));

    let held = ReadOnlyFilesHome::hold(&root);

    assert!(
        held.is_ok(),
        "a 0700 root under a 0755 parent is held read-only: {held:?}"
    );
    assert_eq!(
        names(&base.join("parent")),
        before,
        "the read-only hold leaves the root's parent unchanged"
    );
}

/// A read-only hold reads an admitted regular file below the root.
#[test]
fn read_only_hold_reads_an_admitted_regular_file() {
    let (_temp, base) = scratch();
    let root = private_root(&base);
    dir_with_mode(&root.join("sub"), 0o700);
    fs::write(root.join("sub").join("f.txt"), OLD_BYTES).expect("a file");

    let outcome = ReadOnlyFilesHome::hold(&root).and_then(|home| {
        let file = home.open_read(&rel("sub/f.txt"))?;
        let mut out = Vec::new();
        home.read_range(&file, 0..file.len(), &mut out)?;
        Ok(out)
    });

    assert_eq!(
        outcome.map_err(|error| error.to_string()),
        Ok(OLD_BYTES.to_vec()),
        "the admitted file's bytes are read whole"
    );
}

/// A read-only hold keeps the root and ancestor writer boundary: an open root, a symlinked root
/// and a root under a writable non-sticky parent are refused as `hold` refuses them.
#[test]
fn read_only_hold_keeps_the_root_and_ancestor_boundary() {
    let (_temp, base) = scratch();
    let open = dir_with_mode(&base.join("open"), 0o755);
    let target = private_root(&base);
    let link = base.join("parent").join("link");
    std::os::unix::fs::symlink(&target, &link).expect("symlink the root");
    let writable = dir_with_mode(&base.join("writable"), 0o755);
    let under = dir_with_mode(&writable.join("root"), 0o700);
    fs::set_permissions(&writable, fs::Permissions::from_mode(0o777)).expect("chmod parent");

    let outcomes = [&open, &link, &under].map(|path| {
        ReadOnlyFilesHome::hold(path)
            .map(|_| ())
            .map_err(|error| error.to_string())
    });

    assert_eq!(
        outcomes,
        [
            Err(FilesHomeError::Untrusted(Untrusted::RootMode).to_string()),
            Err(FilesHomeError::Untrusted(Untrusted::NotDirectory).to_string()),
            Err(FilesHomeError::Untrusted(Untrusted::AncestorWritable).to_string()),
        ],
        "open root: RootMode; symlinked root: NotDirectory; writable parent: AncestorWritable"
    );
}

/// A readable hold admits a root that group and other may read and search, and reads below it.
/// It keeps every other boundary: a root group or other may write, a symlinked root and a root
/// under a writable non-sticky parent are refused as `hold` refuses them.
#[test]
fn readable_hold_admits_an_open_root_and_keeps_the_writer_boundary() {
    let (_temp, base) = scratch();
    let open = dir_with_mode(&base.join("open"), 0o755);
    fs::write(open.join("f.txt"), OLD_BYTES).expect("a file");
    let group = dir_with_mode(&base.join("group"), 0o775);
    let other = dir_with_mode(&base.join("other"), 0o757);
    let target = private_root(&base);
    let link = base.join("parent").join("link");
    std::os::unix::fs::symlink(&target, &link).expect("symlink the root");
    let writable = dir_with_mode(&base.join("writable"), 0o755);
    let under = dir_with_mode(&writable.join("root"), 0o755);
    fs::set_permissions(&writable, fs::Permissions::from_mode(0o777)).expect("chmod parent");

    let read = ReadOnlyFilesHome::hold_readable(&open).and_then(|home| {
        let file = home.open_read(&rel("f.txt"))?;
        let mut out = Vec::new();
        home.read_range(&file, 0..file.len(), &mut out)?;
        Ok(out)
    });
    let refused = [&group, &other, &link, &under].map(|path| {
        ReadOnlyFilesHome::hold_readable(path)
            .map(|_| ())
            .map_err(|error| error.to_string())
    });

    assert_eq!(
        read.map_err(|error| error.to_string()),
        Ok(OLD_BYTES.to_vec()),
        "a 0755 root is held readable and its file is read"
    );
    assert_eq!(
        refused,
        [
            Err(FilesHomeError::Untrusted(Untrusted::RootMode).to_string()),
            Err(FilesHomeError::Untrusted(Untrusted::RootMode).to_string()),
            Err(FilesHomeError::Untrusted(Untrusted::NotDirectory).to_string()),
            Err(FilesHomeError::Untrusted(Untrusted::AncestorWritable).to_string()),
        ],
        "0775 and 0757 roots: RootMode; symlinked root: NotDirectory; writable parent: \
         AncestorWritable"
    );
}

/// A readable hold still refuses a root another uid owns, even one group and other may only
/// read; the owner comes from a stub on the root's fstat.
#[test]
fn readable_hold_refuses_a_foreign_owned_root() {
    let (_temp, base) = scratch();
    let root = dir_with_mode(&base.join("open"), 0o755);

    let held = FilesHome::hold_with(
        &root,
        false,
        true,
        std::sync::Mutex::new(Some(once_at(Point::HoldRoot, || Action::ForeignOwner))),
    );

    assert!(
        matches!(held, Err(FilesHomeError::Untrusted(Untrusted::RootOwner))),
        "a readable root another uid owns is refused as RootOwner: {held:?}"
    );
}

/// A read-only hold admits only a regular single-link leaf: a symlink, a second hard link and a
/// FIFO are refused, and the FIFO open never blocks.
#[test]
fn read_only_hold_refuses_a_symlink_hard_linked_or_non_regular_leaf() {
    let (_temp, base) = scratch();
    let root = private_root(&base);
    let secret = base.join("secret.txt");
    fs::write(&secret, OLD_BYTES).expect("a file outside the root");
    std::os::unix::fs::symlink(&secret, root.join("link")).expect("a leaf symlink");
    fs::write(root.join("f.txt"), OLD_BYTES).expect("a file");
    fs::hard_link(root.join("f.txt"), root.join("g.txt")).expect("a hard link");
    mkfifo(&root.join("fifo"));
    let (sender, receiver) = mpsc::channel();
    let held_root = root.clone();
    std::thread::spawn(move || {
        let outcome = ReadOnlyFilesHome::hold(&held_root).map(|home| {
            ["link", "g.txt", "fifo"].map(|name| {
                home.open_read(&rel(name))
                    .map(|_| ())
                    .map_err(|error| error.to_string())
            })
        });
        let _ = sender.send(outcome.map_err(|error| error.to_string()));
    });

    let outcome = receiver.recv_timeout(Duration::from_secs(10));

    assert_eq!(
        outcome,
        Ok(Ok([
            Err(FilesHomeError::Symlink.to_string()),
            Err(FilesHomeError::HardLinked.to_string()),
            Err(FilesHomeError::NotRegular.to_string()),
        ])),
        "symlink: Symlink; second link: HardLinked; FIFO: NotRegular, promptly"
    );
}
