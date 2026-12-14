//! The upload form, parsed as Starlette and python-multipart parse it, with their limits and
//! their refusal texts.
//!
//! Only the fields an upload uses are kept. The `file` part goes to an unnamed temporary file,
//! and every other part is counted against its limits and dropped.

use std::collections::HashMap;
use std::fs::File;
use std::future::poll_fn;
use std::io::{Seek as _, Write as _};
use std::pin::Pin;

use axum::body::{Body, HttpBody as _};
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, StatusCode};

use crate::user_document::{Refused, blocking};

const MAX_FILES: usize = 1000;
const MAX_FIELDS: usize = 1000;
/// The largest part that is not a file, and the largest urlencoded field.
const MAX_PART_BYTES: usize = 1024 * 1024;
const MAX_PART_HEADERS: usize = 8;
/// The longest header line of a part, without its CRLF.
const MAX_HEADER_BYTES: usize = 4096 + 128;
const MAX_BOUNDARY_BYTES: usize = 256;

/// The fields an upload uses. A field sent twice has its last value.
#[derive(Debug, Default)]
pub struct Form {
    pub file: Option<Upload>,
    pub draft_id: Option<String>,
    pub project_id: Option<String>,
}

/// The `file` part. Its bytes are read from the start of `spool`.
#[derive(Debug)]
pub struct Upload {
    pub filename: String,
    pub content_type: Option<String>,
    pub spool: File,
    pub size: u64,
}

fn refuse(detail: impl Into<String>) -> Refused {
    Refused::Detail(StatusCode::BAD_REQUEST, detail.into())
}

fn invalid() -> Refused {
    refuse("Invalid multipart data.")
}

fn too_many_fields() -> Refused {
    refuse(format!(
        "Too many fields. Maximum number of fields is {MAX_FIELDS}."
    ))
}

/// Reads the request's whole form. A body that is no form is not read and has no fields.
pub async fn read(headers: &HeaderMap, mut body: Body) -> Result<Form, Refused> {
    let content_type = headers
        .get(CONTENT_TYPE)
        .map_or(&b""[..], |value| value.as_bytes());
    let (kind, parameters) = options(content_type);
    let mut parser = match kind.as_slice() {
        b"multipart/form-data" => Parser::Multipart(Box::new(Multipart::new(&parameters)?)),
        b"application/x-www-form-urlencoded" => Parser::Urlencoded(Urlencoded::default()),
        _ => return Ok(Form::default()),
    };
    while let Some(frame) = poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await {
        let frame = frame.map_err(|_| refuse("Attachment body was not read"))?;
        let Ok(data) = frame.into_data() else {
            continue;
        };
        parser = blocking(move || {
            parser.push(&data)?;
            Ok(parser)
        })
        .await?;
    }
    parser.finish()
}

enum Parser {
    Multipart(Box<Multipart>),
    Urlencoded(Urlencoded),
}

impl Parser {
    fn push(&mut self, data: &[u8]) -> Result<(), Refused> {
        match self {
            Self::Multipart(parser) => parser.push(data),
            Self::Urlencoded(parser) => parser.push(data),
        }
    }

    /// An unfinished multipart part is dropped, and the body's end is not an error.
    fn finish(self) -> Result<Form, Refused> {
        match self {
            Self::Multipart(parser) => Ok(parser.form),
            Self::Urlencoded(mut parser) => {
                parser.end_field()?;
                Ok(Form::default())
            }
        }
    }
}

/// A urlencoded form. It can carry no file, so its fields are only held to their limits.
#[derive(Default)]
struct Urlencoded {
    fields: usize,
    /// The open field's name and value bytes, and whether its `=` was seen.
    open: Option<(usize, bool)>,
}

impl Urlencoded {
    fn push(&mut self, data: &[u8]) -> Result<(), Refused> {
        for &byte in data {
            if byte == b'&' {
                self.end_field()?;
                continue;
            }
            let (size, named) = self.open.get_or_insert_default();
            if byte == b'=' && !*named {
                *named = true;
                continue;
            }
            *size += 1;
            if *size > MAX_PART_BYTES {
                return Err(refuse(format!(
                    "Field exceeded maximum size of {}KB.",
                    MAX_PART_BYTES / 1024
                )));
            }
        }
        Ok(())
    }

    fn end_field(&mut self) -> Result<(), Refused> {
        if self.open.take().is_some() {
            self.fields += 1;
            if self.fields > MAX_FIELDS {
                return Err(too_many_fields());
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Start,
    /// A body that begins with a line break is skipped up to its first `-`.
    Preamble,
    Boundary,
    Headers,
    Data,
    /// Everything after the closing boundary is ignored.
    End,
}

/// The part being read.
struct Part {
    name: String,
    size: u64,
    content: Content,
}

enum Content {
    Text(Vec<u8>),
    File {
        filename: String,
        content_type: Option<String>,
        /// Absent for a file no upload uses.
        spool: Option<File>,
    },
}

impl Part {
    fn write(&mut self, data: &[u8]) -> Result<(), Refused> {
        self.size += data.len() as u64;
        match &mut self.content {
            Content::Text(value) => {
                if self.size > MAX_PART_BYTES as u64 {
                    return Err(refuse(format!(
                        "Part exceeded maximum size of {}KB.",
                        MAX_PART_BYTES / 1024
                    )));
                }
                if matches!(self.name.as_str(), "draft_id" | "project_id") {
                    value.extend_from_slice(data);
                }
            }
            Content::File { spool, .. } => {
                if let Some(spool) = spool {
                    spool.write_all(data).map_err(spool_failed)?;
                }
            }
        }
        Ok(())
    }
}

fn spool_failed(error: std::io::Error) -> Refused {
    Refused::Internal(format!("attachment spool failed: {error}"))
}

struct Multipart {
    /// The line break, the two hyphens and the boundary.
    delimiter: Vec<u8>,
    utf8: bool,
    state: State,
    /// Received bytes. Those before `at` are consumed.
    buffer: Vec<u8>,
    at: usize,
    files: usize,
    fields: usize,
    headers: usize,
    disposition: Vec<u8>,
    content_type: Option<Vec<u8>>,
    part: Option<Part>,
    form: Form,
}

impl Multipart {
    fn new(parameters: &HashMap<Vec<u8>, Vec<u8>>) -> Result<Self, Refused> {
        let boundary = parameters
            .get(&b"boundary"[..])
            .ok_or_else(|| refuse("Missing boundary in multipart."))?;
        if boundary.len() > MAX_BOUNDARY_BYTES {
            return Err(invalid());
        }
        let utf8 = parameters.get(&b"charset"[..]).is_none_or(|charset| {
            let charset = charset.to_ascii_lowercase();
            matches!(charset.as_slice(), b"utf-8" | b"utf8" | b"utf_8")
        });
        Ok(Self {
            delimiter: [b"\r\n--", boundary.as_slice()].concat(),
            utf8,
            state: State::Start,
            buffer: Vec::new(),
            at: 0,
            files: 0,
            fields: 0,
            headers: 0,
            disposition: Vec::new(),
            content_type: None,
            part: None,
            form: Form::default(),
        })
    }

    fn push(&mut self, data: &[u8]) -> Result<(), Refused> {
        self.buffer.extend_from_slice(data);
        while self.step()? {}
        self.buffer.drain(..self.at);
        self.at = 0;
        Ok(())
    }

    /// Consumes what it can. False once the rest needs more bytes.
    fn step(&mut self) -> Result<bool, Refused> {
        match self.state {
            State::Start => {
                let Some(first) = self.buffer.get(self.at) else {
                    return Ok(false);
                };
                self.state = if matches!(first, b'\r' | b'\n') {
                    State::Preamble
                } else {
                    State::Boundary
                };
                Ok(true)
            }
            State::Preamble => {
                let rest = &self.buffer[self.at..];
                let hyphen = rest.iter().position(|&byte| byte == b'-');
                self.at += hyphen.unwrap_or(rest.len());
                if hyphen.is_some() {
                    self.state = State::Boundary;
                }
                Ok(hyphen.is_some())
            }
            State::Boundary => self.opening_boundary(),
            State::Headers => self.header_line(),
            State::Data => self.part_data(),
            State::End => {
                self.at = self.buffer.len();
                Ok(false)
            }
        }
    }

    fn opening_boundary(&mut self) -> Result<bool, Refused> {
        let opening = &self.delimiter[2..];
        let rest = &self.buffer[self.at..];
        let seen = rest.len().min(opening.len());
        if rest[..seen] != opening[..seen] {
            return Err(invalid());
        }
        let after = &rest[seen..rest.len().min(opening.len() + 2)];
        self.state = match after {
            b"\r\n" => State::Headers,
            b"--" => State::End,
            b"" | b"\r" | b"-" => return Ok(false),
            _ => return Err(invalid()),
        };
        self.at += seen + 2;
        Ok(true)
    }

    fn header_line(&mut self) -> Result<bool, Refused> {
        let rest = &self.buffer[self.at..];
        match rest {
            [] | [b'\r'] => return Ok(false),
            [b'\r', b'\n', ..] => {
                self.at += 2;
                self.begin_part()?;
                self.state = State::Data;
                return Ok(true);
            }
            [b'\r', ..] => return Err(invalid()),
            _ => {}
        }
        if self.headers == MAX_PART_HEADERS {
            return Err(invalid());
        }
        let colon = rest.iter().position(|&byte| byte == b':');
        let name = &rest[..colon.unwrap_or(rest.len())];
        if name.is_empty() || !name.iter().all(|&byte| is_token(byte)) {
            return Err(invalid());
        }
        let end = rest.iter().position(|&byte| byte == b'\r');
        if end.unwrap_or(rest.len()) > MAX_HEADER_BYTES {
            return Err(invalid());
        }
        // A token holds no CR, so a line that ends has its colon.
        let (Some(colon), Some(end)) = (colon, end) else {
            return Ok(false);
        };
        match rest.get(end + 1) {
            None => return Ok(false),
            Some(b'\n') => {}
            Some(_) => return Err(invalid()),
        }
        let value = &rest[colon + 1..end];
        let spaces = value.iter().take_while(|&&byte| byte == b' ').count();
        let value = value[spaces..].to_vec();
        if name.eq_ignore_ascii_case(b"content-disposition") {
            self.disposition = value;
        } else if name.eq_ignore_ascii_case(b"content-type") {
            // Starlette reads a repeated header's first value.
            self.content_type.get_or_insert(value);
        }
        self.headers += 1;
        self.at += end + 2;
        Ok(true)
    }

    /// Opens the part its headers describe.
    fn begin_part(&mut self) -> Result<(), Refused> {
        self.headers = 0;
        let (_, parameters) = options(&std::mem::take(&mut self.disposition));
        let content_type = self.content_type.take();
        let name = parameters.get(&b"name"[..]).ok_or_else(|| {
            refuse("The Content-Disposition header field \"name\" must be provided.")
        })?;
        let name = decode(name, self.utf8);
        let content = if let Some(filename) = parameters.get(&b"filename"[..]) {
            self.files += 1;
            if self.files > MAX_FILES {
                return Err(refuse(format!(
                    "Too many files. Maximum number of files is {MAX_FILES}."
                )));
            }
            let spool = if name == "file" {
                Some(tempfile::tempfile().map_err(spool_failed)?)
            } else {
                None
            };
            Content::File {
                filename: decode(filename, self.utf8),
                content_type: content_type.map(|value| decode(&value, false)),
                spool,
            }
        } else {
            self.fields += 1;
            if self.fields > MAX_FIELDS {
                return Err(too_many_fields());
            }
            Content::Text(Vec::new())
        };
        self.part = Some(Part {
            name,
            size: 0,
            content,
        });
        Ok(())
    }

    fn part_data(&mut self) -> Result<bool, Refused> {
        let part = self.part.as_mut().ok_or_else(invalid)?;
        let rest = &self.buffer[self.at..];
        let length = self.delimiter.len();
        let Some(found) = find(rest, &self.delimiter) else {
            // The end may hold the start of a delimiter. Only its first byte is a CR.
            let tail = rest.len().saturating_sub(length - 1);
            let data = rest[tail..]
                .iter()
                .rposition(|&byte| byte == b'\r')
                .map(|cr| tail + cr)
                .filter(|&cr| self.delimiter.starts_with(&rest[cr..]))
                .unwrap_or(rest.len());
            part.write(&rest[..data])?;
            self.at += data;
            return Ok(false);
        };
        let after = &rest[found + length..rest.len().min(found + length + 2)];
        let next = match after {
            b"\r\n" => State::Headers,
            b"--" => State::End,
            b"" | b"\r" | b"-" => {
                part.write(&rest[..found])?;
                self.at += found;
                return Ok(false);
            }
            // The delimiter's bytes were data.
            _ => {
                part.write(&rest[..found + length])?;
                self.at += found + length;
                return Ok(true);
            }
        };
        part.write(&rest[..found])?;
        self.at += found + length + 2;
        self.state = next;
        self.end_part()?;
        Ok(true)
    }

    fn end_part(&mut self) -> Result<(), Refused> {
        let Some(part) = self.part.take() else {
            return Ok(());
        };
        let (file, text) = match part.content {
            Content::Text(value) => (None, Some(decode(&value, self.utf8))),
            Content::File {
                filename,
                content_type,
                spool: Some(mut spool),
            } => {
                spool.rewind().map_err(spool_failed)?;
                let upload = Upload {
                    filename,
                    content_type,
                    spool,
                    size: part.size,
                };
                (Some(upload), None)
            }
            Content::File { spool: None, .. } => (None, None),
        };
        match part.name.as_str() {
            "file" => self.form.file = file,
            "draft_id" => self.form.draft_id = text,
            "project_id" => self.form.project_id = text,
            _ => {}
        }
        Ok(())
    }
}

/// Where `needle`, which begins with a CR, starts in `haystack`.
fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    let mut from = 0;
    while let Some(cr) = haystack[from..].iter().position(|&byte| byte == b'\r') {
        from += cr;
        if haystack[from..].starts_with(needle) {
            return Some(from);
        }
        from += 1;
    }
    None
}

fn is_token(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte)
}

/// The text of a form value: UTF-8 when the form declares it, and Latin-1 otherwise or when the
/// bytes are not UTF-8.
fn decode(bytes: &[u8], utf8: bool) -> String {
    match std::str::from_utf8(bytes) {
        Ok(text) if utf8 => text.to_owned(),
        _ => bytes.iter().copied().map(char::from).collect(),
    }
}

/// A header's value and its parameters, as python-multipart's `parse_options_header` reads them.
/// The value is lowercased only when it has no parameters. An RFC 2231 parameter is ignored.
fn options(header: &[u8]) -> (Vec<u8>, HashMap<Vec<u8>, Vec<u8>>) {
    if !header.contains(&b';') {
        return (header.trim_ascii().to_ascii_lowercase(), HashMap::new());
    }
    let mut segments = Vec::new();
    let (mut start, mut quoted) = (0, false);
    for (index, &byte) in header.iter().enumerate() {
        if byte == b'"' && !header[..index].ends_with(b"\\") {
            quoted = !quoted;
        } else if byte == b';' && !quoted {
            segments.push(header[start..index].trim_ascii());
            start = index + 1;
        }
    }
    segments.push(header[start..].trim_ascii());

    let mut parameters = HashMap::new();
    for segment in &segments[1..] {
        let (key, value) = match segment.iter().position(|&byte| byte == b'=') {
            Some(equals) => (
                segment[..equals].trim_ascii().to_ascii_lowercase(),
                segment[equals + 1..].trim_ascii(),
            ),
            None => (segment.to_vec(), &b""[..]),
        };
        if key.contains(&b'*') {
            continue;
        }
        let mut value = match value {
            [b'"', inner @ .., b'"'] => unescape(&unescape(inner, b'\\'), b'"'),
            _ => value.to_vec(),
        };
        // Internet Explorer sent a file's full path.
        let full_path = value.get(1..3) == Some(b":\\") || value.starts_with(b"\\\\");
        if key == b"filename" && full_path {
            value = value
                .rsplit(|&byte| byte == b'\\')
                .next()
                .unwrap_or_default()
                .to_vec();
        }
        parameters.insert(key, value);
    }
    (segments[0].to_vec(), parameters)
}

/// `value` with each backslash before `escaped` removed.
fn unescape(value: &[u8], escaped: u8) -> Vec<u8> {
    let mut plain = Vec::with_capacity(value.len());
    let mut rest = value;
    while let Some((&byte, tail)) = rest.split_first() {
        if byte == b'\\' && tail.first() == Some(&escaped) {
            plain.push(escaped);
            rest = &tail[1..];
        } else {
            plain.push(byte);
            rest = tail;
        }
    }
    plain
}

#[cfg(test)]
mod tests {
    use std::io::Read as _;

    use super::*;

    fn parse(chunks: &[&[u8]]) -> Result<Form, Refused> {
        let (_, parameters) = options(b"multipart/form-data; boundary=b");
        let mut parser = Parser::Multipart(Box::new(Multipart::new(&parameters)?));
        for chunk in chunks {
            parser.push(chunk)?;
        }
        parser.finish()
    }

    fn bytes(upload: &mut Upload) -> Vec<u8> {
        let mut bytes = Vec::new();
        upload.spool.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes.len() as u64, upload.size);
        bytes
    }

    fn refusal(outcome: Result<Form, Refused>) -> String {
        match outcome {
            Err(Refused::Detail(StatusCode::BAD_REQUEST, detail)) => detail,
            other => panic!("expected a 400, got {other:?}"),
        }
    }

    const FILE: &str = "Content-Disposition: form-data; name=\"file\"; filename=\"a.bin\"\r\n";
    const INVALID: &str = "Invalid multipart data.";

    /// Data that holds near-boundaries, split at every offset and byte by byte.
    #[test]
    fn a_body_parses_alike_however_it_is_split() {
        let data = b"\r\n--\r\n--bx\r\n--b-\r\n--b\r\r\r\n-\r\r\n--c\x00\xff\r";
        let mut body = format!("--b\r\n{FILE}content-type:  text/x-a; q=1\r\n\r\n").into_bytes();
        body.extend_from_slice(data);
        body.extend_from_slice(
            b"\r\n--b\r\nContent-Disposition: form-data; name=project_id\r\n\r\np\xc3\xa9\r\n--b--\r\nepilogue\r\n--b\r\n",
        );
        let check = |chunks: &[&[u8]]| {
            let mut form = parse(chunks).unwrap();
            let file = form.file.as_mut().unwrap();
            assert_eq!(file.filename, "a.bin");
            assert_eq!(file.content_type.as_deref(), Some("text/x-a; q=1"));
            assert_eq!(bytes(file), data);
            assert_eq!(form.project_id.as_deref(), Some("p\u{e9}"));
            assert_eq!(form.draft_id, None);
        };
        check(&body.chunks(1).collect::<Vec<_>>());
        for split in 0..=body.len() {
            check(&[&body[..split], &body[split..]]);
        }
    }

    #[test]
    fn a_truncated_body_drops_its_unfinished_part() {
        let body = format!(
            "\r\npreamble--b\r\nContent-Disposition: form-data; name=\"draft_id\"\r\n\r\nd\r\n--b\r\n{FILE}\r\nbytes\r\n--b"
        );
        // Python skips a leading line break and what follows it up to the first hyphen.
        let form = parse(&[body.as_bytes()]).unwrap();
        assert_eq!(form.draft_id.as_deref(), Some("d"));
        assert!(form.file.is_none());
        assert!(parse(&[]).unwrap().file.is_none());
        assert!(parse(&[b"--b--"]).unwrap().file.is_none());
    }

    #[test]
    fn the_last_of_a_repeated_field_wins() {
        let file = |data: &str| format!("--b\r\n{FILE}\r\n{data}\r\n");
        let text = "--b\r\nContent-Disposition: form-data; name=\"file\"\r\n\r\ntext\r\n";
        let last_file = format!("{}{text}{}--b--", file("one"), file("two"));
        let mut form = parse(&[last_file.as_bytes()]).unwrap();
        assert_eq!(bytes(form.file.as_mut().unwrap()), b"two");
        let last_text = format!("{}{text}--b--", file("one"));
        assert!(parse(&[last_text.as_bytes()]).unwrap().file.is_none());
    }

    #[test]
    fn malformed_bodies_are_refused() {
        for body in [
            "x",
            "--c",
            "--bx",
            "--b-x",
            "--b\r\n: v\r\n",
            "--b\r\nbad name: v\r\n",
            "--b\r\nname: v\rx",
            "--b\r\n\rx",
        ] {
            assert_eq!(refusal(parse(&[body.as_bytes()])), INVALID, "{body:?}");
        }
        assert_eq!(
            refusal(parse(&[b"--b\r\nContent-Type: text/plain\r\n\r\n"])),
            "The Content-Disposition header field \"name\" must be provided."
        );
        let too_long = [b"boundary".to_vec(), vec![b'b'; MAX_BOUNDARY_BYTES + 1]];
        let parameters = HashMap::from([too_long.into()]);
        assert_eq!(
            Multipart::new(&parameters).err(),
            Some(invalid()),
            "boundary over its limit"
        );
        assert_eq!(
            Multipart::new(&HashMap::new()).err(),
            Some(refuse("Missing boundary in multipart."))
        );
    }

    #[test]
    fn each_limit_admits_its_last_value() {
        let named = |extra: String| format!("--b\r\n{FILE}{extra}\r\n\r\n--b--");
        let headers = |count: usize| named("X: y\r\n".repeat(count - 1));
        assert!(parse(&[headers(8).as_bytes()]).unwrap().file.is_some());
        assert_eq!(refusal(parse(&[headers(9).as_bytes()])), INVALID);

        let line = |length: usize| named(format!("X: {}\r\n", "y".repeat(length - 3)));
        assert!(parse(&[line(4224).as_bytes()]).unwrap().file.is_some());
        assert_eq!(refusal(parse(&[line(4225).as_bytes()])), INVALID);
        let unended = format!("--b\r\n{}", "n".repeat(4225));
        assert_eq!(refusal(parse(&[unended.as_bytes()])), INVALID);

        let parts = |count: usize, part: &str| format!("{}--b--", part.repeat(count));
        let file = "--b\r\nContent-Disposition: form-data; name=f; filename=f\r\n\r\n\r\n";
        assert!(parse(&[parts(1000, file).as_bytes()]).is_ok());
        assert_eq!(
            refusal(parse(&[parts(1001, file).as_bytes()])),
            "Too many files. Maximum number of files is 1000."
        );
        let field = "--b\r\nContent-Disposition: form-data; name=f\r\n\r\n\r\n";
        assert!(parse(&[parts(1000, field).as_bytes()]).is_ok());
        assert_eq!(
            refusal(parse(&[parts(1001, field).as_bytes()])),
            "Too many fields. Maximum number of fields is 1000."
        );

        let text = |length: usize| {
            format!(
                "--b\r\nContent-Disposition: form-data; name=f\r\n\r\n{}\r\n--b--",
                "t".repeat(length)
            )
        };
        assert!(parse(&[text(MAX_PART_BYTES).as_bytes()]).is_ok());
        assert_eq!(
            refusal(parse(&[text(MAX_PART_BYTES + 1).as_bytes()])),
            "Part exceeded maximum size of 1024KB."
        );
    }

    #[test]
    fn a_urlencoded_form_is_held_to_its_limits() {
        let parse = |body: String| {
            let mut parser = Parser::Urlencoded(Urlencoded::default());
            parser.push(body.as_bytes())?;
            parser.finish()
        };
        let value = |length: usize| format!("&&a={}&", "=".repeat(length - 1));
        assert!(parse(value(MAX_PART_BYTES)).unwrap().file.is_none());
        assert_eq!(
            refusal(parse(value(MAX_PART_BYTES + 1))),
            "Field exceeded maximum size of 1024KB."
        );
        assert!(parse("a&".repeat(999) + "file=x").unwrap().file.is_none());
        assert_eq!(
            refusal(parse("a&".repeat(1000) + "=")),
            "Too many fields. Maximum number of fields is 1000."
        );
    }

    #[test]
    fn header_parameters_match_python_multipart() {
        let (kind, parameters) = options(
            br#"Form-Data ; NAME = "a;\"b\\c" ; filename*=UTF-8''x; filename="C:\dir\f.txt"; flag; q=1;q=2"#,
        );
        assert_eq!(kind, b"Form-Data");
        let get = |key: &str| parameters.get(key.as_bytes()).map(Vec::as_slice);
        assert_eq!(get("name"), Some(&br#"a;"b\c"#[..]));
        assert_eq!(get("filename"), Some(&b"f.txt"[..]));
        assert_eq!(get("filename*"), None);
        assert_eq!(get("flag"), Some(&b""[..]));
        assert_eq!(get("q"), Some(&b"2"[..]));
        assert_eq!(options(b" Multipart/Form-Data ").0, b"multipart/form-data");
        assert_eq!(decode(b"\xc3\xa9", true), "\u{e9}");
        assert_eq!(decode(b"\xe9", true), "\u{e9}");
        assert_eq!(decode(b"\xc3\xa9", false), "\u{c3}\u{a9}");
    }
}
