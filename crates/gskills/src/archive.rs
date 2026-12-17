//! Dormant archive readers for Skills acquisition.

mod codec;
mod topic_tar;

pub use topic_tar::read_topic_tar;

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Seek, SeekFrom};
use std::ops::Bound::{Excluded, Unbounded};

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use rawzip::{
    CompressionMethod, EntryFlags, MAX_CENTRAL_DIRECTORY_RECORD_SIZE, ReaderAt, ZipArchive,
    ZipArchiveEntryWayfinder,
};

use crate::local::MAX_LOADED_FILE_BYTES;
use crate::parser::{MAX_SKILL_MD_BYTES, ParsedSkill, parse_skill};
use crate::startup::{MAX_SKILL_TOTAL_BYTES, load_companion};

const ENTRY: &str = "SKILL.md";

/// Byte ceilings supplied by the ZIP acquisition caller.
#[derive(Clone, Copy, Debug)]
pub struct ZipLimits {
    /// Maximum size of the complete ZIP source.
    pub compressed_bytes: u64,
    /// Maximum bytes read from all decoded documents and companions in load-all mode.
    pub load_all_decoded_bytes: usize,
}

/// A selected skill document and its UTF-8 companions, keyed relative to the skill root.
#[derive(Debug)]
pub struct ZipSkill {
    pub path: String,
    pub skill: ParsedSkill,
    pub files: BTreeMap<String, String>,
    /// Relative paths under scripts, references and assets, including binary files.
    pub inventory: BTreeMap<String, Vec<String>>,
}

struct Member {
    name: Vec<u8>,
    wayfinder: ZipArchiveEntryWayfinder,
    offset: u64,
    flags: EntryFlags,
    method: CompressionMethod,
    crc: u32,
}

struct Node {
    order: usize,
    file: Option<Member>,
}

#[derive(Default)]
struct Directory {
    nodes: BTreeMap<String, Node>,
    offsets: BTreeSet<u64>,
}

impl Directory {
    fn read(archive: &ZipArchive<impl ReaderAt>, buffer: &mut [u8]) -> Result<Self, DomainError> {
        let mut records = archive.entries(buffer);
        let mut directory = Self::default();
        let mut order = 0;
        while let Some(record) = records
            .next_entry()
            .map_err(|_| invalid("Invalid ZIP directory"))?
        {
            let file_path = record.file_path();
            let raw_name = file_path.as_ref();
            let flags = record.flags();
            let name = decode_name(raw_name, flags.is_utf8())?;
            let path = normalize(&name)?;
            let offset = record.local_header_offset();
            directory.offsets.insert(offset);
            let file = (!name.ends_with('/')).then(|| Member {
                name: raw_name.to_vec(),
                wayfinder: record.wayfinder(),
                offset,
                flags,
                method: record.compression_method(),
                crc: record.crc32(),
            });
            directory.insert(path, file, order)?;
            order += 1;
        }
        Ok(directory)
    }

    fn insert(
        &mut self,
        path: String,
        file: Option<Member>,
        order: usize,
    ) -> Result<(), DomainError> {
        let conflict = || invalid("Conflicting ZIP file and directory");
        if path.is_empty() {
            return if file.is_some() {
                Err(conflict())
            } else {
                Ok(())
            };
        }
        if (file.is_some() && self.is_directory(&path))
            || (file.is_none() && self.file(&path).is_some())
            || path
                .match_indices('/')
                .any(|(index, _)| self.file(&path[..index]).is_some())
        {
            return Err(conflict());
        }
        // A later payload overwrites a file while preserving when the path first appeared.
        self.nodes
            .entry(path)
            .or_insert(Node { order, file: None })
            .file = file;
        Ok(())
    }

    fn file(&self, path: &str) -> Option<&Member> {
        self.nodes.get(path)?.file.as_ref()
    }

    fn descendants<'a>(&'a self, root: &str) -> impl Iterator<Item = (&'a str, &'a Node)> {
        let prefix = directory_prefix(root);
        self.nodes
            .range(prefix.clone()..)
            .map_while(move |(path, node)| Some((path.strip_prefix(&prefix)?, node)))
    }

    fn is_directory(&self, path: &str) -> bool {
        path.is_empty()
            || self.nodes.get(path).is_some_and(|node| node.file.is_none())
            || self.descendants(path).next().is_some()
    }

    fn children<'a>(&'a self, root: &str) -> Vec<&'a str> {
        let mut discovered = BTreeMap::new();
        for (path, node) in self.descendants(root) {
            let child = match path.split_once('/') {
                Some((child, _)) => child,
                None if node.file.is_none() => path,
                None => continue,
            };
            let order = discovered.entry(child).or_insert(node.order);
            *order = (*order).min(node.order);
        }
        let mut children: Vec<_> = discovered.into_iter().collect();
        children.sort_by_key(|&(_, order)| order);
        children.into_iter().map(|(child, _)| child).collect()
    }
}

struct SnapshotReader<'a, R> {
    archive: ZipArchive<R>,
    directory: &'a Directory,
    buffer: Vec<u8>,
    remaining_decoded: Option<usize>,
}

/// Read selected skill snapshots without publishing any files.
/// The seekable source must remain stable for the duration of the read.
///
/// Activation prerequisite: before any handler calls this reader, enforce a configured
/// archive input size limit upstream and a configured cumulative load-all output budget.
/// Budget exhaustion must return typed Validation with no partial result.
pub fn read_zip(
    mut source: impl Read + Seek,
    internal_path: Option<&str>,
    load_all: bool,
    limits: ZipLimits,
) -> Result<Vec<ZipSkill>, DomainError> {
    let size = source
        .seek(SeekFrom::End(0))
        .map_err(|_| invalid("Could not determine ZIP archive size"))?;
    if size > limits.compressed_bytes {
        return Err(invalid("ZIP archive exceeds the compressed input limit"));
    }
    let mut buffer = vec![0; MAX_CENTRAL_DIRECTORY_RECORD_SIZE];
    let archive = ZipArchive::from_seekable(source, &mut buffer)
        .map_err(|_| invalid("Invalid ZIP archive"))?;
    let directory = Directory::read(&archive, &mut buffer)?;
    let mut reader = SnapshotReader {
        archive,
        directory: &directory,
        buffer,
        remaining_decoded: load_all.then_some(limits.load_all_decoded_bytes),
    };

    let requested = internal_path
        .filter(|path| !path.is_empty())
        .map(normalize)
        .transpose()?;
    if load_all {
        let root = requested.as_deref().unwrap_or("");
        if !directory.is_directory(root) {
            return Err(invalid("ZIP skill directory not found"));
        }
        let prefix = directory_prefix(root);
        let mut snapshots = Vec::new();
        for child in directory.children(root) {
            let child = format!("{prefix}{child}");
            if let Some(snapshot) = reader.read_skill(&entry_at(&child), Some(&child), true)? {
                snapshots.push(snapshot);
            }
        }
        return Ok(snapshots);
    }

    let (path, root) = if let Some(requested) = requested {
        if directory.file(&requested).is_some() {
            (requested, None)
        } else {
            (entry_at(&requested), Some(requested))
        }
    } else {
        let root = if directory.file(ENTRY).is_some() {
            ""
        } else {
            directory
                .children("")
                .into_iter()
                .find(|child| directory.file(&entry_at(child)).is_some())
                .unwrap_or("")
        };
        (entry_at(root), Some(root.to_owned()))
    };
    let snapshot = reader
        .read_skill(&path, root.as_deref(), false)?
        .ok_or_else(|| invalid("ZIP skill document not found"))?;
    Ok(vec![snapshot])
}

impl<R: ReaderAt> SnapshotReader<'_, R> {
    fn read_skill(
        &mut self,
        path: &str,
        root: Option<&str>,
        load_all: bool,
    ) -> Result<Option<ZipSkill>, DomainError> {
        let Some(entry) = self.directory.file(path) else {
            return Ok(None);
        };
        let document = match self.read_member(entry, MAX_SKILL_MD_BYTES, false)? {
            codec::Output::Bytes(bytes) => bytes,
            codec::Output::TooLarge if load_all => return Ok(None),
            _ => return Err(invalid("ZIP skill document exceeds the content limit")),
        };
        let skill = match parse_skill(&document) {
            Ok(skill) => skill,
            Err(_) if load_all => return Ok(None),
            Err(_) => return Err(invalid("Invalid ZIP skill document")),
        };
        if load_all && root.and_then(|root| root.rsplit('/').next()) != Some(skill.name.as_str()) {
            return Ok(None);
        }
        let mut snapshot = ZipSkill {
            path: path.to_owned(),
            skill,
            files: BTreeMap::new(),
            inventory: BTreeMap::new(),
        };
        if let Some(root) = root
            && !self.read_companions(root, &mut snapshot)?
        {
            if load_all {
                return Ok(None);
            }
            return Err(invalid("ZIP skill files exceed the content limit"));
        }
        Ok(Some(snapshot))
    }

    fn read_companions(
        &mut self,
        root: &str,
        snapshot: &mut ZipSkill,
    ) -> Result<bool, DomainError> {
        let mut total = snapshot.skill.body.len();
        for (relative, node) in self.directory.descendants(root) {
            let Some(entry) = &node.file else { continue };
            if let Some((kind @ ("scripts" | "references" | "assets"), _)) =
                relative.split_once('/')
            {
                snapshot
                    .inventory
                    .entry(kind.to_owned())
                    .or_default()
                    .push(relative.to_owned());
            }
            if !load_companion(relative) {
                continue;
            }
            let content = match self.read_member(entry, MAX_LOADED_FILE_BYTES, true)? {
                codec::Output::Bytes(bytes) => bytes,
                codec::Output::Binary => continue,
                codec::Output::TooLarge => return Ok(false),
            };
            if total.saturating_add(content.len()) > MAX_SKILL_TOTAL_BYTES {
                return Ok(false);
            }
            if let Ok(content) = String::from_utf8(content)
                && !content.contains('\0')
            {
                total += content.len();
                snapshot.files.insert(relative.to_owned(), content);
            }
        }
        Ok(true)
    }

    fn read_member(
        &mut self,
        member: &Member,
        limit: usize,
        probe_binary: bool,
    ) -> Result<codec::Output, DomainError> {
        let entry = self
            .archive
            .get_entry(member.wayfinder)
            .map_err(|_| invalid("Invalid ZIP local header"))?;
        let central_offset = self.archive.directory_offset();
        let boundary = self
            .directory
            .offsets
            .range((Excluded(member.offset), Unbounded))
            .next()
            .copied()
            .unwrap_or(central_offset)
            .min(central_offset);
        if entry.compressed_data_range().1 > boundary {
            return Err(invalid("Overlapping ZIP member"));
        }
        let local = entry
            .local_header(&mut self.buffer)
            .map_err(|_| invalid("Invalid ZIP local header"))?;
        if local.file_path().as_ref() != member.name
            || local.compression_method() != member.method
            || local.flags().bits() != member.flags.bits()
        {
            return Err(invalid("ZIP local header disagrees with directory"));
        }
        if member.flags.is_encrypted()
            || member.flags.has_strong_encryption()
            || member.flags.is_masked()
        {
            return Err(invalid("Encrypted ZIP member"));
        }
        codec::decode(
            entry.reader(),
            member,
            limit,
            probe_binary,
            &mut self.remaining_decoded,
        )
    }
}

fn decode_name(bytes: &[u8], utf8: bool) -> Result<String, DomainError> {
    if utf8 {
        return String::from_utf8(bytes.to_vec())
            .map_err(|_| invalid("Invalid UTF-8 ZIP member name"));
    }
    // ZIP's default character set when the UTF-8 flag is absent is IBM code page 437.
    const CP437: [char; 128] = [
        'Ç', 'ü', 'é', 'â', 'ä', 'à', 'å', 'ç', 'ê', 'ë', 'è', 'ï', 'î', 'ì', 'Ä', 'Å', 'É', 'æ',
        'Æ', 'ô', 'ö', 'ò', 'û', 'ù', 'ÿ', 'Ö', 'Ü', '¢', '£', '¥', '₧', 'ƒ', 'á', 'í', 'ó', 'ú',
        'ñ', 'Ñ', 'ª', 'º', '¿', '⌐', '¬', '½', '¼', '¡', '«', '»', '░', '▒', '▓', '│', '┤', '╡',
        '╢', '╖', '╕', '╣', '║', '╗', '╝', '╜', '╛', '┐', '└', '┴', '┬', '├', '─', '┼', '╞', '╟',
        '╚', '╔', '╩', '╦', '╠', '═', '╬', '╧', '╨', '╤', '╥', '╙', '╘', '╒', '╓', '╫', '╪', '┘',
        '┌', '█', '▄', '▌', '▐', '▀', 'α', 'ß', 'Γ', 'π', 'Σ', 'σ', 'µ', 'τ', 'Φ', 'Θ', 'Ω', 'δ',
        '∞', 'φ', 'ε', '∩', '≡', '±', '≥', '≤', '⌠', '⌡', '÷', '≈', '°', '∙', '·', '√', 'ⁿ', '²',
        '■', '\u{a0}',
    ];
    Ok(bytes
        .iter()
        .map(|&byte| {
            if byte.is_ascii() {
                char::from(byte)
            } else {
                CP437[usize::from(byte - 128)]
            }
        })
        .collect())
}

fn normalize(path: &str) -> Result<String, DomainError> {
    let outside = || invalid("ZIP member path escapes the archive root");
    // Archive paths use Unix separators. Colon and backslash can be literal filename bytes.
    if path.starts_with('/') || path.contains('\0') {
        return Err(outside());
    }
    let mut parts = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop().ok_or_else(outside)?;
            }
            _ => parts.push(part),
        }
    }
    Ok(parts.join("/"))
}

fn directory_prefix(root: &str) -> String {
    if root.is_empty() {
        String::new()
    } else {
        format!("{root}/")
    }
}

fn entry_at(root: &str) -> String {
    format!("{}{ENTRY}", directory_prefix(root))
}

fn invalid(message: &'static str) -> DomainError {
    DomainError::new(DomainErrorClass::Validation, message)
}
