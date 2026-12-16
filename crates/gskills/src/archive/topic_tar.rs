use std::{
    collections::{BTreeMap, BTreeSet},
    io::Read,
};

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::tar::{TarCompletion, TarError, TarMember, read_gzip_tar};

const MAX_COMPRESSED: usize = 10 * 1024 * 1024;
const MAX_DECODED: u64 = 64 * 1024 * 1024;
const MAX_MEMBERS: usize = 512;
const MAX_EXPANDED: u64 = 40 * 1024 * 1024;
const MIN_RATIO_BYTES: u64 = 1024 * 1024;
const MAX_RATIO: u64 = 100;
const MAX_SKILL_DOCUMENT: u64 = 256 * 1024;
// A member's parent prefixes are each kept as a separate string, so path bytes grow with
// length times depth. Capping the normalized path at 1,024 bytes and 32 components holds
// all retained path text to at most MAX_MEMBERS * 32 * 1,024 bytes (16 MiB), whatever
// names a GNU or PAX extended header supplies, well above real repository layouts.
const MAX_PATH_BYTES: usize = 1024;
const MAX_PATH_COMPONENTS: usize = 32;

struct InvalidArchive(&'static str);

impl From<TarError> for InvalidArchive {
    fn from(error: TarError) -> Self {
        match error {
            TarError::DecodedLimit => Self("archive decoded stream cap exceeded"),
            _ => Self("invalid GitHub Topic archive"),
        }
    }
}

impl From<InvalidArchive> for DomainError {
    fn from(error: InvalidArchive) -> Self {
        Self::new(DomainErrorClass::Validation, error.0)
    }
}

#[derive(Default)]
struct Selection {
    root: Option<String>,
    members: usize,
    expanded: u64,
    directories: BTreeSet<String>,
    files: BTreeMap<String, Vec<u8>>,
}

impl Selection {
    fn visit(
        &mut self,
        member: TarMember,
        body: &mut dyn Read,
        skill_path: &[&str],
        compressed_size: u64,
    ) -> Result<(), InvalidArchive> {
        self.members += 1;
        if self.members > MAX_MEMBERS {
            return Err(InvalidArchive("archive member cap exceeded"));
        }
        let is_directory = match member.kind {
            b'5' => true,
            b'0' | b'\0' | b'7' => false,
            _ => return Err(InvalidArchive("archive contains unsupported member type")),
        };
        if !is_directory {
            self.expanded = self.expanded.saturating_add(member.size);
            if self.expanded > MAX_EXPANDED {
                return Err(InvalidArchive("archive expansion cap exceeded"));
            }
            if self.expanded > MIN_RATIO_BYTES && self.expanded > compressed_size * MAX_RATIO {
                return Err(InvalidArchive("archive expansion ratio exceeded"));
            }
        }

        let parts = safe_path(&member.name)?;
        let Some((root, entry)) = parts.split_first() else {
            return Err(InvalidArchive("unsafe archive path"));
        };
        match &self.root {
            Some(known) if known.as_str() != *root => {
                return Err(InvalidArchive("archive root is ambiguous"));
            }
            None => self.root = Some((*root).to_owned()),
            _ => {}
        }
        let Some(relative) = entry.strip_prefix(skill_path) else {
            return Ok(());
        };
        let Some((name, parents)) = relative.split_last() else {
            return Ok(());
        };
        if !is_directory && *name == "SKILL.md" && member.size > MAX_SKILL_DOCUMENT {
            return Err(InvalidArchive("SKILL.md size cap exceeded"));
        }

        for length in 1..=parents.len() {
            self.add_directory(parents[..length].join("/"))?;
        }
        let path = relative.join("/");
        if is_directory {
            return self.add_directory(path);
        }
        if self.directories.contains(&path) {
            return Err(InvalidArchive("archive member conflicts with a directory"));
        }
        let mut bytes = Vec::new();
        body.read_to_end(&mut bytes)
            .map_err(|_| InvalidArchive("invalid GitHub Topic archive"))?;
        if bytes.len() as u64 != member.size {
            return Err(InvalidArchive("invalid GitHub Topic archive"));
        }
        self.files.insert(path, bytes);
        Ok(())
    }

    fn add_directory(&mut self, path: String) -> Result<(), InvalidArchive> {
        if self.files.contains_key(&path) {
            return Err(InvalidArchive("archive directory conflicts with a member"));
        }
        self.directories.insert(path);
        Ok(())
    }
}

/// Return the files under the selected GitHub Topic skill directory.
/// Files become available to the caller only after validating the complete archive.
pub fn read_topic_tar(
    compressed: &[u8],
    skill_path: &str,
) -> Result<BTreeMap<String, Vec<u8>>, DomainError> {
    if compressed.len() > MAX_COMPRESSED {
        return Err(InvalidArchive("archive compressed size cap exceeded").into());
    }
    let skill_path = safe_path(skill_path)?;
    let mut selection = Selection::default();
    read_gzip_tar(
        compressed,
        TarCompletion::Bounded {
            decoded_limit: MAX_DECODED,
        },
        |member, body| selection.visit(member, body, &skill_path, compressed.len() as u64),
    )?;
    if selection.root.is_none() {
        return Err(InvalidArchive("archive root is ambiguous").into());
    }
    if !selection.files.contains_key("SKILL.md") {
        return Err(DomainError::new(
            DomainErrorClass::Missing,
            "item_unavailable",
        ));
    }
    Ok(selection.files)
}

fn safe_path(path: &str) -> Result<Vec<&str>, InvalidArchive> {
    if path.starts_with('/') || path.contains('\0') {
        return Err(InvalidArchive("unsafe archive path"));
    }
    let mut parts = Vec::new();
    let mut normalized = 0;
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => return Err(InvalidArchive("unsafe archive path")),
            part if cfg!(windows) && part.contains(['\\', ':']) => {
                return Err(InvalidArchive("unsafe archive path"));
            }
            part => {
                // Joined length, counting a separator before every component but the first.
                normalized += part.len() + usize::from(!parts.is_empty());
                if parts.len() == MAX_PATH_COMPONENTS || normalized > MAX_PATH_BYTES {
                    return Err(InvalidArchive("archive path cap exceeded"));
                }
                parts.push(part);
            }
        }
    }
    Ok(parts)
}
