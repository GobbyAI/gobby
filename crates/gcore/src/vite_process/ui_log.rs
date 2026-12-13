//! `ui.log`, which takes what Vite prints.

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

/// `_UI_LOG_MAX_BYTES` and `_UI_LOG_BACKUP_COUNT` (`src/gobby/cli/utils.py:59-60`).
const MAX_BYTES: u64 = 5 * 1024 * 1024;
const BACKUPS: u32 = 3;

/// Open the log to append to it, in a folder that is created. A log that is full is first
/// moved to `.1`, as `_open_ui_log_handler` (`src/gobby/cli/utils_ui.py:115-138`) does.
pub(super) fn open(path: &Path) -> io::Result<File> {
    if let Some(folder) = path.parent() {
        fs::create_dir_all(folder)?;
    }
    let file = append_to(path)?;
    let found = file.metadata()?;
    // Python asks for an empty record, which would be one byte, its newline.
    if !found.is_file() || found.len() + 1 < MAX_BYTES {
        return Ok(file);
    }
    // Windows does not move a file that is open.
    drop(file);
    let numbered = |number: u32| {
        let mut name = path.as_os_str().to_owned();
        name.push(format!(".{number}"));
        PathBuf::from(name)
    };
    for number in (1..BACKUPS).rev() {
        rename_if_there(&numbered(number), &numbered(number + 1))?;
    }
    rename_if_there(path, &numbered(1))?;
    append_to(path)
}

fn append_to(path: &Path) -> io::Result<File> {
    File::options().create(true).append(true).open(path)
}

fn rename_if_there(from: &Path, to: &Path) -> io::Result<()> {
    match fs::rename(from, to) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}
