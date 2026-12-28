//! Serves one attachment's bytes, with the headers and byte ranges of Starlette's `FileResponse`.
//!
//! The body is read through the descriptor the request opened, so a file that replaces the
//! attachment meanwhile does not reach it.

use std::collections::VecDeque;
use std::convert::Infallible;
use std::fs::File;
use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::http::header::{
    ACCEPT_RANGES, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, ETAG,
    IF_RANGE, LAST_MODIFIED, RANGE,
};
use axum::http::{HeaderMap, HeaderValue, Request, Response, StatusCode};
use futures_util::stream;
use gobby_core::admission::scoped_get;
use gobby_core::files_home::{Admitted, FilesHome, FilesHomeError, RelPath};
use gobby_core::postgres_pool::Pool;
use md5::{Digest as _, Md5};
use uuid::Uuid;

use super::repository::{self, StoredAttachment};
use super::{addressed, database, hold, is_missing, not_found, serve_pool};
use crate::services::ProjectServices;
use crate::user_document::{Refused, blocking};

const CHUNK: u64 = 64 * 1024;
/// A request for more ranges than this is answered with the whole file.
const MAX_RANGES: usize = 100;
/// Python's `int` refuses a longer number.
const MAX_INT_DIGITS: usize = 4300;

/// Answers an admitted read. The row decides whether the caller may read it before any file is
/// opened.
pub async fn serve(
    services: &ProjectServices,
    root: Option<PathBuf>,
    request: Request<Body>,
) -> Response<Body> {
    let (parts, _) = request.into_parts();
    let target = addressed(parts.uri.path()).and_then(|id| Ok((id, serve_pool(services)?)));
    let (id, pool) = match target {
        Ok(target) => target,
        Err(refused) => return refused.into_response(),
    };
    let lookup = || async {
        let (found, project) = find(&pool, id).await;
        Ok::<_, Infallible>(Some((found, Some(project))))
    };
    let found = match scoped_get(&parts, lookup).await {
        Ok(found) => found.into_inner(),
        Err(refusal) => return refusal.into_response(),
    };
    let served = match found {
        Ok(attachment) => {
            read(
                root,
                &parts.headers,
                &attachment,
                services.attachment_layout(),
            )
            .await
        }
        Err(refused) => Err(refused),
    };
    served.unwrap_or_else(Refused::into_response)
}

/// The published attachment and its project. A refusal belongs to no project, so a confined
/// caller reads it as any other missing object.
async fn find(pool: &Pool, id: Uuid) -> (Result<StoredAttachment, Refused>, String) {
    match repository::published(pool, id).await {
        Ok(Some(attachment)) => {
            let project = attachment.project_id.to_string();
            (Ok(attachment), project)
        }
        Ok(None) => (Err(not_found()), String::new()),
        Err(error) => {
            tracing::warn!(attachment_id = %id, "attachment database lookup failed");
            (Err(database(error)), String::new())
        }
    }
}

async fn read(
    root: Option<PathBuf>,
    headers: &HeaderMap,
    attachment: &StoredAttachment,
    namespace: super::namespace::AttachmentNamespace,
) -> Result<Response<Body>, Refused> {
    let locator = namespace.storage_path(attachment.locator());
    let OpenFile {
        home,
        file,
        modified,
    } = blocking(move || OpenFile::open(root.as_deref(), &locator)).await?;
    let mut mime = attachment.mime_type.clone();
    if mime.starts_with("text/") && !mime.to_lowercase().contains("charset=") {
        mime.push_str("; charset=utf-8");
    }
    let disposition = format!(
        "{}; filename=\"{}\"",
        disposition(&attachment.mime_type),
        attachment.filename
    );
    let content = Content {
        size: file.len(),
        modified,
        mime: &mime,
        disposition: Some(&disposition),
    };
    respond(content, headers, move |range| {
        let mut bytes = Vec::new();
        home.read_range(&file, range, &mut bytes)
            .map_err(io::Error::other)?;
        Ok(bytes)
    })
}

/// The file a response is read from.
struct OpenFile {
    home: FilesHome,
    file: Admitted<File>,
    modified: SystemTime,
}

impl OpenFile {
    fn open(root: Option<&Path>, locator: &str) -> Result<Self, Refused> {
        let refused = |error: FilesHomeError| {
            tracing::warn!(error_class = error.class(), "attachment content refused");
            match error {
                FilesHomeError::Unsupported => {
                    Refused::Detail(StatusCode::NOT_IMPLEMENTED, error.to_string())
                }
                _ => Refused::detail(StatusCode::CONFLICT, "Attachment storage unavailable"),
            }
        };
        let home = hold(root).map_err(refused)?;
        let path = RelPath::new(locator).map_err(refused)?;
        let file = home.open_read(&path).map_err(|error| {
            if is_missing(&error) || matches!(error, FilesHomeError::NotRegular) {
                Refused::detail(StatusCode::NOT_FOUND, "Attachment content not found")
            } else {
                refused(error)
            }
        })?;
        let modified = file
            .get()
            .metadata()
            .and_then(|metadata| metadata.modified())
            .map_err(|error| refused(error.into()))?;
        Ok(Self {
            home,
            file,
            modified,
        })
    }
}

/// What the headers say of a file that is held open.
pub(crate) struct Content<'a> {
    pub(crate) size: u64,
    pub(crate) modified: SystemTime,
    pub(crate) mime: &'a str,
    pub(crate) disposition: Option<&'a str>,
}

/// Answers with the whole file or the ranges `headers` ask for. `read` gives the bytes of one
/// range of the held file. It is called off the executor, for at most [`CHUNK`] bytes.
pub(crate) fn respond(
    content: Content<'_>,
    headers: &HeaderMap,
    read: impl Fn(Range<u64>) -> io::Result<Vec<u8>> + Send + Sync + 'static,
) -> Result<Response<Body>, Refused> {
    let size = content.size;
    let mtime = python_mtime(content.modified);
    let last_modified = header(&http_date(mtime))?;
    let etag = header(&etag(mtime, size))?;
    let is_current = headers
        .get(IF_RANGE)
        .is_none_or(|known| known == last_modified || known == etag);
    let ranges = match headers.get(RANGE).filter(|_| is_current) {
        Some(range) => match requested_ranges(&latin1(range), size) {
            Ok(ranges) => ranges,
            Err(unusable) => return unusable.into_response(size),
        },
        None => Vec::new(),
    };

    let boundary = &Uuid::new_v4().simple().to_string()[..26];
    let plan = Plan::new(&ranges, size, content.mime, boundary)?;

    let mut response = Response::new(Body::empty());
    *response.status_mut() = plan.status;
    let fields = response.headers_mut();
    if let Some(disposition) = content.disposition {
        fields.insert(CONTENT_DISPOSITION, header(disposition)?);
    }
    fields.insert(CONTENT_TYPE, header(&plan.content_type)?);
    fields.insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    fields.insert(CONTENT_LENGTH, HeaderValue::from(plan.length()));
    fields.insert(LAST_MODIFIED, last_modified);
    fields.insert(ETAG, etag);
    if let Some(range) = &plan.content_range {
        fields.insert(CONTENT_RANGE, header(range)?);
    }
    *response.body_mut() = stream_pieces(read, plan.pieces);
    Ok(response)
}

fn header(value: &str) -> Result<HeaderValue, Refused> {
    HeaderValue::from_bytes(&latin1_bytes(value)?).map_err(|_| unencodable())
}

/// Header text as Python encodes it. Text it cannot encode is a failure, as in Python.
fn latin1_bytes(text: &str) -> Result<Vec<u8>, Refused> {
    text.chars()
        .map(|c| u8::try_from(c).map_err(|_| unencodable()))
        .collect()
}

fn unencodable() -> Refused {
    Refused::Internal("a field of the file fits no header".into())
}

fn latin1(value: &HeaderValue) -> String {
    value.as_bytes().iter().copied().map(char::from).collect()
}

fn disposition(mime: &str) -> &'static str {
    if mime.starts_with("image/") || mime == "application/pdf" {
        "inline"
    } else {
        "attachment"
    }
}

/// One stretch of a response body.
#[derive(Debug, PartialEq, Eq)]
enum Piece {
    Text(Vec<u8>),
    File(Range<u64>),
}

/// What a response says and the body it carries.
struct Plan {
    status: StatusCode,
    content_type: String,
    content_range: Option<String>,
    pieces: VecDeque<Piece>,
}

impl Plan {
    /// No range is the whole file, one is a part of it, and several are a multipart body.
    fn new(ranges: &[Range<u64>], size: u64, mime: &str, boundary: &str) -> Result<Self, Refused> {
        let content_range =
            |range: &Range<u64>| format!("bytes {}-{}/{size}", range.start, range.end - 1);
        Ok(match ranges {
            [] => Self {
                status: StatusCode::OK,
                content_type: mime.to_owned(),
                content_range: None,
                pieces: [Piece::File(0..size)].into(),
            },
            [range] => Self {
                status: StatusCode::PARTIAL_CONTENT,
                content_type: mime.to_owned(),
                content_range: Some(content_range(range)),
                pieces: [Piece::File(range.clone())].into(),
            },
            _ => {
                let mut pieces = VecDeque::new();
                for range in ranges {
                    pieces.push_back(Piece::Text(latin1_bytes(&format!(
                        "--{boundary}\r\nContent-Type: {mime}\r\nContent-Range: {}\r\n\r\n",
                        content_range(range)
                    ))?));
                    pieces.push_back(Piece::File(range.clone()));
                    pieces.push_back(Piece::Text(b"\r\n".into()));
                }
                pieces.push_back(Piece::Text(format!("--{boundary}--").into()));
                Self {
                    status: StatusCode::PARTIAL_CONTENT,
                    content_type: format!("multipart/byteranges; boundary={boundary}"),
                    content_range: None,
                    pieces,
                }
            }
        })
    }

    fn length(&self) -> u64 {
        self.pieces
            .iter()
            .map(|piece| match piece {
                Piece::Text(text) => text.len() as u64,
                Piece::File(range) => range.end - range.start,
            })
            .sum()
    }
}

/// Streams the pieces, at most [`CHUNK`] bytes of the file at a time.
fn stream_pieces(
    read: impl Fn(Range<u64>) -> io::Result<Vec<u8>> + Send + Sync + 'static,
    pieces: VecDeque<Piece>,
) -> Body {
    let state = (Arc::new(read), pieces);
    Body::from_stream(stream::try_unfold(state, |(read, mut pieces)| async move {
        let bytes = match pieces.pop_front() {
            None => return Ok(None),
            Some(Piece::Text(text)) => text,
            Some(Piece::File(range)) => {
                let end = range.end.min(range.start + CHUNK);
                if end < range.end {
                    pieces.push_front(Piece::File(end..range.end));
                }
                let source = Arc::clone(&read);
                let bytes = tokio::task::spawn_blocking(move || source(range.start..end));
                bytes.await?.inspect_err(|error| {
                    tracing::warn!(error_kind = ?error.kind(), "file content was cut short");
                })?
            }
        };
        Ok::<_, io::Error>(Some((bytes, (read, pieces))))
    }))
}

/// Why a `Range` header was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Unusable {
    Malformed(&'static str),
    Unsatisfiable,
}

impl Unusable {
    fn into_response(self, size: u64) -> Result<Response<Body>, Refused> {
        let (status, text) = match self {
            Self::Malformed(text) => (StatusCode::BAD_REQUEST, text),
            Self::Unsatisfiable => (StatusCode::RANGE_NOT_SATISFIABLE, ""),
        };
        let mut response = Response::new(Body::from(text));
        *response.status_mut() = status;
        let fields = response.headers_mut();
        fields.insert(
            CONTENT_TYPE,
            HeaderValue::from_static("text/plain; charset=utf-8"),
        );
        fields.insert(CONTENT_LENGTH, HeaderValue::from(text.len()));
        if self == Self::Unsatisfiable {
            fields.insert(CONTENT_RANGE, header(&format!("bytes */{size}"))?);
        }
        Ok(response)
    }
}

/// The ranges a `Range` header asks for, sorted and merged. None of them means the whole file.
/// The checks keep Starlette's order.
fn requested_ranges(header: &str, size: u64) -> Result<Vec<Range<u64>>, Unusable> {
    let (unit, list) = header
        .split_once('=')
        .ok_or(Unusable::Malformed("Malformed range header."))?;
    if !unit.trim().eq_ignore_ascii_case("bytes") {
        return Err(Unusable::Malformed("Only support bytes range"));
    }
    if list.split(',').count() > MAX_RANGES {
        return Ok(Vec::new());
    }
    let size = i128::from(size);
    let mut ranges: Vec<(i128, i128)> = list
        .split(',')
        .filter_map(|part| requested_range(part, size))
        .collect();
    if ranges.is_empty() {
        return Err(Unusable::Malformed("Range header: range must be requested"));
    }
    if ranges.iter().any(|(start, _)| !(0..size).contains(start)) {
        return Err(Unusable::Unsatisfiable);
    }
    if ranges.iter().any(|(start, end)| start >= end) {
        return Err(Unusable::Malformed(
            "Range header: start must be less than end",
        ));
    }
    ranges.sort_unstable();
    let mut merged: Vec<Range<u64>> = Vec::new();
    for (start, end) in ranges {
        // Both lie within the file now, whose size is a `u64`.
        let (start, end) = (start as u64, end as u64);
        match merged.last_mut() {
            Some(last) if start <= last.end => last.end = last.end.max(end),
            _ => merged.push(start..end),
        }
    }
    Ok(merged)
}

/// One `start-end`, `start-` or `-length` part as a start and an exclusive end. `None` when it is
/// none of them, which skips it.
fn requested_range(part: &str, size: i128) -> Option<(i128, i128)> {
    let (start, end) = part.split_once('-')?;
    let (start, end) = (start.trim(), end.trim());
    if start.is_empty() {
        return Some(((size - python_int(end)?).max(0), size));
    }
    let start = python_int(start)?;
    if end.is_empty() {
        return Some((start, size));
    }
    let end = python_int(end)?;
    Some((start, if end < size { end + 1 } else { size }))
}

/// `text` as Python's `int` reads it: a sign and single underscores between digits are allowed. A
/// number past every file size is cut to the first such number.
fn python_int(text: &str) -> Option<i128> {
    let (is_negative, digits) = match text.strip_prefix('-') {
        Some(digits) => (true, digits),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    let is_number = digits
        .split('_')
        .all(|group| !group.is_empty() && group.bytes().all(|byte| byte.is_ascii_digit()));
    let digits = digits.replace('_', "");
    if !is_number || digits.len() > MAX_INT_DIGITS {
        return None;
    }
    let past_any_size = i128::from(u64::MAX) + 1;
    let value = digits
        .parse()
        .map_or(past_any_size, |value: i128| value.min(past_any_size));
    Some(if is_negative { -value } else { value })
}

/// `modified` as `os.stat` gives it, in seconds.
fn python_mtime(modified: SystemTime) -> f64 {
    let (seconds, nanoseconds) = match modified.duration_since(UNIX_EPOCH) {
        Ok(after) => (after.as_secs() as f64, after.subsec_nanos()),
        Err(before) => {
            let before = before.duration();
            match before.subsec_nanos() {
                0 => (-(before.as_secs() as f64), 0),
                part => (-(before.as_secs() as f64) - 1.0, 1_000_000_000 - part),
            }
        }
    };
    // One rounding, which gives the test's CPython values. Two roundings differ only near 1970.
    f64::from(nanoseconds).mul_add(1e-9, seconds)
}

/// The quoted MD5 of the modification time and size, which Starlette uses as the cache tag.
fn etag(mtime: f64, size: u64) -> String {
    let mut mtime = format!("{mtime:?}");
    // Python writes at least two exponent digits.
    if let Some((digits, exponent)) = mtime.split_once("e-") {
        mtime = format!("{digits}e-{exponent:0>2}");
    }
    let digest = Md5::digest(format!("{mtime}-{size}"));
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("\"{hex}\"")
}

/// `mtime` as Python's `email.utils.formatdate` writes it. The time is rounded to microseconds
/// first, so the last half microsecond of a second counts as the next one.
fn http_date(mtime: f64) -> String {
    const WEEKDAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    const MONTHS: [&str; 12] = [
        "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec", "Jan", "Feb",
    ];
    let microseconds = (mtime.fract() * 1e6).round_ties_even();
    let carry = if microseconds >= 1e6 {
        1
    } else {
        -i64::from(microseconds < 0.0)
    };
    let seconds = mtime.trunc() as i64 + carry;
    let (days, time) = (seconds.div_euclid(86_400), seconds.rem_euclid(86_400));

    // Days are counted from 1 March of year 0, so a leap day ends its year and its 400-year era.
    let shifted = days + 719_468;
    let (era, day) = (shifted.div_euclid(146_097), shifted.rem_euclid(146_097));
    let year = (day - day / 1_460 + day / 36_524 - day / 146_096) / 365;
    let day = day - (365 * year + year / 4 - year / 100);
    let month = (5 * day + 2) / 153;
    let day = day - (153 * month + 2) / 5 + 1;
    let year = era * 400 + year + i64::from(month >= 10);
    format!(
        "{}, {day:02} {} {year:04} {:02}:{:02}:{:02} GMT",
        WEEKDAYS[days.rem_euclid(7) as usize],
        MONTHS[month as usize],
        time / 3_600,
        time / 60 % 60,
        time % 60,
    )
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    const NONE_REQUESTED: Unusable = Unusable::Malformed("Range header: range must be requested");
    const REVERSED: Unusable = Unusable::Malformed("Range header: start must be less than end");

    /// Every expected value is what Starlette 1.10.0's `_parse_range_header` gave for 16 bytes.
    #[test]
    fn ranges_match_starlette() {
        let at_limit = format!("bytes={}0-0", "0-0,".repeat(99));
        let past_limit = format!("bytes={}0-0", "0-0,".repeat(100));
        // Each range is its start and exclusive end.
        let served: [(&str, &[(u64, u64)]); 17] = [
            ("bytes=2-5", &[(2, 6)]),
            (" BYTES =0-1", &[(0, 2)]),
            ("bytes=\u{a0}2-3", &[(2, 4)]),
            ("bytes=0-99", &[(0, 16)]),
            ("bytes=2-99999999999999999999", &[(2, 16)]),
            ("bytes=-5", &[(11, 16)]),
            ("bytes=-17", &[(0, 16)]),
            ("bytes=-99999999999999999999", &[(0, 16)]),
            ("bytes=+2-5", &[(2, 6)]),
            ("bytes=1_0-", &[(10, 16)]),
            ("bytes=a-b,3-4", &[(3, 5)]),
            ("bytes=0-1,x", &[(0, 2)]),
            ("bytes=6-7,0-1", &[(0, 2), (6, 8)]),
            ("bytes=0-3,2-8", &[(0, 9)]),
            ("bytes=0-3,4-8", &[(0, 9)]),
            (&at_limit, &[(0, 1)]),
            (&past_limit, &[]),
        ];
        for (header, expected) in served {
            let expected: Vec<_> = expected.iter().map(|&(start, end)| start..end).collect();
            assert_eq!(requested_ranges(header, 16), Ok(expected), "{header:.40}");
        }

        let long_number = format!("bytes={}-", "1".repeat(5000));
        for (header, expected) in [
            ("bytes 0-1", Unusable::Malformed("Malformed range header.")),
            ("items=0-1", Unusable::Malformed("Only support bytes range")),
            ("bytes=", NONE_REQUESTED),
            ("bytes=3", NONE_REQUESTED),
            ("bytes=2-x", NONE_REQUESTED),
            ("bytes=1__0-", NONE_REQUESTED),
            (&long_number, NONE_REQUESTED),
            ("bytes=-0", Unusable::Unsatisfiable),
            ("bytes=--5", Unusable::Unsatisfiable),
            ("bytes=99999999999999999999-", Unusable::Unsatisfiable),
            // A start past the end is reported before a reversed range.
            ("bytes=20-,5-2", Unusable::Unsatisfiable),
            ("bytes=5-2", REVERSED),
            ("bytes=5--3", REVERSED),
        ] {
            assert_eq!(requested_ranges(header, 16), Err(expected), "{header:.40}");
        }
        assert_eq!(
            requested_ranges("bytes=0-", 0),
            Err(Unusable::Unsatisfiable),
            "an empty file has no range"
        );
    }

    /// Every expected value is what CPython 3.14 gave for a 16-byte file with that time.
    #[test]
    fn validators_match_python() {
        let at = |seconds, nanoseconds| UNIX_EPOCH + Duration::new(seconds, nanoseconds);
        for (modified, date, tag) in [
            (
                at(1_700_000_000, 123_456_789),
                "Tue, 14 Nov 2023 22:13:20 GMT",
                "108959cbd1795c44bf8c6f27d35940fc",
            ),
            (
                at(1_700_000_000, 999_999_400),
                "Tue, 14 Nov 2023 22:13:20 GMT",
                "3190347ea2bac23c01627ec1826e8576",
            ),
            (
                at(1_700_000_000, 999_999_500),
                "Tue, 14 Nov 2023 22:13:21 GMT",
                "73229108e91a531a5bcde719bec7f0ae",
            ),
            (
                at(1_700_000_000, 999_999_999),
                "Tue, 14 Nov 2023 22:13:21 GMT",
                "2efd65a97fb9400b762a770114e57a8b",
            ),
            (
                at(0, 0),
                "Thu, 01 Jan 1970 00:00:00 GMT",
                "c73676617c945acbdf45e3424f9bbbdf",
            ),
            (
                at(0, 100),
                "Thu, 01 Jan 1970 00:00:00 GMT",
                "2a3e01f09db8b55743e778138849ae64",
            ),
            (
                at(0, 99_999),
                "Thu, 01 Jan 1970 00:00:00 GMT",
                "8c7210986cb23aeeb849da4002953a2a",
            ),
            (
                at(0, 100_000),
                "Thu, 01 Jan 1970 00:00:00 GMT",
                "72263610d2d81a25e46c835d84a54a7f",
            ),
            (
                UNIX_EPOCH - Duration::from_nanos(1),
                "Thu, 01 Jan 1970 00:00:00 GMT",
                "5dcfacecffed2108753a629e80bf2de3",
            ),
            (
                at(951_782_400, 0),
                "Tue, 29 Feb 2000 00:00:00 GMT",
                "3b5bc6f8c4e8b7271756ca59726f4680",
            ),
            (
                at(4_107_542_399, 1),
                "Sun, 28 Feb 2100 23:59:59 GMT",
                "8f8114bc59ee2f16ff8d52da6ffac75f",
            ),
            (
                UNIX_EPOCH - Duration::from_millis(500),
                "Wed, 31 Dec 1969 23:59:59 GMT",
                "bba7af7d7eec3ef2133bc7c8c37c7393",
            ),
            (
                UNIX_EPOCH - Duration::from_secs(2_522_880_000),
                "Mon, 20 Jan 1890 00:00:00 GMT",
                "b3456c296b8986d542e1ce4900105b63",
            ),
        ] {
            let mtime = python_mtime(modified);
            assert_eq!(http_date(mtime), date, "{mtime:?}");
            assert_eq!(etag(mtime, 16), format!("\"{tag}\""), "{mtime:?}");
        }
    }

    /// The length is what Starlette 1.10.0 gave for this type, size and pair of ranges.
    #[test]
    fn multipart_headers_are_latin1() {
        let plan = |mime| Plan::new(&[0..2, 4..6], 16, mime, &"b".repeat(26));
        let Ok(served) = plan("text/caf\u{e9}; charset=utf-8") else {
            panic!("a Latin-1 type is served");
        };
        assert_eq!(served.length(), 240);
        assert!(plan("text/\u{20ac}").is_err());
    }

    #[test]
    fn only_images_and_pdfs_are_shown_inline() {
        for (mime, expected) in [
            ("image/svg+xml", "inline"),
            ("application/pdf", "inline"),
            ("application/pdf; x", "attachment"),
            ("text/html", "attachment"),
        ] {
            assert_eq!(disposition(mime), expected, "{mime}");
        }
    }

    #[test]
    fn a_header_holds_latin1_and_no_line_break() {
        assert_eq!(header("a\u{e9}").unwrap().as_bytes(), b"a\xe9");
        assert!(header("a\u{20ac}").is_err());
        assert!(header("a\r\nset-cookie: b").is_err());
    }
}
