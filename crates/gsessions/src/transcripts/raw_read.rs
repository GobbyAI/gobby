//! Pool-free transcript readers and session transcript references.

use std::fs::{self, File, Metadata};
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::{gzip_seek::GzipReader, paths::find_supplemental_transcripts, reader::universal_line};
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

/// A recorded transcript that resolved inside a transcript root.
struct ConfinedPrimary {
    path: PathBuf,
    roots: Vec<PathBuf>,
}

impl ConfinedPrimary {
    fn new(path: PathBuf, roots: &[PathBuf]) -> Result<Self, TranscriptReferenceError> {
        let roots = roots
            .iter()
            .filter_map(|root| root.canonicalize().ok())
            .collect();
        let confined = Self { path, roots };
        confined.confine(&confined.path)?;
        Ok(confined)
    }

    fn confine(&self, path: &Path) -> Result<(), TranscriptReferenceError> {
        let resolved = resolve_path(path)?;
        if self.roots.iter().any(|root| resolved.starts_with(root)) {
            Ok(())
        } else {
            Err(TranscriptReferenceError::OutsideRoots)
        }
    }

    /// The primary's supplementals, each confined to the same roots. Discovery reads the
    /// primary, so it starts only from a confined one.
    fn supplementals(&self, source: &str) -> Result<Vec<PathBuf>, TranscriptReferenceError> {
        let supplementals = find_supplemental_transcripts(source, &self.path);
        for path in &supplementals {
            self.confine(path)?;
        }
        Ok(supplementals)
    }
}

impl TranscriptReference {
    /// Resolve a session's recorded transcript for this machine.
    ///
    /// Ownership is checked before any filesystem access. The recorded path and its
    /// supplementals must resolve inside a transcript root. The archive candidate is
    /// the session's own file in the archive directory. Falling back to discovery or
    /// the archive when the recorded path is absent stays with the caller.
    pub fn from_session_row(
        row: &SessionRow,
        local_machine_id: Uuid,
        roots: &TranscriptRoots<'_>,
    ) -> Result<Self, TranscriptReferenceError> {
        if local_machine_id.is_nil() || row.machine_id != local_machine_id {
            return Err(TranscriptReferenceError::ForeignMachine);
        }
        let primary = match row.transcript_path.as_deref() {
            Some(path) if !path.is_empty() => PathBuf::from(path),
            _ => return Err(TranscriptReferenceError::NoTranscript),
        };
        let confined = ConfinedPrimary::new(primary, roots.transcript_roots)?;
        let supplementals = confined.supplementals(&row.source)?;
        let primary = confined.path;
        let archive_candidate =
            archive_file_name(&row.external_id).map(|name| roots.archive_dir.join(name));
        let archive_mtime = match archive_candidate.as_deref().map(std::fs::symlink_metadata) {
            Some(Ok(metadata)) if metadata.is_file() => Some(
                metadata
                    .modified()
                    .map_err(TranscriptReferenceError::Unreadable)?,
            ),
            Some(Err(error)) if error.kind() != io::ErrorKind::NotFound => {
                return Err(TranscriptReferenceError::Unreadable(error));
            }
            _ => None,
        };
        Ok(Self {
            primary,
            supplementals,
            archive_candidate,
            archive_mtime,
            local_machine_id,
        })
    }

    pub fn open_primary(&self) -> Result<File, TranscriptReferenceError> {
        open_regular(&self.primary)
    }

    pub fn open_archive(&self) -> Result<File, TranscriptReferenceError> {
        self.archive_candidate
            .as_deref()
            .map_or(Err(TranscriptReferenceError::Missing), open_regular)
    }
}

/// Resolve links in `path`. An absent entry resolves through its parent; a
/// dangling link is refused because its target cannot be confined.
fn resolve_path(path: &Path) -> Result<PathBuf, TranscriptReferenceError> {
    let error = match path.canonicalize() {
        Ok(resolved) => return Ok(resolved),
        Err(error) => error,
    };
    if error.kind() != io::ErrorKind::NotFound {
        return Err(TranscriptReferenceError::Unreadable(error));
    }
    if path.symlink_metadata().is_ok() {
        return Err(TranscriptReferenceError::OutsideRoots);
    }
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(TranscriptReferenceError::OutsideRoots);
    };
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    match parent.canonicalize() {
        Ok(resolved) => Ok(resolved.join(name)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            Err(TranscriptReferenceError::Missing)
        }
        Err(error) => Err(TranscriptReferenceError::Unreadable(error)),
    }
}

/// The archive file name for a session, when its external id names one file.
pub(crate) fn archive_file_name(external_id: &str) -> Option<String> {
    let admitted =
        !matches!(external_id, "" | "." | "..") && !external_id.contains(['/', '\\', '\0']);
    admitted.then(|| format!("{external_id}.jsonl.gz"))
}

/// Inspect presence without following a final symlink or requiring read access.
pub(crate) fn regular_file_metadata(path: &Path) -> Option<Metadata> {
    fs::symlink_metadata(path).ok().filter(Metadata::is_file)
}

/// Open a file for reading and admit it only when the handle is a regular file.
pub(crate) fn open_regular(path: &Path) -> Result<File, TranscriptReferenceError> {
    open_regular_io(path).map_err(|error| match error.kind() {
        io::ErrorKind::NotFound => TranscriptReferenceError::Missing,
        _ => TranscriptReferenceError::Unreadable(error),
    })
}

#[cfg(any(unix, windows))]
pub(crate) fn open_regular_io(path: &Path) -> io::Result<File> {
    let mut options = File::options();
    options.read(true);
    // A FIFO opened without O_NONBLOCK waits for a writer; the handle check below
    // refuses it. Regular-file reads ignore the flag.
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(
        &mut options,
        libc::O_NONBLOCK | libc::O_NOFOLLOW,
    );
    #[cfg(windows)]
    {
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        std::os::windows::fs::OpenOptionsExt::custom_flags(
            &mut options,
            FILE_FLAG_OPEN_REPARSE_POINT,
        );
    }
    let file = options.open(path);
    #[cfg(unix)]
    let file = file.map_err(|error| {
        if error.raw_os_error() == Some(libc::ELOOP) {
            return not_regular();
        }
        error
    });
    let file = file?;
    if file.metadata()?.is_file() {
        Ok(file)
    } else {
        Err(not_regular())
    }
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn open_regular_io(_path: &Path) -> io::Result<File> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "opening transcripts without following a final symlink is unsupported on this platform",
    ))
}

#[cfg(any(unix, windows))]
fn not_regular() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "transcript is not a regular file",
    )
}

#[cfg(all(test, unix))]
mod tests;
