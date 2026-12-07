//! Pool-free transcript readers and session transcript references.

use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::{gzip_seek::GzipReader, reader::universal_line};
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

/// Yield nonempty LF-separated lines from the end, retaining carriage returns.
pub fn reverse_lines(
    mut file: impl Read + Seek,
) -> io::Result<impl Iterator<Item = io::Result<Vec<u8>>>> {
    let mut position = file.seek(SeekFrom::End(0))?;
    let mut block = vec![0; REVERSE_BLOCK_BYTES];
    let mut end = 0;
    let mut reversed = Vec::new();
    Ok(std::iter::from_fn(move || {
        loop {
            if let Some(newline) = block[..end].iter().rposition(|&byte| byte == b'\n') {
                reversed.extend(block[newline + 1..end].iter().rev());
                end = newline;
                if !reversed.is_empty() {
                    reversed.reverse();
                    return Some(Ok(std::mem::take(&mut reversed)));
                }
                continue;
            }
            reversed.extend(block[..end].iter().rev());
            end = 0;
            if position == 0 {
                return (!reversed.is_empty()).then(|| {
                    reversed.reverse();
                    Ok(std::mem::take(&mut reversed))
                });
            }
            let size = position.min(REVERSE_BLOCK_BYTES as u64) as usize;
            position -= size as u64;
            if let Err(error) = file
                .seek(SeekFrom::Start(position))
                .and_then(|_| file.read_exact(&mut block[..size]))
            {
                position = 0;
                reversed.clear();
                return Some(Err(error));
            }
            end = size;
        }
    }))
}

/// Read all remaining bytes and decode them as strict UTF-8.
pub fn read_transcript(mut file: impl Read) -> Result<TranscriptRead, RawReadError> {
    let mut data = Vec::new();
    file.read_to_end(&mut data)
        .map_err(RawReadError::Unreadable)?;
    split_transcript(&data, 0, Vec::new())
}

/// Read the suffix when the supplied handle still matches the saved snapshot.
pub fn read_transcript_suffix(
    mut file: impl Read + Seek,
    snapshot: &EvidenceSnapshot,
) -> Result<Option<TranscriptRead>, RawReadError> {
    let (Ok(watermark), Ok(tail_len)) = (
        u64::try_from(snapshot.watermark),
        usize::try_from(snapshot.tail_len),
    ) else {
        return Ok(None);
    };
    if tail_len > TAIL_CHECK_BYTES || tail_len as u64 > watermark {
        return Ok(None);
    }
    if file
        .seek(SeekFrom::End(0))
        .map_or(true, |size| size < watermark)
        || file
            .seek(SeekFrom::Start(watermark - tail_len as u64))
            .is_err()
    {
        return Ok(None);
    }
    let mut tail = vec![0; tail_len];
    if file.read_exact(&mut tail).is_err()
        || format!("{:x}", Sha256::digest(&tail)) != snapshot.tail_sha256
    {
        return Ok(None);
    }
    let mut data = Vec::new();
    if file.read_to_end(&mut data).is_err() {
        return Ok(None);
    }
    split_transcript(&data, watermark, tail).map(Some)
}

fn split_transcript(
    data: &[u8],
    offset: u64,
    mut tail: Vec<u8>,
) -> Result<TranscriptRead, RawReadError> {
    let mut text = std::str::from_utf8(data).map_err(RawReadError::Decode)?;
    let mut lines = Vec::new();
    while !text.is_empty() {
        let end = text.find(['\r', '\n']).map_or(text.len(), |position| {
            position
                + if text[position..].starts_with("\r\n") {
                    2
                } else {
                    1
                }
        });
        let (line, rest) = text.split_at(end);
        lines.push(line.to_owned());
        text = rest;
    }
    let boundary = data
        .iter()
        .rposition(|&byte| byte == b'\n')
        .map_or(0, |position| position + 1);
    let appended = &data[boundary.saturating_sub(TAIL_CHECK_BYTES)..boundary];
    let keep_prior = TAIL_CHECK_BYTES - appended.len();
    tail.drain(..tail.len().saturating_sub(keep_prior));
    tail.extend_from_slice(appended);
    Ok(TranscriptRead {
        lines,
        watermark: offset + boundary as u64,
        has_partial_tail: boundary < data.len(),
        tail,
    })
}

/// Stream gzip text with lossy UTF-8 and normalized line terminators.
pub fn archive_lines(file: impl Read) -> impl Iterator<Item = Result<String, RawReadError>> {
    let mut input = BufReader::new(GzipReader::new(BufReader::new(ArchiveInput(file))));
    let mut bytes = Vec::new();
    let mut done = false;
    std::iter::from_fn(move || {
        if done {
            return None;
        }
        match universal_line(&mut input, &mut bytes) {
            Ok(true) => Some(Ok(String::from_utf8_lossy(&bytes).into_owned())),
            Ok(false) => {
                done = true;
                None
            }
            Err(error) => {
                done = true;
                let error = match error.downcast::<ArchiveInputError>() {
                    Ok(ArchiveInputError(error)) => RawReadError::Unreadable(error),
                    Err(error) => RawReadError::Decompression(error),
                };
                Some(Err(error))
            }
        }
    })
}

struct ArchiveInput<R>(R);

// Preserve the distinction between a read failure and a malformed gzip stream.
#[derive(Debug, thiserror::Error)]
#[error(transparent)]
struct ArchiveInputError(io::Error);

impl<R: Read> Read for ArchiveInput<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        loop {
            match self.0.read(buffer) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                result => {
                    return result.map_err(|error| io::Error::other(ArchiveInputError(error)));
                }
            }
        }
    }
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
