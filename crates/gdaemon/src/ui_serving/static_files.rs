//! FileResponse and StaticFiles behavior for the production UI mounts.

use std::collections::VecDeque;
use std::io;
use std::ops::Range;
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::http::{HeaderMap, Method, Response, StatusCode, header};
use bytes::Bytes;
use chrono::{DateTime, Utc};
use futures_util::stream;
use md5::{Digest, Md5};
use tokio::fs::{self, File};
use tokio::io::{AsyncReadExt, AsyncSeekExt, SeekFrom};

use super::dispatch::{json_error, not_found};

pub(super) async fn spa(headers: &HeaderMap, dist: &Path, path: &str) -> Response<Body> {
    match spa_file(dist, path).await {
        Ok(file) => respond(&Method::GET, headers, file, false).await,
        Err(_) => not_found(&Method::GET),
    }
}

pub(super) async fn asset(
    method: &Method,
    headers: &HeaderMap,
    dir: &Path,
    path: &str,
) -> Response<Body> {
    match asset_file(dir, path).await {
        Ok(file) => respond(method, headers, file, true).await,
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            json_error(method, StatusCode::UNAUTHORIZED, "Unauthorized")
        }
        Err(_) => not_found(method),
    }
}

async fn spa_file(dist: &Path, path: &str) -> io::Result<PathBuf> {
    let root = fs::canonicalize(dist).await?;
    let selected = realpath(&root, path).await?;
    contained(&root, &selected)?;
    if !path.is_empty() {
        match fs::metadata(&selected).await {
            Ok(meta) if meta.is_file() => return Ok(selected),
            Ok(_) => {}
            Err(error) if missing(&error) => {}
            Err(error) => return Err(error),
        }
    }
    let index = fs::canonicalize(root.join("index.html")).await?;
    contained(&root, &index)?;
    Ok(index)
}

/// `path` under `root` resolved as Python's `Path.resolve()` (`realpath`) does: segment by
/// segment, so a `..` drops the segment already resolved before it, symlinks included, and
/// never cancels a raw segment that a link would have replaced.
async fn realpath(root: &Path, path: &str) -> io::Result<PathBuf> {
    let mut resolved = root.to_owned();
    for part in Path::new(path).components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                resolved.pop();
            }
            Component::Normal(name) => {
                resolved = resolve_spa_path(&resolved.join(name)).await?;
            }
            Component::RootDir | Component::Prefix(_) => resolved.push(part),
        }
    }
    Ok(resolved)
}

// Python resolves SPA paths even when the leaf is missing. Keep the resolved parent so
// a missing child of an out-of-tree symlink cannot turn into a successful SPA fallback.
async fn resolve_spa_path(path: &Path) -> io::Result<PathBuf> {
    let mut path = path.to_owned();
    // Canonicalize directly for regular files. Follow a dangling symlink explicitly
    // when walking back to an existing ancestor for a missing SPA path.
    'links: for _ in 0..40 {
        for ancestor in path.ancestors() {
            let suffix = path.strip_prefix(ancestor).map_err(io::Error::other)?;
            match fs::canonicalize(ancestor).await {
                Ok(resolved) => return Ok(normalize(&resolved.join(suffix))),
                Err(error) if missing(&error) => {
                    if let Ok(target) = fs::read_link(ancestor).await {
                        let parent = ancestor
                            .parent()
                            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
                        path = parent.join(target).join(suffix);
                        continue 'links;
                    }
                }
                Err(error) => return Err(error),
            }
        }
        break;
    }
    Err(io::ErrorKind::NotFound.into())
}

fn missing(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

async fn asset_file(dir: &Path, path: &str) -> io::Result<PathBuf> {
    let root = fs::canonicalize(dir).await?;
    let path = fs::canonicalize(normalize(&root.join(path.trim_start_matches('/')))).await?;
    contained(&root, &path)?;
    Ok(path)
}

fn normalize(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for part in path.components() {
        match part {
            Component::ParentDir => {
                normalized.pop();
            }
            Component::CurDir => {}
            _ => normalized.push(part),
        }
    }
    normalized
}

fn contained(root: &Path, path: &Path) -> io::Result<()> {
    if path.starts_with(root) {
        Ok(())
    } else {
        Err(io::ErrorKind::NotFound.into())
    }
}

async fn respond(
    method: &Method,
    headers: &HeaderMap,
    path: PathBuf,
    asset: bool,
) -> Response<Body> {
    match file_response(method, headers, &path, asset).await {
        Ok(response) => response,
        Err(_) => not_found(method),
    }
}

async fn file_response(
    method: &Method,
    headers: &HeaderMap,
    path: &Path,
    asset: bool,
) -> io::Result<Response<Body>> {
    if !fs::metadata(path).await?.is_file() {
        return Err(io::ErrorKind::NotFound.into());
    }
    let file = File::open(path).await?;
    let meta = file.metadata().await?;
    let size = meta.len();
    let modified = meta.modified()?;
    let date = DateTime::<Utc>::from(modified)
        .format("%a, %d %b %Y %H:%M:%S GMT")
        .to_string();
    let etag = etag(modified, size);
    if asset && not_modified(headers, &etag, modified) {
        return Ok(Response::builder()
            .status(StatusCode::NOT_MODIFIED)
            .header(header::ETAG, etag)
            .body(Body::empty())
            .expect("static 304 headers"));
    }

    let head = method == Method::HEAD;
    let ranges = if value(headers, header::IF_RANGE).is_none_or(|v| v == etag || v == date) {
        match value(headers, header::RANGE)
            .map(|value| parse_ranges(value, size))
            .transpose()
        {
            Ok(ranges) => ranges.unwrap_or_default(),
            Err(error) => return Ok(error.answer(size, head)),
        }
    } else {
        Vec::new()
    };
    let mut content_type = media_type(path);
    let mut answer = Response::builder()
        .header(header::ETAG, etag)
        .header(header::LAST_MODIFIED, date)
        .header(header::ACCEPT_RANGES, "bytes");

    let parts = match ranges.as_slice() {
        [] => VecDeque::from([Part::File(0..size)]),
        [range] => {
            answer = answer
                .status(StatusCode::PARTIAL_CONTENT)
                .header(header::CONTENT_RANGE, content_range(range, size));
            VecDeque::from([Part::File(range.clone())])
        }
        _ => {
            answer = answer.status(StatusCode::PARTIAL_CONTENT);
            let boundary = hex(&rand::random::<[u8; 13]>());
            let parts = multipart(ranges, &content_type, size, &boundary);
            content_type = format!("multipart/byteranges; boundary={boundary}");
            parts
        }
    };
    let length = parts
        .iter()
        .try_fold(0_u64, |total, part| total.checked_add(part.len()))
        .ok_or_else(|| io::Error::other("static response length overflow"))?;
    let body = if head {
        Body::empty()
    } else {
        stream_file(file, parts)
    };
    Ok(answer
        .header(header::CONTENT_LENGTH, length)
        .header(header::CONTENT_TYPE, content_type)
        .body(body)
        .expect("static response headers"))
}

fn media_type(path: &Path) -> String {
    let guessed = match path.extension().and_then(|value| value.to_str()) {
        Some(ext) if ext.eq_ignore_ascii_case("js") || ext.eq_ignore_ascii_case("mjs") => {
            "text/javascript"
        }
        Some(ext) if ext.eq_ignore_ascii_case("map") => "application/octet-stream",
        _ => mime_guess::from_path(path)
            .first_raw()
            .unwrap_or("application/octet-stream"),
    };
    if guessed.starts_with("text/") {
        format!("{guessed}; charset=utf-8")
    } else {
        guessed.to_owned()
    }
}

fn etag(modified: SystemTime, size: u64) -> String {
    let seconds = modified.duration_since(UNIX_EPOCH).map_or_else(
        |error| -error.duration().as_secs_f64(),
        |elapsed| elapsed.as_secs_f64(),
    );
    let digest = Md5::digest(format!("{seconds:?}-{size}"));
    format!("\"{}\"", hex(&digest))
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(DIGITS[(byte >> 4) as usize].into());
        output.push(DIGITS[(byte & 0xf) as usize].into());
    }
    output
}

fn value(headers: &HeaderMap, name: header::HeaderName) -> Option<&str> {
    headers.get(name)?.to_str().ok()
}

fn not_modified(headers: &HeaderMap, etag: &str, modified: SystemTime) -> bool {
    if let Some(tags) = value(headers, header::IF_NONE_MATCH).filter(|tags| !tags.is_empty()) {
        return tags.trim() == "*"
            || tags.split(',').any(|tag| {
                let tag = tag.trim();
                tag.strip_prefix("W/").unwrap_or(tag) == etag
            });
    }
    value(headers, header::IF_MODIFIED_SINCE)
        .and_then(|date| DateTime::parse_from_rfc2822(date).ok())
        .is_some_and(|date| date.timestamp() >= DateTime::<Utc>::from(modified).timestamp())
}

enum RangeError {
    Malformed(&'static str),
    Unsatisfiable,
}

impl RangeError {
    fn answer(self, size: u64, head: bool) -> Response<Body> {
        let (builder, message) = match self {
            Self::Malformed(message) => {
                (Response::builder().status(StatusCode::BAD_REQUEST), message)
            }
            Self::Unsatisfiable => (
                Response::builder()
                    .status(StatusCode::RANGE_NOT_SATISFIABLE)
                    .header(header::CONTENT_RANGE, format!("bytes */{size}")),
                "",
            ),
        };
        builder
            .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
            .header(header::CONTENT_LENGTH, message.len())
            .body(if head {
                Body::empty()
            } else {
                Body::from(message)
            })
            .expect("range error headers")
    }
}

fn parse_ranges(value: &str, size: u64) -> Result<Vec<Range<u64>>, RangeError> {
    use RangeError::{Malformed, Unsatisfiable};
    let (unit, values) = value
        .split_once('=')
        .ok_or(Malformed("Malformed range header."))?;
    if !unit.trim().eq_ignore_ascii_case("bytes") {
        return Err(Malformed("Only support bytes range"));
    }
    if values.split(',').take(101).count() > 100 {
        return Ok(Vec::new());
    }
    let size = i128::from(size);
    let mut ranges: Vec<_> = values
        .split(',')
        .filter_map(|item| range_pair(item, size))
        .collect();
    if ranges.is_empty() {
        return Err(Malformed("Range header: range must be requested"));
    }
    if ranges.iter().any(|range| !(0..size).contains(&range.start)) {
        return Err(Unsatisfiable);
    }
    if ranges.iter().any(|range| range.start >= range.end) {
        return Err(Malformed("Range header: start must be less than end"));
    }
    ranges.sort_unstable_by_key(|range| (range.start, range.end));
    let mut merged: Vec<Range<u64>> = Vec::with_capacity(ranges.len());
    for range in ranges {
        // The checks above proved both endpoints fit in 0..=size.
        let range = range.start as u64..range.end as u64;
        if let Some(last) = merged.last_mut().filter(|last| range.start <= last.end) {
            last.end = last.end.max(range.end);
        } else {
            merged.push(range);
        }
    }
    Ok(merged)
}

fn range_pair(item: &str, size: i128) -> Option<Range<i128>> {
    let (start, end) = item.split_once('-')?;
    let (start, end) = (start.trim(), end.trim());
    if start.is_empty() {
        let suffix = end.parse::<i128>().ok()?;
        return Some(size.saturating_sub(suffix).max(0)..size);
    }
    let start = start.parse().ok()?;
    let end = if end.is_empty() {
        size
    } else {
        end.parse::<i128>().ok()?.saturating_add(1).min(size)
    };
    Some(start..end)
}

fn content_range(range: &Range<u64>, size: u64) -> String {
    format!("bytes {}-{}/{size}", range.start, range.end - 1)
}

enum Part {
    File(Range<u64>),
    Bytes(Bytes),
}

impl Part {
    fn len(&self) -> u64 {
        match self {
            Self::File(range) => range.end - range.start,
            Self::Bytes(bytes) => bytes.len() as u64,
        }
    }
}

fn multipart(
    ranges: Vec<Range<u64>>,
    media_type: &str,
    size: u64,
    boundary: &str,
) -> VecDeque<Part> {
    let mut parts = VecDeque::with_capacity(ranges.len() * 3 + 1);
    for range in ranges {
        let content_range = content_range(&range, size);
        parts.push_back(Part::Bytes(Bytes::from(format!(
            "--{boundary}\r\nContent-Type: {media_type}\r\nContent-Range: {content_range}\r\n\r\n"
        ))));
        parts.push_back(Part::File(range));
        parts.push_back(Part::Bytes(Bytes::from_static(b"\r\n")));
    }
    parts.push_back(Part::Bytes(Bytes::from(format!("--{boundary}--"))));
    parts
}

fn stream_file(file: File, parts: VecDeque<Part>) -> Body {
    Body::from_stream(stream::try_unfold(
        (file, parts, 0_u64),
        |(mut file, mut parts, mut remaining)| async move {
            while remaining == 0 {
                match parts.pop_front() {
                    None => return Ok(None),
                    Some(Part::Bytes(bytes)) => return Ok(Some((bytes, (file, parts, 0)))),
                    Some(Part::File(range)) => {
                        file.seek(SeekFrom::Start(range.start)).await?;
                        remaining = range.end - range.start;
                    }
                }
            }
            let mut bytes = vec![0; remaining.min(64 * 1024) as usize];
            file.read_exact(&mut bytes).await?;
            remaining -= bytes.len() as u64;
            Ok::<_, io::Error>(Some((Bytes::from(bytes), (file, parts, remaining))))
        },
    ))
}
