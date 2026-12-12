//! The raw transcript bodies: Python's live `FileResponse` (Starlette 1.10) and its archive
//! `StreamingResponse` of 65,536-byte decoded chunks.
//!
//! Each chunk is read in its own blocking step under one of the host's permits, and the
//! permit is released before the chunk is handed to the client, so a stalled client holds
//! none. When the client stops reading, the stream is dropped after the chunk in progress.
//! A read or decompression failure after the headers ends the body with an error, which
//! aborts the connection instead of ending a truncated body cleanly.

use std::collections::VecDeque;
use std::fs::{File, Metadata};
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use axum::body::{Body, Bytes};
use axum::http::header::{
    ACCEPT_RANGES, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, ETAG,
    IF_RANGE, LAST_MODIFIED, RANGE,
};
use axum::http::{HeaderMap, HeaderValue, Response, StatusCode};
use md5::{Digest, Md5};
use tokio::sync::Semaphore;
use uuid::Uuid;

use crate::transcript_service::blocking_step;
use crate::transcripts::gzip_seek::GzipReader;

const CHUNK: usize = 65_536;
const NDJSON: &str = "application/x-ndjson";
/// Starlette's `FileResponse.max_ranges`.
const MAX_RANGES: usize = 100;

/// The live file, honoring `Range` and `If-Range` as Starlette's `FileResponse` does.
pub(super) fn live(
    file: File,
    metadata: &Metadata,
    request: &HeaderMap,
    disposition: HeaderValue,
    permits: Arc<Semaphore>,
) -> Response<Body> {
    let size = metadata.len();
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static(NDJSON));
    headers.insert(CONTENT_DISPOSITION, disposition);
    headers.insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    headers.insert(CONTENT_LENGTH, HeaderValue::from(size));
    let (last_modified, etag) = stat_headers(metadata);
    headers.insert(LAST_MODIFIED, last_modified);
    headers.insert(ETAG, etag);
    let range = request.get(RANGE).and_then(|value| value.to_str().ok());
    let if_range = request.get(IF_RANGE).map(HeaderValue::as_bytes);
    let ranged = range.filter(|_| if_range.is_none_or(|value| use_range(value, &headers)));
    let ranges = match ranged.map(|range| parse_range(range, size)) {
        None => Vec::new(),
        Some(Ok(ranges)) => ranges,
        Some(Err(RangeError::Malformed(message))) => {
            return plain(StatusCode::BAD_REQUEST, message, None);
        }
        Some(Err(RangeError::Unsatisfiable)) => {
            let content_range = HeaderValue::from_str(&format!("bytes */{size}"));
            return plain(StatusCode::RANGE_NOT_SATISFIABLE, "", content_range.ok());
        }
    };
    let (status, pieces) = match ranges.as_slice() {
        [] => (StatusCode::OK, vec![Piece::Span(0, size)]),
        [(start, end)] => {
            let content_range = format!("bytes {start}-{}/{size}", end - 1);
            if let Ok(value) = HeaderValue::from_str(&content_range) {
                headers.insert(CONTENT_RANGE, value);
            }
            headers.insert(CONTENT_LENGTH, HeaderValue::from(end - start));
            (StatusCode::PARTIAL_CONTENT, vec![Piece::Span(*start, *end)])
        }
        ranges => {
            let boundary = Uuid::new_v4().simple().to_string()[..26].to_owned();
            let pieces = multipart(ranges, &boundary, size);
            let length: u64 = pieces.iter().map(Piece::len).sum();
            let content_type = format!("multipart/byteranges; boundary={boundary}");
            if let Ok(value) = HeaderValue::from_str(&content_type) {
                headers.insert(CONTENT_TYPE, value);
            }
            headers.insert(CONTENT_LENGTH, HeaderValue::from(length));
            (StatusCode::PARTIAL_CONTENT, pieces)
        }
    };
    let mut response = Response::new(file_body(file, pieces, permits));
    *response.status_mut() = status;
    *response.headers_mut() = headers;
    response
}

/// The archive decompressed as it streams, without a length.
pub(super) fn archive(
    file: File,
    disposition: HeaderValue,
    permits: Arc<Semaphore>,
) -> Response<Body> {
    let reader: Box<dyn Read + Send> = Box::new(GzipReader::new(BufReader::new(file)));
    let body = Body::from_stream(futures_util::stream::unfold(Some(reader), move |reader| {
        let permits = Arc::clone(&permits);
        async move {
            let mut reader = reader?;
            let read = blocking_step(&permits, move || {
                let mut chunk = vec![0; CHUNK];
                let filled = fill(&mut reader, &mut chunk)?;
                chunk.truncate(filled);
                Ok((reader, chunk))
            })
            .await
            .and_then(|read| read);
            match read {
                Ok((_, chunk)) if chunk.is_empty() => None,
                Ok((reader, chunk)) => Some((Ok(Bytes::from(chunk)), Some(reader))),
                Err(error) => Some((Err(error), None)),
            }
        }
    }));
    let mut response = Response::new(body);
    let headers = response.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static(NDJSON));
    headers.insert(CONTENT_DISPOSITION, disposition);
    response
}

/// Read until `buffer` is full or the input ends, as Python's `read(n)` does.
fn fill(reader: &mut impl Read, buffer: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buffer.len() {
        match reader.read(&mut buffer[filled..]) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(filled)
}

enum Piece {
    Bytes(Vec<u8>),
    Span(u64, u64),
}

impl Piece {
    fn len(&self) -> u64 {
        match self {
            Self::Bytes(bytes) => bytes.len() as u64,
            Self::Span(start, end) => end - start,
        }
    }
}

struct FileStream {
    file: Option<File>,
    pieces: VecDeque<Piece>,
    permits: Arc<Semaphore>,
}

fn file_body(file: File, pieces: Vec<Piece>, permits: Arc<Semaphore>) -> Body {
    let state = FileStream {
        file: Some(file),
        pieces: pieces.into(),
        permits,
    };
    Body::from_stream(futures_util::stream::unfold(state, next_chunk))
}

async fn next_chunk(mut state: FileStream) -> Option<(io::Result<Bytes>, FileStream)> {
    loop {
        match state.pieces.pop_front()? {
            Piece::Bytes(bytes) => return Some((Ok(Bytes::from(bytes)), state)),
            Piece::Span(start, end) if start >= end => {}
            Piece::Span(start, end) => {
                let mut file = state.file.take()?;
                let want = usize::try_from(end - start).map_or(CHUNK, |left| left.min(CHUNK));
                let read = blocking_step(&state.permits, move || {
                    file.seek(SeekFrom::Start(start))?;
                    let mut chunk = vec![0; want];
                    let filled = fill(&mut file, &mut chunk)?;
                    chunk.truncate(filled);
                    Ok((file, chunk))
                })
                .await
                .and_then(|read| read);
                return match read {
                    Ok((_, chunk)) if chunk.is_empty() => {
                        state.pieces.clear();
                        let short = io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "transcript is shorter than expected",
                        );
                        Some((Err(short), state))
                    }
                    Ok((file, chunk)) => {
                        state.file = Some(file);
                        state
                            .pieces
                            .push_front(Piece::Span(start + chunk.len() as u64, end));
                        Some((Ok(Bytes::from(chunk)), state))
                    }
                    Err(error) => {
                        state.pieces.clear();
                        Some((Err(error), state))
                    }
                };
            }
        }
    }
}

fn multipart(ranges: &[(u64, u64)], boundary: &str, size: u64) -> Vec<Piece> {
    let mut pieces = Vec::with_capacity(ranges.len() * 3 + 1);
    for (start, end) in ranges {
        let head = format!(
            "--{boundary}\r\nContent-Type: {NDJSON}\r\nContent-Range: bytes {start}-{}/{size}\r\n\r\n",
            end - 1
        );
        pieces.push(Piece::Bytes(head.into_bytes()));
        pieces.push(Piece::Span(*start, *end));
        pieces.push(Piece::Bytes(b"\r\n".to_vec()));
    }
    pieces.push(Piece::Bytes(format!("--{boundary}--").into_bytes()));
    pieces
}

/// Starlette's `PlainTextResponse` for a refused range.
fn plain(status: StatusCode, body: &str, content_range: Option<HeaderValue>) -> Response<Body> {
    let mut response = Response::new(Body::from(body.to_owned()));
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    headers.insert(CONTENT_LENGTH, HeaderValue::from(body.len()));
    if let Some(value) = content_range {
        headers.insert(CONTENT_RANGE, value);
    }
    response
}

/// Starlette's `Last-Modified` and `ETag`: the MD5 of Python's `st_mtime` text and the size.
fn stat_headers(metadata: &Metadata) -> (HeaderValue, HeaderValue) {
    let (seconds, nanos) = mtime_parts(metadata);
    let modified = UNIX_EPOCH
        .checked_add(Duration::from_secs(seconds.max(0).unsigned_abs()))
        .unwrap_or(UNIX_EPOCH);
    let last_modified = HeaderValue::from_str(&httpdate::fmt_http_date(modified))
        .unwrap_or_else(|_| HeaderValue::from_static(""));
    let digest = Md5::digest(format!(
        "{}-{}",
        python_float(seconds, nanos),
        metadata.len()
    ));
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    let etag = HeaderValue::from_str(&format!("\"{hex}\""))
        .unwrap_or_else(|_| HeaderValue::from_static(""));
    (last_modified, etag)
}

#[cfg(unix)]
fn mtime_parts(metadata: &Metadata) -> (i64, i64) {
    use std::os::unix::fs::MetadataExt;
    (metadata.mtime(), metadata.mtime_nsec())
}

#[cfg(not(unix))]
fn mtime_parts(metadata: &Metadata) -> (i64, i64) {
    let since = metadata
        .modified()
        .ok()
        .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
        .unwrap_or_default();
    (
        i64::try_from(since.as_secs()).unwrap_or(i64::MAX),
        i64::from(since.subsec_nanos()),
    )
}

/// `repr(st_mtime)`: CPython builds it as `sec + nsec * 1e-9` and prints the shortest
/// round-trip text, keeping `.0` on a whole number.
fn python_float(seconds: i64, nanos: i64) -> String {
    let value = seconds as f64 + nanos as f64 * 1e-9;
    let text = format!("{value}");
    if text.contains(['.', 'e', 'i', 'N']) {
        text
    } else {
        format!("{text}.0")
    }
}

/// Starlette's `_should_use_range`: a strong validator equal to the response's own.
fn use_range(if_range: &[u8], headers: &HeaderMap) -> bool {
    !if_range.starts_with(b"W/")
        && [LAST_MODIFIED, ETAG].iter().any(|name| {
            headers
                .get(name)
                .is_some_and(|value| value.as_bytes() == if_range)
        })
}

#[derive(Debug, PartialEq, Eq)]
enum RangeError {
    Malformed(&'static str),
    Unsatisfiable,
}

/// Starlette's `_parse_range_header`. No ranges means the whole file.
fn parse_range(header: &str, size: u64) -> Result<Vec<(u64, u64)>, RangeError> {
    let Some((units, spec)) = header.split_once('=') else {
        return Err(RangeError::Malformed("Malformed range header."));
    };
    if !units.trim().eq_ignore_ascii_case("bytes") {
        return Err(RangeError::Malformed("Only support bytes range"));
    }
    if spec.matches(',').count() + 1 > MAX_RANGES {
        return Ok(Vec::new());
    }
    let size = i128::from(size);
    let mut ranges = parse_ranges(spec, size);
    if ranges.is_empty() {
        return Err(RangeError::Malformed(
            "Range header: range must be requested",
        ));
    }
    if ranges.iter().any(|(start, _)| !(0..size).contains(start)) {
        return Err(RangeError::Unsatisfiable);
    }
    if ranges.iter().any(|(start, end)| start >= end) {
        return Err(RangeError::Malformed(
            "Range header: start must be less than end",
        ));
    }
    ranges.sort_unstable();
    let mut merged: Vec<(i128, i128)> = Vec::with_capacity(ranges.len());
    for (start, end) in ranges {
        match merged.last_mut() {
            Some(last) if start <= last.1 => last.1 = last.1.max(end),
            _ => merged.push((start, end)),
        }
    }
    // Every start is in `0..size` and every end is above its start and at most `size`.
    Ok(merged
        .into_iter()
        .filter_map(|(start, end)| Some((u64::try_from(start).ok()?, u64::try_from(end).ok()?)))
        .collect())
}

/// Starlette's `_parse_ranges`: a part that does not parse is skipped.
fn parse_ranges(spec: &str, size: i128) -> Vec<(i128, i128)> {
    spec.split(',')
        .filter_map(|part| {
            let part = part.trim();
            let (start, end) = part.split_once('-')?;
            let (start, end) = (start.trim(), end.trim());
            let first = if start.is_empty() {
                (size - end.parse::<i128>().ok()?).max(0)
            } else {
                start.parse::<i128>().ok()?
            };
            let last = if !start.is_empty() && !end.is_empty() {
                let end = end.parse::<i128>().ok()?;
                if end < size { end + 1 } else { size }
            } else {
                size
            };
            Some((first, last))
        })
        .collect()
}

#[cfg(test)]
#[path = "transcript_bodies/tests.rs"]
mod tests;
