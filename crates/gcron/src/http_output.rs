use std::io::{self, Write};
use std::ops::Range;

use axum::body::Body;
use axum::http::header::{
    ACCEPT_RANGES, CACHE_CONTROL, CONTENT_RANGE, CONTENT_TYPE, RANGE, X_CONTENT_TYPE_OPTIONS,
};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, Response, StatusCode};
use axum::response::IntoResponse;
use gobby_core::domain_error::{DomainError, DomainErrorClass as Class, http};
use tokio::sync::oneshot;
use tokio_postgres::Client;
use uuid::Uuid;

use crate::output_files::{CaptureFacts, OutputFiles};
use crate::runs::Runs;

const DEFAULT_BYTES: u64 = 65_536;
const MAX_BYTES: u64 = 1_048_576;

pub enum CaptureState<'a> {
    Ready(&'a CaptureFacts),
    Active,
    Missing,
    Failed,
}

pub(crate) enum ReadSpec {
    Default,
    Closed(u64, u64),
    Open(u64),
    Suffix(u64),
    Window { offset: u64, length: u64 },
}

impl ReadSpec {
    pub(crate) fn window(offset: Option<u64>, length: Option<u64>) -> Result<Self, DomainError> {
        let length = length.unwrap_or(DEFAULT_BYTES);
        if !(1..=MAX_BYTES).contains(&length) {
            return Err(invalid_range());
        }
        Ok(Self::Window {
            offset: offset.unwrap_or(0),
            length,
        })
    }

    fn from_http(headers: &HeaderMap) -> Result<Self, DomainError> {
        let all = headers.get_all(RANGE);
        let mut values = all.iter();
        let Some(first) = values.next() else {
            return Ok(Self::Default);
        };
        if values.next().is_some() {
            return Err(invalid_range());
        }
        let text = first.to_str().map_err(|_| invalid_range())?;
        let (unit, range) = text.split_once('=').ok_or_else(invalid_range)?;
        if !unit.eq_ignore_ascii_case("bytes") {
            return Err(invalid_range());
        }
        let (start, end) = range.split_once('-').ok_or_else(invalid_range)?;
        match (start.is_empty(), end.is_empty()) {
            (true, false) => match number(end)? {
                length @ 1..=MAX_BYTES => Ok(Self::Suffix(length)),
                _ => Err(invalid_range()),
            },
            (false, true) => Ok(Self::Open(number(start)?)),
            (false, false) => {
                let start = number(start)?;
                let end = number(end)?;
                if end.checked_sub(start).is_some_and(|span| span < MAX_BYTES) {
                    Ok(Self::Closed(start, end))
                } else {
                    Err(invalid_range())
                }
            }
            (true, true) => Err(invalid_range()),
        }
    }

    fn span(self, total: u64) -> Result<Range<u64>, OutputError> {
        let range = match self {
            Self::Default => 0..total.min(DEFAULT_BYTES),
            Self::Closed(start, end) if start < total => start..end.saturating_add(1).min(total),
            Self::Open(start) if start < total => start..total,
            Self::Suffix(length) if total > 0 => total.saturating_sub(length)..total,
            Self::Window { offset, length } if offset <= total => {
                offset..offset.saturating_add(length).min(total)
            }
            _ => return Err(OutputError::Unsatisfiable(total)),
        };
        if range.end - range.start > MAX_BYTES {
            return Err(OutputError::Domain(invalid_range()));
        }
        Ok(range)
    }
}

fn number(text: &str) -> Result<u64, DomainError> {
    if !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(invalid_range());
    }
    text.parse().map_err(|_| invalid_range())
}

fn invalid_range() -> DomainError {
    DomainError::new(Class::Validation, "Invalid output range")
}

fn unavailable() -> DomainError {
    DomainError::new(Class::Unavailable, "Cron output unavailable")
}

fn active_capture() -> DomainError {
    DomainError::new(Class::Conflict, "Cron output capture is active")
}

fn missing_capture() -> DomainError {
    DomainError::new(Class::Missing, "Cron output not found")
}

pub(crate) fn serve_unpublished(request: &Parts, active: bool) -> Response<Body> {
    let error = match http_spec(request) {
        Err(error) => error,
        Ok(_) if active => active_capture(),
        Ok(_) => missing_capture(),
    };
    error_response(error)
}

/// Read a committed capture from its durable metadata and held output root.
pub async fn serve_stored_output(
    db: &Client,
    project: Uuid,
    run: Uuid,
    request: &Parts,
    files: Option<&OutputFiles>,
) -> Response<Body> {
    let spec = match http_spec(request) {
        Ok(spec) => spec,
        Err(error) => return error_response(error),
    };
    let partial = !matches!(spec, ReadSpec::Default);
    let result = read_stored(db, project, run, files, spec).await;
    render_output(partial, result)
}

pub(crate) async fn read_stored(
    db: &Client,
    project: Uuid,
    run: Uuid,
    files: Option<&OutputFiles>,
    spec: ReadSpec,
) -> Result<Chunk, OutputError> {
    let stored = Runs::stored_output(db, project, run)
        .await?
        .ok_or_else(missing_capture)?;
    if stored.active_shell {
        return Err(active_capture().into());
    }
    let (bytes, reference) = match (stored.bytes_seen, stored.truncated, stored.reference) {
        (None, None, None) => return Err(missing_capture().into()),
        (Some(bytes), Some(_), Some(reference)) => (bytes, reference),
        _ => {
            return Err(
                DomainError::new(Class::Unavailable, "Cron output capture is incomplete").into(),
            );
        }
    };
    let total = u64::try_from(bytes).map_err(|_| unavailable())?;
    let files = files.ok_or_else(unavailable)?.clone();
    read_file(files, spec, total, move |files| {
        files.open_stored(run, &reference, total)
    })
    .await
}

pub(crate) enum OutputError {
    Domain(DomainError),
    Unsatisfiable(u64),
}

impl From<DomainError> for OutputError {
    fn from(error: DomainError) -> Self {
        Self::Domain(error)
    }
}

impl From<OutputError> for DomainError {
    fn from(error: OutputError) -> Self {
        match error {
            OutputError::Domain(error) => error,
            OutputError::Unsatisfiable(_) => invalid_range(),
        }
    }
}

pub(crate) struct Chunk {
    pub span: Range<u64>,
    pub total: u64,
    pub data: Vec<u8>,
}

type ReadResult = Result<Chunk, DomainError>;

struct ReadBuffer<'a> {
    reply: &'a oneshot::Sender<ReadResult>,
    bytes: Vec<u8>,
}

impl Write for ReadBuffer<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.reply.is_closed() {
            return Err(io::Error::from(io::ErrorKind::BrokenPipe));
        }
        self.bytes.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(crate) async fn read<'a>(
    db: &Client,
    project: Uuid,
    run: Uuid,
    files: &OutputFiles,
    spec: ReadSpec,
    capture: impl FnOnce() -> CaptureState<'a>,
) -> Result<Chunk, OutputError> {
    Runs::get(db, project, run)
        .await?
        .ok_or_else(missing_capture)?;
    let facts = match capture() {
        CaptureState::Ready(facts) if facts.run_id == run && facts.input_error.is_none() => facts,
        CaptureState::Active => return Err(active_capture().into()),
        CaptureState::Missing => return Err(missing_capture().into()),
        CaptureState::Failed | CaptureState::Ready(_) => return Err(unavailable().into()),
    };
    let total = facts.bytes_seen;
    let files = files.clone();
    let reference = facts.reference.clone();
    let identity = facts.identity;
    read_file(files, spec, total, move |files| {
        files.open_published(run, &reference, identity, total)
    })
    .await
}

async fn read_file(
    files: OutputFiles,
    spec: ReadSpec,
    total: u64,
    open: impl FnOnce(
        &OutputFiles,
    ) -> Result<
        gobby_core::files_home::Admitted<std::fs::File>,
        gobby_core::files_home::FilesHomeError,
    > + Send
    + 'static,
) -> Result<Chunk, OutputError> {
    let span = spec.span(total)?;
    OutputFiles::require_receipt_support().map_err(|_| unavailable())?;
    let (reply, result) = oneshot::channel();
    tokio::task::spawn_blocking(move || {
        if reply.is_closed() {
            return;
        }
        let result = (|| {
            let file = open(&files).map_err(|_| unavailable())?;
            let length = span.end - span.start;
            let mut buffer = ReadBuffer {
                reply: &reply,
                bytes: Vec::with_capacity(length as usize),
            };
            if files
                .read_range(&file, span.clone(), &mut buffer)
                .map_err(|_| unavailable())?
                != length
            {
                return Err(unavailable());
            }
            Ok(Chunk {
                span,
                total,
                data: buffer.bytes,
            })
        })();
        let _ = reply.send(result);
    });
    result
        .await
        .map_err(DomainError::internal)?
        .map_err(Into::into)
}

/// Serve a bounded output read for a project admitted by the shared front door.
pub async fn serve_output<'a>(
    db: &Client,
    project: Uuid,
    run: Uuid,
    request: &Parts,
    files: &OutputFiles,
    capture: impl FnOnce() -> CaptureState<'a>,
) -> Response<Body> {
    let spec = match http_spec(request) {
        Ok(spec) => spec,
        Err(error) => return error_response(error),
    };
    let partial = !matches!(spec, ReadSpec::Default);
    let result = read(db, project, run, files, spec, capture).await;
    render_output(partial, result)
}

fn render_output(partial: bool, result: Result<Chunk, OutputError>) -> Response<Body> {
    let mut response = match result {
        Ok(chunk) => {
            let mut builder = Response::builder()
                .status(if partial {
                    StatusCode::PARTIAL_CONTENT
                } else {
                    StatusCode::OK
                })
                .header(CONTENT_TYPE, "application/octet-stream")
                .header("x-output-bytes-seen", chunk.total);
            if partial {
                builder = builder.header(
                    CONTENT_RANGE,
                    format!(
                        "bytes {}-{}/{}",
                        chunk.span.start,
                        chunk.span.end - 1,
                        chunk.total
                    ),
                );
            }
            match builder.body(Body::from(chunk.data)) {
                Ok(response) => response,
                Err(error) => error_response(DomainError::internal(error)),
            }
        }
        Err(OutputError::Unsatisfiable(total)) => {
            let mut response = StatusCode::RANGE_NOT_SATISFIABLE.into_response();
            if let Ok(value) = format!("bytes */{total}").parse() {
                response.headers_mut().insert(CONTENT_RANGE, value);
            }
            response
        }
        Err(OutputError::Domain(error)) => error_response(error),
    };
    let headers = response.headers_mut();
    headers.insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    set_safety_headers(headers);
    response
}

fn http_spec(request: &Parts) -> Result<ReadSpec, DomainError> {
    if request.uri.query().is_some_and(|query| {
        form_urlencoded::parse(query.as_bytes())
            .any(|(name, _)| matches!(name.as_ref(), "offset" | "limit"))
    }) {
        return Err(invalid_range());
    }
    ReadSpec::from_http(&request.headers)
}

fn error_response(error: DomainError) -> Response<Body> {
    let (status, body) = http::parts(&error);
    let mut response = crate::http::json_response(status, body);
    set_safety_headers(response.headers_mut());
    response
}

fn set_safety_headers(headers: &mut HeaderMap) {
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelled_read_buffer_stops_accepting_chunks() -> io::Result<()> {
        let (reply, response) = oneshot::channel();
        let mut buffer = ReadBuffer {
            reply: &reply,
            bytes: Vec::new(),
        };
        buffer.write_all(b"first chunk")?;
        drop(response);
        let error = buffer
            .write_all(b"after cancellation")
            .expect_err("cancelled read");
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
        assert_eq!(buffer.bytes, b"first chunk");
        Ok(())
    }
}
