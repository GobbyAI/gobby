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

use gobby_core::route_family::multipart::{
    MultipartConsumer, MultipartError, MultipartLimits, MultipartReader, PartHeaders, decode,
    options,
};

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
            Self::Multipart(parser) => Ok(parser.reader.into_consumer().form),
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

/// The part being read.
struct Part {
    name: String,
    utf8: bool,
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
    reader: MultipartReader<AttachmentParts>,
}

impl Multipart {
    fn new(parameters: &HashMap<Vec<u8>, Vec<u8>>) -> Result<Self, Refused> {
        let limits = MultipartLimits {
            boundary_bytes: MAX_BOUNDARY_BYTES,
            headers: MAX_PART_HEADERS,
            header_bytes: MAX_HEADER_BYTES,
        };
        let reader = MultipartReader::new(parameters, limits, AttachmentParts::default())
            .map_err(multipart_refusal)?;
        Ok(Self { reader })
    }

    fn push(&mut self, data: &[u8]) -> Result<(), Refused> {
        self.reader.push(data).map_err(multipart_refusal)
    }
}

fn multipart_refusal(error: MultipartError<Refused>) -> Refused {
    match error {
        MultipartError::MissingBoundary => refuse("Missing boundary in multipart."),
        MultipartError::MissingName => {
            refuse("The Content-Disposition header field \"name\" must be provided.")
        }
        MultipartError::Invalid => invalid(),
        MultipartError::Consumer(refusal) => refusal,
    }
}

#[derive(Default)]
struct AttachmentParts {
    files: usize,
    fields: usize,
    part: Option<Part>,
    form: Form,
}

impl MultipartConsumer for AttachmentParts {
    type Error = Refused;

    fn begin(&mut self, headers: PartHeaders) -> Result<(), Refused> {
        let PartHeaders {
            name,
            filename,
            content_type,
            utf8,
        } = headers;
        let content = if let Some(filename) = filename {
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
                filename,
                content_type,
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
            utf8,
            size: 0,
            content,
        });
        Ok(())
    }

    fn write(&mut self, bytes: &[u8]) -> Result<(), Refused> {
        self.part.as_mut().ok_or_else(invalid)?.write(bytes)
    }

    fn end(&mut self) -> Result<(), Refused> {
        let Some(part) = self.part.take() else {
            return Ok(());
        };
        let (file, text) = match part.content {
            Content::Text(value) => (None, Some(decode(&value, part.utf8))),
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
