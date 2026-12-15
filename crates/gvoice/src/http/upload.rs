//! Voice's part limits and multipart fields.

use axum::body::{Body, HttpBody as _};
use axum::http::HeaderMap;
use axum::http::header::CONTENT_TYPE;
use gobby_core::route_family::multipart::{
    MultipartConsumer, MultipartError, MultipartLimits, MultipartReader, PartHeaders, decode,
    options,
};
use std::future::poll_fn;
use std::pin::Pin;

const MAX_FIELDS: usize = 1000;
const MAX_FILES: usize = 1000;
const MAX_FIELD_BYTES: usize = 1024 * 1024;
// Allow form fields and framing above the audio limit while bounding the entire body.
const MULTIPART_ALLOWANCE: usize = 8 * 1024 * 1024;

#[derive(Default)]
pub(super) struct AudioForm {
    pub file: Option<AudioFile>,
    pub capability: Option<String>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub language: Option<String>,
    pub prompt: Option<String>,
}

pub(super) struct AudioFile {
    pub filename: String,
    pub content_type: String,
    pub bytes: Vec<u8>,
}

pub(super) enum UploadError {
    Invalid(&'static str),
    TooLarge(usize),
    RequestTooLarge(usize),
    TextInsteadOfFile(String),
    FileInsteadOfField(&'static str),
}

pub(super) async fn read(
    headers: &HeaderMap,
    mut body: Body,
    limit: usize,
) -> Result<AudioForm, UploadError> {
    let content_type = headers
        .get(CONTENT_TYPE)
        .map_or(&b""[..], |value| value.as_bytes());
    let (kind, parameters) = options(content_type);
    if !kind.eq_ignore_ascii_case(b"multipart/form-data") {
        return Ok(AudioForm::default());
    }
    let limits = MultipartLimits {
        boundary_bytes: 256,
        headers: 8,
        header_bytes: 4096 + 128,
    };
    let mut reader =
        MultipartReader::new(&parameters, limits, AudioParts::new(limit)).map_err(map_error)?;
    let body_limit = limit.saturating_add(MULTIPART_ALLOWANCE);
    let mut remaining = body_limit;
    while let Some(frame) = poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await {
        let frame =
            frame.map_err(|_| UploadError::Invalid("There was an error parsing the body"))?;
        if let Ok(data) = frame.into_data() {
            remaining = remaining
                .checked_sub(data.len())
                .ok_or(UploadError::RequestTooLarge(body_limit))?;
            reader.push(&data).map_err(map_error)?;
        }
    }
    let parts = reader.into_consumer();
    if let Some(reason) = parts.wrong_file {
        return Err(UploadError::TextInsteadOfFile(reason));
    }
    if let Some(field) = parts.wrong_fields.into_iter().flatten().next() {
        return Err(UploadError::FileInsteadOfField(field.name()));
    }
    Ok(parts.form)
}

fn map_error(error: MultipartError<UploadError>) -> UploadError {
    match error {
        MultipartError::MissingBoundary => UploadError::Invalid("Missing boundary in multipart."),
        MultipartError::MissingName => {
            UploadError::Invalid("The Content-Disposition header field \"name\" must be provided.")
        }
        MultipartError::Invalid => UploadError::Invalid("There was an error parsing the body"),
        MultipartError::Consumer(error) => error,
    }
}

#[derive(Clone, Copy)]
enum Field {
    Capability,
    Provider,
    Model,
    Language,
    Prompt,
}

impl Field {
    fn from_name(name: &str) -> Option<Self> {
        match name {
            "capability" => Some(Self::Capability),
            "provider" => Some(Self::Provider),
            "model" => Some(Self::Model),
            "language" => Some(Self::Language),
            "prompt" => Some(Self::Prompt),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Capability => "capability",
            Self::Provider => "provider",
            Self::Model => "model",
            Self::Language => "language",
            Self::Prompt => "prompt",
        }
    }

    fn store(self, form: &mut AudioForm, value: String) {
        let dest = match self {
            Self::Capability => &mut form.capability,
            Self::Provider => &mut form.provider,
            Self::Model => &mut form.model,
            Self::Language => &mut form.language,
            Self::Prompt => &mut form.prompt,
        };
        *dest = (!value.is_empty()).then_some(value);
    }
}

enum Part {
    File(AudioFile),
    Field(Field, bool, Vec<u8>),
    TextInsteadOfFile(bool, Vec<u8>),
    FileInsteadOfField(Field),
    IgnoredText(usize),
    IgnoredFile,
}

struct AudioParts {
    limit: usize,
    files: usize,
    fields: usize,
    current: Option<Part>,
    form: AudioForm,
    wrong_file: Option<String>,
    wrong_fields: [Option<Field>; 5],
}

impl AudioParts {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            files: 0,
            fields: 0,
            current: None,
            form: AudioForm::default(),
            wrong_file: None,
            wrong_fields: [None; 5],
        }
    }
}

impl MultipartConsumer for AudioParts {
    type Error = UploadError;

    fn begin(&mut self, headers: PartHeaders) -> Result<(), UploadError> {
        let field = Field::from_name(&headers.name);
        let is_audio = headers.name == "file";
        self.current = Some(if let Some(filename) = headers.filename {
            self.files += 1;
            if self.files > MAX_FILES {
                return Err(UploadError::Invalid(
                    "Too many files. Maximum number of files is 1000.",
                ));
            }
            match field {
                _ if is_audio => Part::File(AudioFile {
                    filename,
                    content_type: headers
                        .content_type
                        .filter(|value| !value.is_empty())
                        .unwrap_or_else(|| "audio/webm".into()),
                    bytes: Vec::new(),
                }),
                Some(field) => Part::FileInsteadOfField(field),
                None => Part::IgnoredFile,
            }
        } else {
            self.fields += 1;
            if self.fields > MAX_FIELDS {
                return Err(UploadError::Invalid(
                    "Too many fields. Maximum number of fields is 1000.",
                ));
            }
            match field {
                _ if is_audio => Part::TextInsteadOfFile(headers.utf8, Vec::new()),
                Some(field) => Part::Field(field, headers.utf8, Vec::new()),
                None => Part::IgnoredText(0),
            }
        });
        Ok(())
    }

    fn write(&mut self, bytes: &[u8]) -> Result<(), UploadError> {
        let part = self
            .current
            .as_mut()
            .ok_or(UploadError::Invalid("Invalid multipart data."))?;
        let text_len = match part {
            Part::File(file) => {
                if bytes.len() > self.limit.saturating_sub(file.bytes.len()) {
                    return Err(UploadError::TooLarge(self.limit));
                }
                file.bytes.extend_from_slice(bytes);
                return Ok(());
            }
            Part::Field(_, _, text) | Part::TextInsteadOfFile(_, text) => text.len(),
            Part::IgnoredText(size) => *size,
            Part::IgnoredFile | Part::FileInsteadOfField(_) => return Ok(()),
        };
        if bytes.len() > MAX_FIELD_BYTES.saturating_sub(text_len) {
            return Err(UploadError::Invalid(
                "Part exceeded maximum size of 1024KB.",
            ));
        }
        match part {
            Part::Field(_, _, text) | Part::TextInsteadOfFile(_, text) => {
                text.extend_from_slice(bytes)
            }
            Part::IgnoredText(size) => *size += bytes.len(),
            _ => {}
        }
        Ok(())
    }

    fn end(&mut self) -> Result<(), UploadError> {
        match self.current.take() {
            Some(Part::File(file)) => {
                self.form.file = Some(file);
                self.wrong_file = None;
            }
            Some(Part::TextInsteadOfFile(utf8, bytes)) => {
                self.form.file = None;
                let text = decode(&bytes, utf8);
                self.wrong_file = (!text.is_empty()).then_some(text);
            }
            Some(Part::Field(field, utf8, bytes)) => {
                field.store(&mut self.form, decode(&bytes, utf8));
                self.wrong_fields[field as usize] = None;
            }
            Some(Part::FileInsteadOfField(field)) => {
                self.wrong_fields[field as usize] = Some(field);
            }
            _ => {}
        }
        Ok(())
    }
}
