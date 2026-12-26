//! Restores an archived files home through directory handles that stay held.

use std::{
    io::{self, Read, Seek, SeekFrom},
    path::Path,
};

use gobby_core::files_home::{Cancel, FilesHome, FilesHomeError, RelPath};
use rustix::fs::fstatvfs;
use tar::EntryType;

use super::{
    Exact, FilesArchiveError, HomeClaim, MemberGraph, identity, is_within, normalized,
    open_directory, open_root,
};
use crate::hub_backup::integrity::digest_reader;

/// Which members to restore, and the hash that the archive must have.
#[derive(Clone, Copy, Debug, Default)]
pub struct RestoreOptions<'a> {
    /// Directory in the archive that holds the files home. Empty for a hub backup.
    pub prefix: &'a str,
    pub expected_sha256: Option<&'a str>,
}

/// A checked member. The write reads its bytes from here and never parses a header again.
struct Member {
    rel: RelPath,
    is_dir: bool,
    position: u64,
    size: u64,
}

/// Restores `archive` into the `files_home` of the claimed Gobby home. Every member is checked
/// before the first write; files become 0600 and directories 0700.
pub fn restore_files_home(
    mut archive: impl Read + Seek,
    files_home: &Path,
    options: RestoreOptions<'_>,
    claim: &HomeClaim,
) -> Result<(), FilesArchiveError> {
    let root = open_root(files_home)?;
    if is_within(open_directory(claim.gobby_home())?, identity(&root)?)? {
        return Err(FilesArchiveError::GobbyHomeInside);
    }
    if let Some(expected) = options.expected_sha256 {
        archive.rewind()?;
        if digest_reader(&mut archive)?.0 != expected {
            return Err(FilesArchiveError::Hash);
        }
    }
    let members = checked_members(&mut archive, options.prefix)?;
    let needed: u64 = members.iter().map(|member| member.size).sum();
    let space = fstatvfs(&root).map_err(io::Error::from)?;
    if space.f_bavail.saturating_mul(space.f_frsize) < needed {
        return Err(FilesArchiveError::Space);
    }

    let files = FilesHome::hold(files_home)?;
    // The checked directory must be the held one.
    if identity(&open_root(files_home)?)? != identity(&root)? {
        return Err(FilesHomeError::IdentityChanged.into());
    }
    for member in &members {
        refuse_link(&files, member)?;
    }
    let cancel = Cancel::new();
    for member in &members {
        if member.is_dir {
            files.ensure_dir(&member.rel)?;
            continue;
        }
        if let Some((parent, _)) = member.rel.as_str().rsplit_once('/') {
            files.ensure_dir(&RelPath::new(parent)?)?;
        }
        archive.seek(SeekFrom::Start(member.position))?;
        let source = Exact::new(&mut archive, member.size);
        files
            .write_stream(&member.rel, source, member.size, &cancel)
            .map_err(|error| match error {
                FilesHomeError::Io(error) if error.kind() == io::ErrorKind::UnexpectedEof => {
                    FilesArchiveError::Size
                }
                error => error.into(),
            })?;
    }
    Ok(())
}

/// Refuses a link or another kind of entry that already is where `member` goes. The write would
/// replace a link at the member's own path, so only this check can refuse it.
fn refuse_link(files: &FilesHome, member: &Member) -> Result<(), FilesArchiveError> {
    let found = if member.is_dir {
        files.dir_identity(&member.rel).map(drop)
    } else {
        files.open_read(&member.rel).map(drop)
    };
    match found {
        // A second link to a plain file keeps its bytes: the write replaces only this name.
        Ok(()) | Err(FilesHomeError::HardLinked) => Ok(()),
        Err(FilesHomeError::Io(error)) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// Every member below `prefix`, once all of them are known to be safe.
fn checked_members(
    archive: &mut (impl Read + Seek),
    prefix: &str,
) -> Result<Vec<Member>, FilesArchiveError> {
    let length = archive.seek(SeekFrom::End(0))?;
    if length == 0 {
        return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
    }
    archive.rewind()?;
    let prefix = prefix.trim_matches('/');
    let mut graph = MemberGraph::default();
    let mut members = Vec::new();
    for entry in tar::Archive::new(archive).entries_with_seek()? {
        let mut entry = entry?;
        // The effective name: a long name before the member replaces the one in its header.
        let name = std::str::from_utf8(&entry.path_bytes())
            .map(normalized)
            .map_err(|_| FilesArchiveError::UnsafeMember)?;
        let trimmed = name.trim_end_matches('/');
        let rel = if prefix.is_empty() {
            trimmed
        } else {
            match trimmed.strip_prefix(prefix) {
                Some("") => "",
                Some(rest) if rest.starts_with('/') => &rest[1..],
                _ => continue,
            }
        };
        let is_dir = match entry.header().entry_type() {
            EntryType::Directory => true,
            EntryType::Regular if !name.ends_with('/') && !is_sparse(&mut entry)? => false,
            _ => return Err(FilesArchiveError::UnsafeMember),
        };
        if is_dir && rel.is_empty() {
            continue;
        }
        let size = if is_dir { 0 } else { entry.size() };
        let rel = graph.add(rel, is_dir, size)?;
        let position = entry.raw_file_position();
        if position.checked_add(size).is_none_or(|end| end > length) {
            return Err(FilesArchiveError::Size);
        }
        members.push(Member {
            rel,
            is_dir,
            position,
            size,
        });
    }
    graph.finish()?;
    Ok(members)
}

/// Whether PAX records describe a sparse file, whose stored bytes are not its contents.
fn is_sparse(entry: &mut tar::Entry<'_, impl Read>) -> Result<bool, FilesArchiveError> {
    for extension in entry.pax_extensions()?.into_iter().flatten() {
        if extension?.key_bytes().starts_with(b"GNU.sparse") {
            return Ok(true);
        }
    }
    Ok(false)
}
