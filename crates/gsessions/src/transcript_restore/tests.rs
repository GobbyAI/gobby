use std::ffi::OsStr;
use std::fs;
use std::io::{self, Cursor, Write as _};
use std::path::{Path, PathBuf};

use gobby_core::files_home::held_folder::HeldFolder;

#[cfg(unix)]
use super::Target;
use super::{PublishOps, RestoreError, StdPublishOps, rename_unsupported, restore_transcript};
use crate::transcripts::gzip_seek::write_blocked_gzip;

#[path = "tests/archive_corpus.rs"]
mod archive_corpus;

const TEXT: &str = "{\"type\":\"user\"}\n{\"type\":\"assistant\"}\n";

/// A private directory under the system temporary directory, removed when dropped.
struct TempDir(PathBuf);

impl TempDir {
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn tempdir() -> TempDir {
    let path = std::env::temp_dir().join(format!(
        "gsessions-restore-{}",
        uuid::Uuid::new_v4().simple()
    ));
    fs::create_dir(&path).expect("tempdir");
    TempDir(path)
}

/// The fixture archive and the seek-index sidecar `write_blocked_gzip` publishes beside it.
const ARCHIVE_FILES: [&str; 2] = ["fixture.jsonl.gz", "fixture.jsonl.gz.gobby-gzip-index.json"];

fn archive(dir: &Path) -> PathBuf {
    let path = dir.join(ARCHIVE_FILES[0]);
    write_blocked_gzip(&mut Cursor::new(TEXT.as_bytes()), &path, 65536).expect("archive");
    path
}

/// Every entry of `dir` other than the named ones: staged names must never remain.
fn leftovers(dir: &Path, keep: &[&str]) -> Vec<String> {
    fs::read_dir(dir)
        .expect("read dir")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .filter(|name| !keep.contains(&name.as_str()))
        .collect()
}

#[cfg(unix)]
#[test]
fn links_and_non_regular_destinations_are_refused_without_effect() {
    let temp = tempdir();
    let archive = archive(temp.path());
    let before = fs::read(&archive).expect("archive bytes");
    let target = temp.path().join("target.jsonl");
    fs::write(&target, b"kept").expect("target");
    let linked = temp.path().join("linked.jsonl");
    std::os::unix::fs::symlink(&target, &linked).expect("symlink");
    let dangling = temp.path().join("dangling.jsonl");
    std::os::unix::fs::symlink(temp.path().join("absent.jsonl"), &dangling).expect("dangling");
    let directory = temp.path().join("directory.jsonl");
    fs::create_dir(&directory).expect("directory");
    for destination in [&linked, &dangling, &directory] {
        let outcome = restore_transcript(&archive, destination, &StdPublishOps);
        assert!(
            matches!(outcome, Err(RestoreError::UnsafeDestination)),
            "{destination:?}: {outcome:?}"
        );
    }
    assert!(!temp.path().join("absent.jsonl").exists());
    assert_eq!(fs::read(&target).expect("target"), b"kept");
    assert_eq!(fs::read(&archive).expect("archive"), before);
    let keep = [
        ARCHIVE_FILES[0],
        ARCHIVE_FILES[1],
        "target.jsonl",
        "linked.jsonl",
        "dangling.jsonl",
        "directory.jsonl",
    ];
    assert_eq!(leftovers(temp.path(), &keep), Vec::<String>::new());
}

#[test]
fn restore_creates_missing_parent_directories() {
    let temp = tempdir();
    let archive = archive(temp.path());
    let destination = temp
        .path()
        .join("new")
        .join("nested")
        .join("restored.jsonl");
    let outcome = restore_transcript(&archive, &destination, &StdPublishOps).expect("restored");
    assert_eq!(outcome.bytes, TEXT.len() as u64);
    assert_eq!(fs::read_to_string(&destination).expect("restored"), TEXT);
    let parent = destination.parent().expect("parent");
    assert_eq!(leftovers(parent, &["restored.jsonl"]), Vec::<String>::new());
}

#[test]
fn a_parent_step_after_a_missing_folder_creates_nothing() {
    let temp = tempdir();
    let archive = archive(temp.path());
    let destination = temp.path().join("absent/../new/restored.jsonl");
    let outcome = restore_transcript(&archive, &destination, &StdPublishOps);
    assert!(matches!(outcome, Err(RestoreError::Io(_))), "{outcome:?}");
    assert_eq!(leftovers(temp.path(), &ARCHIVE_FILES), Vec::<String>::new());
}

#[cfg(unix)]
#[test]
fn a_target_is_located_by_its_transcript_folder() {
    let temp = tempdir();
    let [present, absent, linked, dangling] =
        ["present", "absent", "linked", "dangling"].map(|name| temp.path().join(name));
    fs::create_dir(&present).expect("present folder");
    std::os::unix::fs::symlink(&present, &linked).expect("linked folder");
    std::os::unix::fs::symlink(temp.path().join("gone"), &dangling).expect("dangling folder");
    let located = |root: &PathBuf, destination: &str| {
        Target::locate(
            &temp.path().join(destination),
            Some(std::slice::from_ref(root)),
        )
        .is_ok()
    };
    assert!(located(&present, "present/new/restored.jsonl"));
    assert!(located(&absent, "absent/new/restored.jsonl"));
    assert!(!located(&absent, "absent-too/restored.jsonl"));
    assert!(!located(&absent, "present/restored.jsonl"));
    assert!(!located(&linked, "linked/restored.jsonl"));
    assert!(!located(&dangling, "dangling/restored.jsonl"));
    assert!(!located(&present, "present/new/../../other/restored.jsonl"));
    assert!(!absent.exists());
}

/// Renames that fail for any reason but an unsupported filesystem.
struct RenameFails;

impl PublishOps for RenameFails {
    fn rename_new(
        &self,
        _folder: &HeldFolder,
        _staged: &OsStr,
        _destination: &OsStr,
    ) -> io::Result<()> {
        Err(io::Error::from(io::ErrorKind::PermissionDenied))
    }

    fn copy_new(
        &self,
        _folder: &HeldFolder,
        _staged: &OsStr,
        _destination: &OsStr,
    ) -> io::Result<u64> {
        panic!("only an unsupported filesystem takes the copy fallback")
    }
}

#[test]
fn other_rename_errors_fail_without_the_fallback() {
    let temp = tempdir();
    let archive = archive(temp.path());
    let destination = temp.path().join("restored.jsonl");
    let outcome = restore_transcript(&archive, &destination, &RenameFails);
    assert!(matches!(outcome, Err(RestoreError::Io(_))), "{outcome:?}");
    assert!(!destination.exists());
    assert_eq!(leftovers(temp.path(), &ARCHIVE_FILES), Vec::<String>::new());
}

/// A writer creates the destination between the refusal check and publication.
struct Racing {
    rename_supported: bool,
}

impl PublishOps for Racing {
    fn rename_new(
        &self,
        folder: &HeldFolder,
        staged: &OsStr,
        destination: &OsStr,
    ) -> io::Result<()> {
        let mut racer = folder.create(destination).map_err(io::Error::other)?;
        racer.write_all(b"racer")?;
        if self.rename_supported {
            StdPublishOps.rename_new(folder, staged, destination)
        } else {
            Err(io::Error::from(io::ErrorKind::Unsupported))
        }
    }

    fn copy_new(
        &self,
        folder: &HeldFolder,
        staged: &OsStr,
        destination: &OsStr,
    ) -> io::Result<u64> {
        StdPublishOps.copy_new(folder, staged, destination)
    }
}

#[test]
fn a_racing_writer_keeps_its_bytes_on_both_paths() {
    for rename_supported in [true, false] {
        let temp = tempdir();
        let archive = archive(temp.path());
        let destination = temp.path().join("restored.jsonl");
        let outcome = restore_transcript(&archive, &destination, &Racing { rename_supported });
        assert!(
            matches!(outcome, Err(RestoreError::DestinationExists)),
            "{rename_supported}: {outcome:?}"
        );
        assert_eq!(fs::read(&destination).expect("racer"), b"racer");
        let keep = [ARCHIVE_FILES[0], ARCHIVE_FILES[1], "restored.jsonl"];
        assert_eq!(leftovers(temp.path(), &keep), Vec::<String>::new());
    }
}

#[cfg(unix)]
#[test]
fn a_failed_fallback_copy_removes_the_destination_it_created() {
    let temp = tempdir();
    let staged = temp.path().join("staged");
    fs::create_dir(&staged).expect("staged directory");
    let destination = temp.path().join("restored.jsonl");
    let resolved = temp.path().canonicalize().expect("resolve the folder");
    let folder = HeldFolder::hold(&resolved).expect("hold the folder");
    let copied = StdPublishOps.copy_new(&folder, "staged".as_ref(), "restored.jsonl".as_ref());
    assert!(copied.is_err());
    assert!(!destination.exists());
}

#[test]
fn only_unsupported_rename_errors_take_the_fallback() {
    assert!(rename_unsupported(&io::Error::from(
        io::ErrorKind::Unsupported
    )));
    assert!(!rename_unsupported(&io::Error::from(
        io::ErrorKind::PermissionDenied
    )));
    assert!(!rename_unsupported(&io::Error::from(
        io::ErrorKind::AlreadyExists
    )));
    #[cfg(target_os = "linux")]
    {
        // renameat2 answers EINVAL on a filesystem without RENAME_NOREPLACE.
        for code in [libc::EINVAL, libc::EOPNOTSUPP, libc::ENOSYS] {
            assert!(rename_unsupported(&io::Error::from_raw_os_error(code)));
        }
        assert!(!rename_unsupported(&io::Error::from_raw_os_error(
            libc::EPERM
        )));
    }
    #[cfg(target_os = "macos")]
    {
        assert!(rename_unsupported(&io::Error::from_raw_os_error(
            libc::ENOTSUP
        )));
        assert!(rename_unsupported(&io::Error::from_raw_os_error(
            libc::EOPNOTSUPP
        )));
        assert!(!rename_unsupported(&io::Error::from_raw_os_error(
            libc::EPERM
        )));
        assert!(!rename_unsupported(&io::Error::from_raw_os_error(
            libc::EXDEV
        )));
    }
}

#[cfg(unix)]
#[test]
fn a_pipe_at_the_archive_path_is_missing_without_waiting() {
    let temp = tempdir();
    let pipe = temp.path().join(ARCHIVE_FILES[0]);
    let made = std::process::Command::new("mkfifo")
        .arg(&pipe)
        .status()
        .expect("mkfifo");
    assert!(made.success(), "mkfifo: {made}");
    let destination = temp.path().join("restored.jsonl");
    let (sender, answer) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let outcome = restore_transcript(&pipe, &destination, &StdPublishOps);
        sender.send(matches!(outcome, Err(RestoreError::ArchiveMissing)))
    });
    let answered = answer.recv_timeout(std::time::Duration::from_secs(10));
    assert_eq!(answered, Ok(true));
}

#[cfg(unix)]
#[test]
fn a_linked_archive_is_missing_on_restore() {
    let temp = tempdir();
    let target = archive(temp.path());
    let linked = temp.path().join("linked.jsonl.gz");
    std::os::unix::fs::symlink(&target, &linked).expect("symlink");
    let destination = temp.path().join("restored.jsonl");
    let outcome = restore_transcript(&linked, &destination, &StdPublishOps);
    assert!(
        matches!(outcome, Err(RestoreError::ArchiveMissing)),
        "{outcome:?}"
    );
    assert!(!destination.exists());
}

#[cfg(unix)]
#[test]
fn the_fallback_copy_is_readable_only_by_its_owner() {
    use std::os::unix::fs::PermissionsExt as _;

    let temp = tempdir();
    let staged = temp.path().join("staged");
    fs::write(&staged, TEXT).expect("staged");
    let destination = temp.path().join("restored.jsonl");
    let resolved = temp.path().canonicalize().expect("resolve the folder");
    let folder = HeldFolder::hold(&resolved).expect("hold the folder");
    StdPublishOps
        .copy_new(&folder, "staged".as_ref(), "restored.jsonl".as_ref())
        .expect("copied");
    let mode = fs::metadata(&destination)
        .expect("destination")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
}
