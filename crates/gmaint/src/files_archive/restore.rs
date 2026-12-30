//! Restores an archived files home through directory handles that stay held.

use std::{
    collections::HashMap,
    io::{self, Read, Seek, SeekFrom},
    path::Path,
};

use gobby_core::files_home::{Cancel, FilesHome, FilesHomeError, Identity, RelPath};
use rustix::fs::fstatvfs;
use sha2::{Digest, Sha256};
use tar::EntryType;

use super::{
    Exact, FilesArchiveError, HomeClaim, MemberGraph, identity, is_within, normalized,
    open_directory, open_root,
};
use crate::hub_backup::integrity::{digest_reader, hex_digest};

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
    /// SHA-256 of the bytes that the check read. Empty for a directory.
    digest: String,
}

/// Restores `archive` into the `files_home` of the claimed Gobby home. Every member is checked
/// before the first write; files become 0600 and directories 0700. A file is published only when
/// its bytes are the checked ones, so an archive that changes meanwhile stops the restore.
/// Two members that the destination takes for one entry, such as names that differ only in letter
/// case, stop it too, before the second replaces the first.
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
    let (members, sha256) = checked_members(&mut archive, options.prefix)?;
    if options
        .expected_sha256
        .is_some_and(|expected| expected != sha256)
    {
        return Err(FilesArchiveError::Hash);
    }
    let needed: u64 = members.iter().map(|member| member.size).sum();
    let space = fstatvfs(&root).map_err(io::Error::from)?;
    if space.f_bavail.saturating_mul(space.f_frsize) < needed {
        return Err(FilesArchiveError::Space);
    }

    let files = FilesHome::hold(files_home)?;
    // The checked directory must be the held one.
    if files.root_identity() != identity(&root)? {
        return Err(FilesHomeError::IdentityChanged.into());
    }
    for member in &members {
        refuse_link(&files, &member.rel, member.is_dir)?;
    }
    let cancel = Cancel::new();
    let mut placed = Placed::default();
    for member in &members {
        if member.is_dir {
            placed.directory(&files, &member.rel)?;
            continue;
        }
        if let Some((parent, _)) = member.rel.as_str().rsplit_once('/') {
            placed.directory(&files, &RelPath::new(parent)?)?;
        }
        // The names differ, so an entry of this restore at this path is an alias.
        placed.check_file(&files, &member.rel)?;
        archive.seek(SeekFrom::Start(member.position))?;
        let source = Checked {
            source: Exact::new(&mut archive, member.size),
            digest: Sha256::new(),
            expected: &member.digest,
        };
        let published = files
            .write_stream(&member.rel, source, member.size, &cancel)
            .map_err(|error| match error {
                FilesHomeError::Io(error) if error.kind() == io::ErrorKind::UnexpectedEof => {
                    FilesArchiveError::Size
                }
                FilesHomeError::Io(error) if error.kind() == io::ErrorKind::InvalidData => {
                    FilesArchiveError::Hash
                }
                error => error.into(),
            })?;
        placed.file(&member.rel, published.identity);
    }
    Ok(())
}

/// What this restore put in place, and the name it used.
#[derive(Default)]
pub(crate) struct Placed(HashMap<Identity, String>);

impl Placed {
    /// Creates or finds the directory `rel` and every directory above it, from the top down. No
    /// other name may already have reached one of them, so an alias stops before anything is
    /// created below it.
    pub(crate) fn directory(
        &mut self,
        files: &FilesHome,
        rel: &RelPath,
    ) -> Result<(), FilesArchiveError> {
        let path = rel.as_str();
        let ends = path.match_indices('/').map(|(end, _)| end);
        for end in ends.chain([path.len()]) {
            let name = &path[..end];
            let step = RelPath::new(name)?;
            files.ensure_dir(&step)?;
            let earlier = self.0.insert(files.dir_identity(&step)?, name.to_owned());
            if earlier.is_some_and(|earlier| earlier != name) {
                return Err(FilesArchiveError::Duplicate);
            }
        }
        Ok(())
    }

    pub(crate) fn check_file(
        &self,
        files: &FilesHome,
        relative: &RelPath,
    ) -> Result<(), FilesArchiveError> {
        if let Ok(existing) = files.open_read(relative)
            && self.0.contains_key(&existing.identity())
        {
            return Err(FilesArchiveError::Duplicate);
        }
        Ok(())
    }

    pub(crate) fn file(&mut self, relative: &RelPath, identity: Identity) {
        self.0.insert(identity, relative.as_str().to_owned());
    }
}

/// Fails on a member's last byte when the bytes are not the checked ones.
struct Checked<'a, R> {
    source: Exact<R>,
    digest: Sha256,
    expected: &'a str,
}

impl<R: Read> Read for Checked<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let read = self.source.read(buffer)?;
        self.digest.update(&buffer[..read]);
        if read > 0
            && self.source.left == 0
            && hex_digest(&self.digest.finalize_reset()) != self.expected
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(read)
    }
}

/// Hashes everything that is read through it.
struct Hashing<R> {
    source: R,
    digest: Sha256,
}

impl<R: Read> Read for Hashing<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let read = self.source.read(buffer)?;
        self.digest.update(&buffer[..read]);
        Ok(read)
    }
}

/// Refuses a link or another kind of entry that already is where `member` goes. The write would
/// replace a link at the member's own path, so only this check can refuse it.
pub(crate) fn refuse_link(
    files: &FilesHome,
    relative: &RelPath,
    directory: bool,
) -> Result<(), FilesArchiveError> {
    let found = if directory {
        files.dir_identity(relative).map(drop)
    } else {
        files.open_read(relative).map(drop)
    };
    match found {
        // A second link to a plain file keeps its bytes: the write replaces only this name.
        Ok(()) | Err(FilesHomeError::HardLinked) => Ok(()),
        Err(FilesHomeError::Io(error)) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// Checks the archive's member graph and digest without restoring files.
pub(crate) fn verify_archive(
    mut archive: impl Read + Seek,
    expected_sha256: &str,
) -> Result<usize, FilesArchiveError> {
    let (members, sha256) = checked_members(&mut archive, "")?;
    if sha256 != expected_sha256 {
        return Err(FilesArchiveError::Hash);
    }
    Ok(members.len())
}

/// Every member below `prefix`, once all of them are known to be safe, and the SHA-256 of the whole
/// archive. Both come from one pass, so they describe the same bytes.
fn checked_members(
    archive: &mut (impl Read + Seek),
    prefix: &str,
) -> Result<(Vec<Member>, String), FilesArchiveError> {
    let length = archive.seek(SeekFrom::End(0))?;
    if length == 0 {
        return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
    }
    archive.rewind()?;
    let prefix = prefix.trim_matches('/');
    let mut graph = MemberGraph::default();
    let mut members = Vec::new();
    let mut archive = tar::Archive::new(Hashing {
        source: archive,
        digest: Sha256::new(),
    });
    for entry in archive.entries()? {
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
        let digest = if is_dir {
            String::new()
        } else {
            digest_reader(&mut entry)?.0
        };
        members.push(Member {
            rel,
            is_dir,
            position,
            size,
            digest,
        });
    }
    graph.finish()?;
    // The hash also covers what follows the last member.
    let mut archive = archive.into_inner();
    io::copy(&mut archive, &mut io::sink())?;
    Ok((members, hex_digest(&archive.digest.finalize())))
}

/// Whether PAX records describe a sparse file, whose stored bytes are not its contents.
pub(crate) fn is_sparse(entry: &mut tar::Entry<'_, impl Read>) -> Result<bool, FilesArchiveError> {
    for extension in entry.pax_extensions()?.into_iter().flatten() {
        if extension?.key_bytes().starts_with(b"GNU.sparse") {
            return Ok(true);
        }
    }
    Ok(false)
}
