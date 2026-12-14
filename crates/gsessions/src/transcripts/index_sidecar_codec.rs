use std::fs::Metadata;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use gobby_core::json::{COMPACT, Json, dumps};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::index::{TranscriptIndex, file_identity, mtime_ns};
use super::parser::CliFormat;
use super::paths::absolute_path;
use super::raw_read::TranscriptFile;

const SCHEMA_VERSION: u32 = 6;
const SOURCE_WINDOW_BYTES: u64 = 4096;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Identity {
    pub(super) schema_version: u32,
    source_path: PathBuf,
    source_device: u64,
    source_inode: u64,
    source_head_sha256: String,
    source_boundary_sha256: String,
    pub(super) generation: String,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Payload {
    #[serde(flatten)]
    pub(super) identity: Identity,
    pub(super) source_prefix_sha256: Option<String>,
    #[serde(flatten)]
    pub(super) index: TranscriptIndex,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Checkpoint {
    #[serde(flatten)]
    pub(super) identity: Identity,
    source: String,
    session_id: String,
    seek_mode: String,
    mtime_ns: i64,
    pub(super) size: u64,
    next_parser_index: usize,
    pub(super) groups: usize,
    pub(super) parsed_boundaries: usize,
    pub(super) journal_size: u64,
}

pub(super) fn sidecar_path(path: &Path, cache: &Path) -> io::Result<PathBuf> {
    let path = absolute_path(path)?;
    let key = digest(path.as_os_str().as_encoded_bytes());
    Ok(cache.join(format!("{key}.gobby-index.json")))
}

pub(super) fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

pub(super) fn encoding(value: &impl Serialize) -> io::Result<Vec<u8>> {
    let value = serde_json::to_value(value).map_err(invalid_data)?;
    dumps(&Json::from(&value), COMPACT)
        .map(String::into_bytes)
        .map_err(|error| invalid_data(format!("transcript index JSON encoding failed: {error:?}")))
}

pub(super) fn invalid_data(
    error: impl Into<Box<dyn std::error::Error + Send + Sync>>,
) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

impl Identity {
    pub(super) fn capture(
        source: TranscriptFile<'_>,
        size: u64,
        generation: String,
    ) -> io::Result<Self> {
        let mut file = source.open()?;
        let metadata = file.metadata()?;
        if size > metadata.len() {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        let mut buffer = [0; SOURCE_WINDOW_BYTES as usize];
        let width = size.min(SOURCE_WINDOW_BYTES) as usize;
        file.read_exact(&mut buffer[..width])?;
        let source_head_sha256 = digest(&buffer[..width]);
        file.seek(SeekFrom::Start(size - width as u64))?;
        file.read_exact(&mut buffer[..width])?;
        let source_boundary_sha256 = digest(&buffer[..width]);
        let (source_device, source_inode) = file_identity(&metadata);
        Ok(Self {
            schema_version: SCHEMA_VERSION,
            source_path: absolute_path(source.path)?,
            source_device,
            source_inode,
            source_head_sha256,
            source_boundary_sha256,
            generation,
        })
    }
}

impl Payload {
    pub(super) fn checkpoint(&self, journal_size: u64) -> Checkpoint {
        Checkpoint {
            identity: self.identity.clone(),
            source: self.index.source.clone(),
            session_id: self.index.session_id.clone(),
            seek_mode: self.index.seek_mode.clone(),
            mtime_ns: self.index.mtime_ns,
            size: self.index.size,
            next_parser_index: self.index.next_parser_index,
            groups: self.index.boundaries.len(),
            parsed_boundaries: self.index.parsed_boundaries.len(),
            journal_size,
        }
    }

    pub(super) fn matches_snapshot(
        &self,
        file: TranscriptFile<'_>,
        metadata: &Metadata,
        format: CliFormat,
        session_id: &str,
        allow_append: bool,
    ) -> io::Result<bool> {
        let index = &self.index;
        let expected_seek = if super::reader::is_archive(file.path) {
            "gzip-block"
        } else {
            "byte"
        };
        if self.identity.schema_version != SCHEMA_VERSION
            || self.identity.generation.is_empty()
            || index.source != format.name()
            || index.session_id != session_id
            || index.seek_mode != expected_seek
            || index.size > metadata.len()
            || index.mtime_ns > mtime_ns(metadata)?
            || ((index.size != metadata.len() || index.mtime_ns != mtime_ns(metadata)?)
                && !(allow_append && expected_seek == "byte"))
            || (expected_seek == "gzip-block") != index.logical_size.is_some()
            || !valid_layout(index)
        {
            return Ok(false);
        }
        let same_source =
            Identity::capture(file, index.size, self.identity.generation.clone())? == self.identity;
        let file_id = file_identity(metadata);
        Ok(same_source && file_id == (self.identity.source_device, self.identity.source_inode))
    }
}

impl Checkpoint {
    pub(super) fn matches_payload(&self, payload: &Payload) -> bool {
        let index = &payload.index;
        self.identity == payload.identity
            && self.source == index.source
            && self.session_id == index.session_id
            && self.seek_mode == index.seek_mode
            && self.mtime_ns == index.mtime_ns
            && self.size == index.size
            && self.next_parser_index == index.next_parser_index
            && self.groups == index.boundaries.len()
            && self.parsed_boundaries == index.parsed_boundaries.len()
    }
}

fn valid_layout(index: &TranscriptIndex) -> bool {
    let size = index.seek_size();
    let valid_group = index
        .boundaries
        .iter()
        .enumerate()
        .all(|(group, boundary)| {
            boundary.group_index == group
                && boundary.byte_start < size
                && boundary.raw_line_start < index.next_raw_line_no
                && boundary.parsed_index_start < index.next_parser_index
        });
    let valid_parsed = index.parsed_boundaries.iter().all(|boundary| {
        boundary.byte_start < size
            && boundary.raw_line_start < index.next_raw_line_no
            && boundary.message_index_start <= index.parsed_message_count
    });
    index.total_groups == index.boundaries.len()
        && valid_group
        && valid_parsed
        && index.boundaries.windows(2).all(|pair| {
            pair[0].byte_start <= pair[1].byte_start
                && pair[0].parsed_index_start < pair[1].parsed_index_start
        })
        && index.parsed_boundaries.windows(2).all(|pair| {
            pair[0].byte_start < pair[1].byte_start
                && pair[0].message_index_start < pair[1].message_index_start
        })
        && index
            .post_pass_adjustments
            .iter()
            .all(|adjustment| adjustment.group_index < index.total_groups)
}

pub(super) fn source_prefix(file: TranscriptFile<'_>, size: u64) -> io::Result<String> {
    let mut reader = file.open()?.take(size);
    let mut hash = Sha256::new();
    let mut buffer = [0; 65_536];
    loop {
        let count = reader.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count]);
    }
    if reader.limit() != 0 {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(format!("{:x}", hash.finalize()))
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
