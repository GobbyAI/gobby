//! Filesystem operations relative to an already admitted directory.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use uuid::Uuid;

#[cfg(unix)]
#[path = "unix.rs"]
mod platform;
#[cfg(windows)]
#[path = "windows.rs"]
mod platform;

pub(crate) enum Kind {
    Directory,
    Link,
    File,
    Other,
}

pub(crate) struct Directory {
    pub(crate) path: PathBuf,
    held: platform::Held,
}

impl Directory {
    pub(super) fn hold(path: &Path) -> io::Result<Self> {
        Ok(Self {
            path: path.to_path_buf(),
            held: platform::Held::root(path)?,
        })
    }

    pub(super) fn child(&self, name: &OsStr) -> io::Result<Self> {
        let path = self.path.join(name);
        let held = self.held.child(name)?;
        Ok(Self { path, held })
    }

    pub(super) fn duplicate(&self) -> io::Result<Self> {
        Ok(Self {
            path: self.path.clone(),
            held: self.held.duplicate()?,
        })
    }

    pub(super) fn mkdir(&self, name: &OsStr) -> io::Result<()> {
        self.held.mkdir(name)
    }

    pub(crate) fn kind(&self, name: &OsStr) -> io::Result<Option<Kind>> {
        match self.held.kind(name) {
            Ok(kind) => Ok(Some(kind)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Read a regular file of at most `max` bytes, never through a link.
    pub(crate) fn read(&self, name: &OsStr, max: u64) -> io::Result<Vec<u8>> {
        read_regular(&mut self.held.open_file(name)?, max)
    }

    /// Create the link `name` to `target`. It fails when anything is already at `name`.
    pub(crate) fn symlink(&self, target: &Path, name: &OsStr) -> io::Result<()> {
        self.held.symlink(target, name)
    }

    /// The text of the link `name`, read without following it.
    pub(crate) fn read_link(&self, name: &OsStr) -> io::Result<PathBuf> {
        self.held.read_link(name)
    }

    /// Make `name` a link to `target` in one rename, replacing a link already there.
    /// The temporary link is removed when the rename fails.
    pub(crate) fn replace_link(&self, target: &Path, name: &OsStr) -> io::Result<()> {
        let mut temp = OsString::from(".");
        temp.push(name);
        temp.push(format!(".gobby-{}", Uuid::new_v4().simple()));
        self.held.symlink(target, &temp)?;
        self.rename_reserved(&temp, name)
    }

    /// Append `line` to the file `name`, made if absent, unless it already holds that line.
    /// The file must be regular, UTF-8, at most `max` bytes, and not a link.
    pub(crate) fn append_line(&self, name: &OsStr, line: &str, max: u64) -> io::Result<()> {
        let mut file = self.held.open_append(name)?;
        let data = read_regular(&mut file, max)?;
        std::str::from_utf8(&data)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        if data
            .split(|byte| *byte == b'\n')
            .any(|held| held.trim_ascii() == line.as_bytes())
        {
            return Ok(());
        }
        let separator = if data.is_empty() || data.ends_with(b"\n") {
            ""
        } else {
            "\n"
        };
        // One write, so a concurrent appender's line is never split.
        file.write_all(format!("{separator}{line}\n").as_bytes())
    }

    pub(crate) fn replace(&self, name: &OsStr, bytes: &[u8]) -> io::Result<()> {
        let temp = self.write_unique(OsStr::new(".gobby-"), ".tmp", bytes)?;
        self.rename_reserved(&temp, name)
    }

    pub(super) fn quarantine(&self, name: &OsStr, prefix: &OsStr) -> io::Result<OsString> {
        let backup = self.write_unique(prefix, ".corrupt", &[])?;
        if let Err(error) = self.held.rename(name, &backup) {
            return Err(self.cleanup_after_error(&backup, error));
        }
        Ok(backup)
    }

    pub(super) fn write_unique(
        &self,
        prefix: &OsStr,
        suffix: &str,
        bytes: &[u8],
    ) -> io::Result<OsString> {
        let mut name = prefix.to_os_string();
        name.push(Uuid::new_v4().simple().to_string());
        name.push(suffix);
        let mut file = self.held.create_file(&name)?;
        let result = file.write_all(bytes).and_then(|()| file.sync_all());
        drop(file);
        if let Err(error) = result {
            return Err(self.cleanup_after_error(&name, error));
        }
        Ok(name)
    }

    fn rename_reserved(&self, temp: &OsStr, name: &OsStr) -> io::Result<()> {
        self.held
            .rename(temp, name)
            .map_err(|error| self.cleanup_after_error(temp, error))
    }

    fn cleanup_after_error(&self, name: &OsStr, error: io::Error) -> io::Error {
        match self.remove_file(name) {
            Ok(()) => error,
            Err(cleanup) => io::Error::other(format!(
                "{error}; provider temporary file cleanup failed: {cleanup}"
            )),
        }
    }

    pub(super) fn remove_file(&self, name: &OsStr) -> io::Result<()> {
        match self.held.remove_file(name) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }
}

fn read_regular(file: &mut File, max: u64) -> io::Result<Vec<u8>> {
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "provider file is not regular",
        ));
    }
    let mut data = Vec::new();
    file.take(max.saturating_add(1)).read_to_end(&mut data)?;
    if data.len() as u64 > max {
        return Err(io::Error::new(
            io::ErrorKind::FileTooLarge,
            "provider file is too large",
        ));
    }
    Ok(data)
}

#[cfg(all(test, unix))]
mod tests {
    use std::ffi::OsStr;
    use std::fs;

    use super::Directory;

    #[test]
    fn provider_file_update_uses_held_directory_after_rename() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let original = root.path().join("settings");
        let renamed = root.path().join("renamed-settings");
        fs::create_dir(&original)?;
        let held = Directory::hold(&original.canonicalize()?)?;

        fs::rename(&original, &renamed)?;
        held.replace(OsStr::new("hooks.json"), b"{}")?;

        assert_eq!(fs::read(renamed.join("hooks.json"))?, b"{}");
        assert!(!original.exists());
        Ok(())
    }
}
