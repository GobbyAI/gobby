//! Pool-free transcript readers and session transcript references.

use std::fs::File;
use std::io::{self, Read, Seek};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use uuid::Uuid;

use crate::model::SessionRow;

pub const REVERSE_BLOCK_BYTES: usize = 65_536;
pub const TAIL_CHECK_BYTES: usize = 65_536;

#[derive(Debug)]
pub struct TranscriptRead {
    pub lines: Vec<String>,
    pub watermark: u64,
    pub has_partial_tail: bool,
    pub tail: Vec<u8>,
}

#[derive(Debug)]
pub struct EvidenceSnapshot {
    pub watermark: i64,
    pub tail_len: i64,
    pub tail_sha256: String,
}

#[derive(Debug)]
pub enum RawReadError {
    Unreadable(io::Error),
    Decode(std::str::Utf8Error),
    Decompression(io::Error),
}

pub fn reverse_lines(
    _file: impl Read + Seek,
) -> io::Result<impl Iterator<Item = io::Result<Vec<u8>>>> {
    Err::<std::iter::Empty<_>, _>(unsupported())
}

pub fn read_transcript(_file: impl Read) -> Result<TranscriptRead, RawReadError> {
    Err(RawReadError::Unreadable(unsupported()))
}

pub fn read_transcript_suffix(
    _file: impl Read + Seek,
    _snapshot: &EvidenceSnapshot,
) -> Result<Option<TranscriptRead>, RawReadError> {
    Ok(None)
}

pub fn archive_lines(_file: impl Read) -> impl Iterator<Item = Result<String, RawReadError>> {
    std::iter::empty()
}

pub struct TranscriptRoots<'a> {
    pub transcript_roots: &'a [PathBuf],
    pub archive_dir: &'a Path,
}

#[derive(Debug)]
pub struct TranscriptReference {
    pub primary: PathBuf,
    pub supplementals: Vec<PathBuf>,
    pub archive_candidate: Option<PathBuf>,
    pub archive_mtime: Option<SystemTime>,
    pub local_machine_id: Uuid,
}

#[derive(Debug)]
pub enum TranscriptReferenceError {
    NoTranscript,
    OutsideRoots,
    ForeignMachine,
    Missing,
    Unreadable(io::Error),
}

impl TranscriptReference {
    pub fn from_session_row(
        _row: &SessionRow,
        _local_machine_id: Uuid,
        _roots: &TranscriptRoots<'_>,
    ) -> Result<Self, TranscriptReferenceError> {
        Err(TranscriptReferenceError::Unreadable(unsupported()))
    }

    pub fn open_primary(&self) -> Result<File, TranscriptReferenceError> {
        Err(TranscriptReferenceError::Unreadable(unsupported()))
    }

    pub fn open_archive(&self) -> Result<File, TranscriptReferenceError> {
        Err(TranscriptReferenceError::Unreadable(unsupported()))
    }
}

fn unsupported() -> io::Error {
    io::Error::from(io::ErrorKind::Unsupported)
}
