//! Daemon-local scratch attachments for terminal proxy messages.

use std::ffi::OsStr;
use std::fmt::Write as _;
use std::io::{self, Read};
use std::path::Path;

use base64::{
    alphabet,
    engine::general_purpose::{GeneralPurpose, PAD},
    read::DecoderReader,
};
use gobby_core::files_home::{Cancel, FilesHomeError, held_folder::HeldFolder};
use serde_json::Value;
use thiserror::Error;
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

const MAX_COUNT: usize = 10;
const MAX_FILE: u64 = 25 * 1024 * 1024;
const MAX_TOTAL: u64 = MAX_COUNT as u64 * MAX_FILE;
const MAX_NAME: usize = 120;
const BASE64: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    PAD.with_decode_allow_trailing_bits(true),
);

#[derive(Debug, Error)]
pub enum CliAttachmentError {
    #[error("{0}")]
    Invalid(String),
    #[error(transparent)]
    Storage(#[from] FilesHomeError),
    #[error("attachment batch failed: {cause}; rollback failed: {cleanup}")]
    Rollback {
        cause: FilesHomeError,
        cleanup: FilesHomeError,
    },
}

struct Attachment<'a> {
    name: String,
    encoded: &'a [u8],
}

/// Prepares a terminal message using a trusted daemon home and a server-generated batch ID.
/// Run this synchronous filesystem operation off the async executor.
pub fn prepare_cli_attachments(
    gobby_home: &Path,
    session_id: Uuid,
    batch_id: Uuid,
    content: &str,
    attachments: &[Value],
    cancel: &Cancel,
) -> Result<String, CliAttachmentError> {
    if attachments.is_empty() {
        return Ok(content.into());
    }
    let prepared = validate_batch(attachments, cancel)?;

    let root = gobby_home.canonicalize().map_err(FilesHomeError::from)?;
    let session = session_id.to_string();
    let mut folder = HeldFolder::hold(&root)?;
    for part in ["attachments", "attached-sessions", &session] {
        folder = folder.create_folder(OsStr::new(part))?;
    }
    let names = store_batch(&folder, batch_id, &prepared, cancel)?;
    let directory = gobby_home
        .join("attachments/attached-sessions")
        .join(session);
    Ok(append_paths(content, &directory, &names))
}

fn validate_batch<'a>(
    attachments: &'a [Value],
    cancel: &Cancel,
) -> Result<Vec<Attachment<'a>>, CliAttachmentError> {
    if attachments.len() > MAX_COUNT {
        return Err(CliAttachmentError::Invalid(format!(
            "Too many attachments: maximum is {MAX_COUNT}"
        )));
    }
    let mut prepared = Vec::with_capacity(attachments.len());
    let mut declared_total = 0;
    let mut decoded_total = 0;
    for item in attachments {
        check_cancel(cancel)?;
        let item = item.as_object().ok_or_else(|| {
            CliAttachmentError::Invalid("Attachment entries must be objects".into())
        })?;
        let first = |key: &str, fallback: &str| {
            item.get(key)
                .filter(|value| is_truthy(value))
                .or_else(|| item.get(fallback))
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
        };
        let name = safe_name(first("name", "filename").unwrap_or("attachment"));
        let data = first("base64", "data").ok_or_else(|| {
            CliAttachmentError::Invalid(format!("Attachment {name:?} is missing base64 content"))
        })?;
        let encoded = if data.trim_start().starts_with("data:") {
            data.split_once(',').map_or(data, |(_, body)| body)
        } else {
            data
        }
        .as_bytes();
        let declared = item
            .get("size")
            .filter(|value| !value.is_null())
            .map(|value| {
                value.as_u64().ok_or_else(|| {
                    CliAttachmentError::Invalid(format!(
                        "Attachment {name:?} has invalid size metadata"
                    ))
                })
            })
            .transpose()?;
        if declared.is_some_and(|size| size > MAX_FILE) {
            return Err(too_large(&name));
        }
        // Consume the immutable encoded input once without allocating decoded bytes.
        // The second pass streams it into private files only after every item passes.
        let mut decoder = DecoderReader::new(encoded, &BASE64).take(MAX_FILE + 1);
        let decoded = io::copy(&mut decoder, &mut io::sink()).map_err(|_| {
            CliAttachmentError::Invalid(format!("Attachment {name:?} has invalid base64 content"))
        })?;
        if decoded > MAX_FILE {
            return Err(too_large(&name));
        }
        declared_total += declared.unwrap_or(decoded);
        decoded_total += decoded;
        if declared_total > MAX_TOTAL || decoded_total > MAX_TOTAL {
            return Err(CliAttachmentError::Invalid(
                "Attachments exceed 250 MB total".into(),
            ));
        }
        prepared.push(Attachment { name, encoded });
    }
    Ok(prepared)
}

// Match the Python alias selection before validating the chosen value's type.
fn is_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64() != Some(0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
}

fn too_large(name: &str) -> CliAttachmentError {
    CliAttachmentError::Invalid(format!("Attachment {name:?} exceeds 25 MB"))
}

fn safe_name(raw: &str) -> String {
    let mut cleaned = String::new();
    for ch in raw.chars().filter(|ch| *ch != '\0').nfc() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-') {
            cleaned.push(ch);
        } else if !cleaned.ends_with('_') {
            cleaned.push('_');
        }
    }
    let name = cleaned
        .trim_matches(['_', '-'])
        .trim_start_matches('.')
        .trim_end_matches(['_', '-']);
    if name.is_empty() {
        return "attachment".into();
    }
    if name.len() <= MAX_NAME {
        return name.into();
    }
    let suffix = Path::new(name)
        .extension()
        .and_then(OsStr::to_str)
        .filter(|part| !part.is_empty() && part.len() < MAX_NAME - 1);
    if let Some(suffix) = suffix {
        let stem = name[..MAX_NAME - suffix.len() - 1].trim_end_matches(['.', '_', '-']);
        return format!("{stem}.{suffix}");
    }
    name[..MAX_NAME].trim_end_matches(['.', '_', '-']).into()
}

fn check_cancel(cancel: &Cancel) -> Result<(), FilesHomeError> {
    if cancel.is_cancelled() {
        Err(FilesHomeError::Cancelled)
    } else {
        Ok(())
    }
}

fn store_batch(
    folder: &HeldFolder,
    batch_id: Uuid,
    prepared: &[Attachment<'_>],
    cancel: &Cancel,
) -> Result<Vec<String>, CliAttachmentError> {
    let mut owned = Vec::with_capacity(prepared.len());
    let written = (|| -> Result<(), FilesHomeError> {
        for (index, attachment) in prepared.iter().enumerate() {
            check_cancel(cancel)?;
            let name = format!("{}_{index}_{}", batch_id.simple(), attachment.name);
            let stage = format!(".{}.part", Uuid::new_v4().simple());
            let mut file = folder.create(OsStr::new(&stage))?;
            owned.push(stage.clone());
            let mut decoder = DecoderReader::new(attachment.encoded, &BASE64);
            io::copy(&mut decoder, &mut file)?;
            file.sync_all()?;
            drop(file);
            check_cancel(cancel)?;
            folder.rename_new(OsStr::new(&stage), OsStr::new(&name))?;
            owned[index] = name;
        }
        Ok(())
    })();
    if let Err(cause) = written {
        let mut cleanup = None;
        for name in owned.iter().rev() {
            if let Err(error) = folder.remove(OsStr::new(name)) {
                cleanup.get_or_insert(error);
            }
        }
        return Err(match cleanup {
            Some(cleanup) => CliAttachmentError::Rollback { cause, cleanup },
            None => cause.into(),
        });
    }
    Ok(owned)
}

fn append_paths(content: &str, directory: &Path, names: &[String]) -> String {
    let mut prompt = content.trim_end().to_owned();
    if !prompt.is_empty() {
        prompt.push_str("\n\n");
    }
    prompt.push_str("Attachments:");
    for name in names {
        let path = directory.join(name);
        let _ = write!(&mut prompt, "\n{}", path.display());
    }
    prompt
}
