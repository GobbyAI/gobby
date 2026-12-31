//! The sweep for hosts without the Unix descriptor calls. It reaches files through a held
//! folder that every host has, so these rows run on every host.

use std::fs::{self, File, FileTimes};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Utc};
use tempfile::TempDir;

use super::portable::sweep_orphan_files;

const DAY: Duration = Duration::from_secs(24 * 60 * 60);

struct Storage {
    _home: TempDir,
    path: PathBuf,
    cutoff: SystemTime,
}

impl Storage {
    fn new() -> io::Result<Self> {
        let home = tempfile::tempdir()?;
        let path = home.path().join("comms_attachments");
        fs::create_dir(&path)?;
        Ok(Self {
            _home: home,
            path,
            cutoff: SystemTime::now() - 30 * DAY,
        })
    }

    fn file(&self, name: &str, modified: SystemTime) -> io::Result<PathBuf> {
        let path = self.path.join(name);
        fs::write(&path, b"fixture")?;
        File::options()
            .write(true)
            .open(&path)?
            .set_times(FileTimes::new().set_modified(modified))?;
        Ok(path)
    }

    fn aged(&self, name: &str) -> io::Result<PathBuf> {
        self.file(name, self.cutoff - DAY)
    }

    fn sweep(&self, limit: usize, references: &[&Path]) -> io::Result<usize> {
        let references = references
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect();
        sweep_orphan_files(
            &self.path,
            DateTime::<Utc>::from(self.cutoff),
            limit,
            references,
        )
    }
}

#[test]
fn only_aged_unreferenced_files_are_removed() -> io::Result<()> {
    let storage = Storage::new()?;
    let aged = storage.aged("aged.txt")?;
    let young = storage.file("young.txt", storage.cutoff + DAY)?;
    let referenced = storage.aged("referenced.txt")?;

    assert_eq!(storage.sweep(500, &[&referenced])?, 1);
    assert!(!aged.exists(), "an aged orphan is removed");
    assert!(young.exists(), "a young file survives");
    assert!(referenced.exists(), "a file that a row names survives");
    assert_eq!(storage.sweep(500, &[&referenced])?, 0, "a repeat is quiet");
    Ok(())
}

/// Python lists the storage directory alone (`Path.iterdir`) and takes only files.
#[test]
fn a_subdirectory_and_its_files_stay() -> io::Result<()> {
    let storage = Storage::new()?;
    fs::create_dir(storage.path.join("nested"))?;
    let nested = storage.aged("nested/aged.txt")?;

    assert_eq!(storage.sweep(500, &[])?, 0);
    assert!(nested.exists());
    Ok(())
}

#[test]
fn the_limit_bounds_one_pass() -> io::Result<()> {
    let storage = Storage::new()?;
    for name in ["a.txt", "b.txt", "c.txt"] {
        storage.aged(name)?;
    }

    assert_eq!(storage.sweep(2, &[])?, 2);
    assert_eq!(storage.sweep(2, &[])?, 1);
    Ok(())
}

/// Python's `AttachmentManager()` creates the directory; the native step never does.
#[test]
fn a_missing_storage_directory_is_not_created() -> io::Result<()> {
    let storage = Storage::new()?;
    fs::remove_dir(&storage.path)?;

    assert_eq!(storage.sweep(500, &[])?, 0);
    assert!(!storage.path.exists());
    Ok(())
}

#[cfg(unix)]
fn link_directory(target: &Path, link: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

/// A junction, which needs no privilege.
#[cfg(windows)]
fn link_directory(target: &Path, link: &Path) -> io::Result<()> {
    let made = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .args([link, target])
        .output()?;
    if made.status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!("mklink failed: {made:?}")))
    }
}

/// A link in the place of the storage directory never turns another directory into the one
/// that is swept.
#[test]
fn a_linked_storage_directory_is_not_swept() -> io::Result<()> {
    let storage = Storage::new()?;
    let outside = tempfile::tempdir()?;
    let kept = storage.aged("kept.txt")?;
    fs::rename(&kept, outside.path().join("kept.txt"))?;
    fs::remove_dir(&storage.path)?;
    link_directory(outside.path(), &storage.path)?;

    assert_eq!(storage.sweep(500, &[])?, 0);
    assert!(
        outside.path().join("kept.txt").exists(),
        "a file outside the managed directory survives"
    );
    Ok(())
}

/// A linked entry stays, and so does the file it leads to, as in the Unix sweep.
#[cfg(unix)]
#[test]
fn a_linked_file_and_its_target_stay() -> io::Result<()> {
    let storage = Storage::new()?;
    let outside = tempfile::tempdir()?;
    let target = outside.path().join("target.txt");
    fs::rename(storage.aged("target.txt")?, &target)?;
    let link = storage.path.join("link.txt");
    std::os::unix::fs::symlink(&target, &link)?;

    assert_eq!(storage.sweep(500, &[])?, 0);
    assert!(target.exists());
    assert!(link.symlink_metadata().is_ok());
    Ok(())
}

/// Python's `Path.unlink` refuses a read-only file on Windows, and that ends its pass.
#[cfg(windows)]
#[test]
fn a_read_only_file_is_refused_and_stays() -> io::Result<()> {
    let storage = Storage::new()?;
    let path = storage.aged("read-only.txt")?;
    let writable = fs::metadata(&path)?.permissions();
    let mut read_only = writable.clone();
    read_only.set_readonly(true);
    fs::set_permissions(&path, read_only)?;

    let refused = storage.sweep(500, &[]);
    let kept = path.exists();
    fs::set_permissions(&path, writable)?;
    assert_eq!(
        refused.map_err(|error| error.kind()),
        Err(io::ErrorKind::PermissionDenied)
    );
    assert!(kept, "the read-only file survives");
    Ok(())
}

/// Every spelling that Windows resolves to the stored file keeps it.
#[cfg(windows)]
#[test]
fn windows_spellings_of_a_reference_keep_the_file() -> io::Result<()> {
    let storage = Storage::new()?;
    let normal = storage.aged("normal.txt")?;
    let verbatim = storage.aged("verbatim.txt")?;
    let cased = storage.aged("cased.txt")?;
    let slashed = storage.aged("slashed.txt")?;
    let orphan = storage.aged("orphan.txt")?;
    let verbatim_spelling = fs::canonicalize(&verbatim)?;
    assert!(verbatim_spelling.to_string_lossy().starts_with(r"\\?\"));
    let cased_spelling = PathBuf::from(cased.to_string_lossy().to_uppercase());
    let slashed_spelling = PathBuf::from(slashed.to_string_lossy().replace('\\', "/"));

    let removed = storage.sweep(
        500,
        &[
            &normal,
            &verbatim_spelling,
            &cased_spelling,
            &slashed_spelling,
        ],
    )?;
    assert_eq!(removed, 1);
    assert!(!orphan.exists());
    for kept in [normal, verbatim, cased, slashed] {
        assert!(kept.exists(), "{} survives", kept.display());
    }
    Ok(())
}

/// `Path.is_file` is false for an entry that cannot be read, so the pass goes on past it.
#[cfg(unix)]
#[test]
fn an_unreadable_file_is_skipped() -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;

    let storage = Storage::new()?;
    let unreadable = storage.aged("unreadable.txt")?;
    fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o000))?;
    let orphan = storage.aged("orphan.txt")?;

    assert_eq!(storage.sweep(500, &[])?, 1);
    assert!(unreadable.exists());
    assert!(!orphan.exists());
    Ok(())
}
