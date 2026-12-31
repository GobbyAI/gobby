//! Private staging of admitted retained files before version probing.

use std::path::Path;

use super::RetainedMember;
use crate::installed_set::promotion::stage::StagingDirectory;
#[cfg(unix)]
use crate::installed_set::promotion::stage::sweep_before_staging;

#[cfg(unix)]
use {
    super::{allowed_sidecar, probe_versions, trusted_permissions},
    crate::installed_set::{native_bin_name, promotion::release::file_digest},
    rustix::fs::{CWD, Mode, OFlags, openat},
    std::{
        fs::{File, Metadata, Permissions},
        io,
        os::{
            fd::AsFd,
            unix::fs::{MetadataExt, PermissionsExt},
        },
    },
};

#[cfg(all(test, unix))]
mod tests;

/// Owns detached restore files. The stage is removed on drop until its first probe runs;
/// after that the stale-stage sweep removes it.
pub struct RestoreStage {
    directory: StagingDirectory,
    members: Vec<RetainedMember>,
    pub(super) metadata: super::RestoreMetadata,
}

impl RestoreStage {
    pub fn directory(&self) -> &Path {
        self.directory.path()
    }

    pub fn members(&self) -> &[RetainedMember] {
        &self.members
    }
}

#[cfg(unix)]
pub(super) fn require_bin(path: &Path) -> Result<(), String> {
    open_bin(path).map(|_| ())
}

#[cfg(not(unix))]
pub(super) fn require_bin(_path: &Path) -> Result<(), String> {
    Err(UNSUPPORTED.to_owned())
}

#[cfg(unix)]
pub(super) fn stage_checked_restore(
    bin_dir: &Path,
    generation_id: &str,
    mut members: Vec<RetainedMember>,
    probe: impl FnMut(&Path) -> Option<String>,
) -> Result<RestoreStage, String> {
    let bin = open_bin(bin_dir)?;
    let root = bin.metadata().map_err(|error| error.to_string())?;
    let store = open_directory(&bin, Path::new("generations"), &root)
        .map_err(|error| format!("retained generation store: {error}"))?;
    let source = open_directory(&store, Path::new(generation_id), &root)
        .map_err(|error| format!("retained generation directory: {error}"))?;
    let generation = bin_dir.join("generations").join(generation_id);
    sweep_before_staging(bin_dir);
    let mut directory = StagingDirectory::create(bin_dir, "gobby-restore")
        .map_err(|error| format!("could not create private restore stage: {error}"))?;

    let alias = generation.join(native_bin_name("gobby"));
    for member in &mut members {
        // The manifest has no digest for the executable alias, even when it records gclient.
        member.files.retain(|path| path != &alias);
        let binary = native_bin_name(member.name);
        for path in &mut member.files {
            let name = path
                .strip_prefix(&generation)
                .ok()
                .and_then(Path::to_str)
                .filter(|name| *name == binary || allowed_sidecar(member.name, name))
                .ok_or_else(|| format!("invalid retained file name for {}", member.name))?;
            let destination = directory.path().join(name);
            copy_file(&source, name, &destination, &root)?;
            *path = destination;
        }
        let digest = file_digest(&directory.path().join(binary))
            .map_err(|error| format!("staged {} sha256: {error}", member.name))?;
        if digest != member.sha256 {
            return Err(format!(
                "staged {} differs from its admitted sha256",
                member.name
            ));
        }
    }

    // Every selected executable and sidecar must be staged before any executable runs. Once
    // one runs, the stage outlives this value for the deferred exec scan; the sweep removes it.
    directory.keep_for_exec_scan();
    probe_versions(directory.path(), generation_id, &members, probe)?;
    Ok(RestoreStage {
        directory,
        members,
        metadata: super::RestoreMetadata::default(),
    })
}

#[cfg(unix)]
fn open_bin(path: &Path) -> Result<File, String> {
    let bin = open_directory_fd(CWD, path)
        .map_err(|error| format!("could not open installed bin directory: {error}"))?;
    let metadata = bin
        .metadata()
        .map_err(|error| format!("could not inspect installed bin directory: {error}"))?;
    // SAFETY: geteuid takes no arguments, accesses no caller memory, and cannot fail.
    let owner = unsafe { libc::geteuid() };
    if metadata.uid() != owner || !trusted_permissions(&metadata, &metadata) {
        return Err("installed bin directory must be owner-controlled".to_owned());
    }
    Ok(bin)
}

#[cfg(unix)]
fn open_directory(parent: impl AsFd, path: &Path, root: &Metadata) -> io::Result<File> {
    let directory = open_directory_fd(parent, path)?;
    if !trusted_permissions(&directory.metadata()?, root) {
        return Err(io::Error::other("expected an owner-controlled directory"));
    }
    Ok(directory)
}

#[cfg(unix)]
fn open_directory_fd(parent: impl AsFd, path: &Path) -> io::Result<File> {
    Ok(openat(
        parent,
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?
    .into())
}

#[cfg(unix)]
fn copy_file(source: &File, name: &str, destination: &Path, root: &Metadata) -> Result<(), String> {
    let mut input = File::from(
        openat(
            source,
            name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|error| format!("could not open {name} as a regular retained file: {error}"))?,
    );
    let metadata = input
        .metadata()
        .map_err(|error| format!("could not inspect retained {name}: {error}"))?;
    if !metadata.is_file() || !trusted_permissions(&metadata, root) || metadata.mode() & 0o7000 != 0
    {
        return Err(format!(
            "{name} must be an owner-controlled regular retained file"
        ));
    }
    let mut copy = || -> io::Result<()> {
        let mut output = File::create_new(destination)?;
        io::copy(&mut input, &mut output)?;
        output.set_permissions(Permissions::from_mode(metadata.mode() & 0o777))
    };
    copy().map_err(|error| format!("could not stage retained {name}: {error}"))
}

#[cfg(not(unix))]
const UNSUPPORTED: &str = "private restore staging is unsupported on this platform";

#[cfg(not(unix))]
pub(super) fn stage_checked_restore(
    _bin_dir: &Path,
    _generation_id: &str,
    _members: Vec<RetainedMember>,
    _probe: impl FnMut(&Path) -> Option<String>,
) -> Result<RestoreStage, String> {
    Err(UNSUPPORTED.to_owned())
}
