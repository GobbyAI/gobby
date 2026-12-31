//! The sweep for hosts without the Unix descriptor calls. It uses only `std`, so these
//! rows run on every host.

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
