use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};
use chrono::Utc;

mod directory;

pub(crate) use directory::{Directory, Kind};

pub(crate) struct ProjectFiles<'a> {
    root: Directory,
    requested_root: &'a Path,
    pub(super) written: Vec<PathBuf>,
}

impl<'a> ProjectFiles<'a> {
    pub(crate) fn new(root: &'a Path) -> Result<Self> {
        let canonical = root.canonicalize().context("resolve project root")?;
        let held = Directory::hold(&canonical).context("hold project root")?;
        Ok(Self {
            root: held,
            requested_root: root,
            written: Vec::new(),
        })
    }

    fn project_relative<'b>(&self, absolute: &'b Path) -> Result<&'b Path> {
        absolute
            .strip_prefix(&self.root.path)
            .context("provider path resolves outside the project")
    }

    fn open_resolved(&self, absolute: &Path) -> Result<Directory> {
        let mut held = self.root.duplicate()?;
        for component in self.project_relative(absolute)?.components() {
            let Component::Normal(name) = component else {
                bail!("invalid resolved provider path");
            };
            held = held.child(name).context("hold resolved provider folder")?;
        }
        Ok(held)
    }

    fn parent(&self, relative: &Path, create: bool) -> Result<Option<Directory>> {
        let mut held = self.root.duplicate()?;
        let relative_parent = relative.parent().context("provider file has no parent")?;
        for component in relative_parent.components() {
            let Component::Normal(name) = component else {
                bail!("provider file path must be relative to the project");
            };
            let mut kind = held.kind(name).context("inspect provider folder")?;
            if kind.is_none() && create {
                if let Err(error) = held.mkdir(name)
                    && error.kind() != io::ErrorKind::AlreadyExists
                {
                    return Err(error).context("create provider folder");
                }
                kind = held.kind(name).context("inspect created provider folder")?;
            }
            held = match kind {
                Some(Kind::Directory) => held.child(name).context("hold provider folder")?,
                Some(Kind::Link) => {
                    let resolved = held
                        .path
                        .join(name)
                        .canonicalize()
                        .context("resolve provider folder link")?;
                    self.open_resolved(&resolved)?
                }
                None if !create => return Ok(None),
                _ => bail!("provider folder is not a directory"),
            };
        }
        Ok(Some(held))
    }

    fn destination<'b>(
        &self,
        relative: &'b Path,
        create: bool,
    ) -> Result<Option<(Directory, &'b OsStr)>> {
        let name = relative.file_name().context("provider file has no name")?;
        Ok(self
            .parent(relative, create)?
            .map(|directory| (directory, name)))
    }

    fn linked_file(&self, directory: &Directory, name: &OsStr) -> Result<(Directory, OsString)> {
        let path = directory
            .path
            .join(name)
            .canonicalize()
            .context("resolve provider file link")?;
        let parent = path
            .parent()
            .context("provider file target has no parent")?;
        let name = path
            .file_name()
            .context("provider file target has no name")?;
        let target = self.open_resolved(parent)?;
        if !matches!(target.kind(name)?, Some(Kind::File)) {
            bail!("provider file link does not name a regular file");
        }
        Ok((target, name.to_os_string()))
    }

    /// The folder at `relative`, made if absent. Every component must be a real folder: a
    /// link is refused even when it stays inside the project.
    pub(crate) fn real_directory(&self, relative: &Path) -> Result<Directory> {
        let mut held = self.root.duplicate()?;
        for component in relative.components() {
            let Component::Normal(name) = component else {
                bail!("folder path must be relative to the project");
            };
            if held.kind(name).context("inspect folder")?.is_none()
                && let Err(error) = held.mkdir(name)
                && error.kind() != io::ErrorKind::AlreadyExists
            {
                return Err(error).context("create folder");
            }
            // Opened without following a link.
            held = held.child(name).context("hold folder")?;
        }
        Ok(held)
    }

    pub(super) fn read(&self, relative: &Path) -> Result<Option<Vec<u8>>> {
        self.read_bounded(relative, u64::MAX)
    }

    /// [`Self::read`] of a file of at most `max` bytes.
    pub(crate) fn read_bounded(&self, relative: &Path, max: u64) -> Result<Option<Vec<u8>>> {
        let Some((directory, name)) = self.destination(relative, false)? else {
            return Ok(None);
        };
        match directory.kind(name)? {
            Some(Kind::File) => Ok(Some(
                directory.read(name, max).context("read provider file")?,
            )),
            Some(Kind::Link) => {
                let (target, name) = self.linked_file(&directory, name)?;
                Ok(Some(
                    target
                        .read(&name, max)
                        .context("read linked provider file")?,
                ))
            }
            None => Ok(None),
            _ => bail!("provider file is not a regular file"),
        }
    }

    pub(super) fn kind(&self, relative: &Path) -> Result<Option<Kind>> {
        let Some((directory, name)) = self.destination(relative, false)? else {
            return Ok(None);
        };
        directory
            .kind(name)
            .context("inspect project provider file")
    }

    pub(super) fn write(&mut self, relative: &Path, bytes: &[u8]) -> Result<()> {
        let (directory, name) = self
            .destination(relative, true)?
            .context("missing provider folder")?;
        match directory.kind(name)? {
            Some(Kind::Link) => {
                self.linked_file(&directory, name)?;
            }
            Some(Kind::File) | None => {}
            _ => bail!("provider file is not a regular file"),
        }
        directory
            .replace(name, bytes)
            .context("replace provider file")?;
        self.written.push(self.requested_root.join(relative));
        Ok(())
    }

    pub(super) fn write_through_file_link(&mut self, relative: &Path, bytes: &[u8]) -> Result<()> {
        let (directory, name) = self
            .destination(relative, true)?
            .context("missing provider folder")?;
        let (target, name) = match directory.kind(name)? {
            Some(Kind::Link) => self.linked_file(&directory, name)?,
            Some(Kind::File) | None => (directory, name.to_os_string()),
            _ => bail!("provider file is not a regular file"),
        };
        target
            .replace(&name, bytes)
            .context("replace provider file")?;
        let actual = target.path.join(name);
        let relative = self.project_relative(&actual)?;
        self.written.push(self.requested_root.join(relative));
        Ok(())
    }

    pub(super) fn backup(&mut self, relative: &Path, bytes: &[u8]) -> Result<()> {
        let (directory, name) = self
            .destination(relative, false)?
            .context("missing backup folder")?;
        let mut prefix = name.to_os_string();
        prefix.push(format!(".{}.", Utc::now().timestamp()));
        let backup = directory
            .write_unique(&prefix, ".backup", bytes)
            .context("save provider backup")?;
        self.written
            .push(self.requested_root.join(relative.with_file_name(backup)));
        Ok(())
    }

    pub(super) fn quarantine(&mut self, relative: &Path) -> Result<()> {
        let (directory, name) = self
            .destination(relative, false)?
            .context("missing quarantine folder")?;
        if matches!(directory.kind(name)?, Some(Kind::Link)) {
            self.linked_file(&directory, name)?;
        }
        let prefix = format!("hooks.json.{}.", Utc::now().format("%Y%m%d%H%M%S"));
        let saved = directory
            .quarantine(name, OsStr::new(&prefix))
            .context("quarantine malformed Codex hooks")?;
        self.written
            .push(self.requested_root.join(relative.with_file_name(saved)));
        tracing::warn!(target: "gobby.provider_hooks", "quarantined malformed Codex project hooks");
        Ok(())
    }

    pub(super) fn remove_file(&self, relative: &Path) -> Result<()> {
        if let Some((directory, name)) = self.destination(relative, false)? {
            directory
                .remove_file(name)
                .context("remove project provider file")?;
        }
        Ok(())
    }
}
