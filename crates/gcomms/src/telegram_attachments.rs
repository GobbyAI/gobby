//! Telegram attachments: sending a stored file with a message and downloading an inbound
//! message's file (Python's `TelegramAdapter.send_attachment` and
//! `_download_inbound_attachment` in `src/gobby/communications/adapters/telegram.py`).
//!
//! Differences from Python: a `file_path` from `getFile` that could leave the bot's file
//! directory or change the download URL is refused before any download; the download goes to
//! the client's own API root; an oversized file is refused while it arrives, against the
//! caller's cap; and the file is published at `into` only once complete. No error or log line
//! carries the bot token or a URL.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use reqwest::Url;
use reqwest::multipart::{Form, Part};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;

use crate::adapter::{
    AdapterError, FetchedAttachment, InboundAttachment, OutboundAttachment, OutboundMessage,
};
use crate::telegram_adapter::{
    TelegramAdapter, http_error, outbound_thread_id, platform_error, py_str, truthy,
};
use crate::telegram_formatting::labeled_chunks;
use crate::telegram_http::{TelegramHttp, TelegramHttpError, with_retries};

/// The longest caption Telegram takes on a media message.
const CAPTION_LIMIT: usize = 1024;
const UNKNOWN_ERROR: &str = "unknown Telegram API error";
const UNSAFE_FILE_PATH: &str =
    "Telegram getFile returned a file_path that is not a plain relative path";

/// Numbers each download's temporary file, so two downloads never share one.
static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

/// Sends `bytes` as a photo, a voice note or a document, its caption the message's first
/// labeled chunk; any further chunks follow as messages. The media message's id. Each retry
/// builds its part from the same slice; nothing is reopened.
pub(crate) async fn send_attachment(
    adapter: &TelegramAdapter,
    http: &TelegramHttp,
    message: &OutboundMessage,
    attachment: &OutboundAttachment,
    bytes: &[u8],
) -> Result<Option<String>, AdapterError> {
    let chat_id = message.platform_destination.as_str();
    if chat_id.is_empty() {
        return Err(platform_error(
            "No platform_destination provided in message metadata for telegram",
        ));
    }
    let metadata = &message.metadata;
    let content_type = attachment.content_type.as_str();
    let voice = content_type == "audio/ogg" && metadata.get("voice_note") == Some(&json!(true));
    let (field, method) = if voice {
        ("voice", "sendVoice")
    } else if content_type.starts_with("image/") {
        ("photo", "sendPhoto")
    } else {
        ("document", "sendDocument")
    };
    let label = metadata.get("telegram_sender_label");
    let captions = if (!message.content.is_empty() && !voice) || label.is_some_and(truthy) {
        let content = if voice { "" } else { &message.content };
        labeled_chunks(content, CAPTION_LIMIT, label.and_then(Value::as_str))
            .map_err(|error| AdapterError::Platform(error.to_string()))?
    } else {
        Vec::new()
    };
    let thread_id = match message.platform_thread_id.as_deref() {
        Some(thread) if !thread.is_empty() => Some(outbound_thread_id(thread)?),
        _ => None,
    };
    if Part::bytes(Vec::new()).mime_str(content_type).is_err() {
        return Err(platform_error(
            "Telegram attachment content_type is not a MIME type",
        ));
    }

    let filename = form_filename(&attachment.filename);
    // A form is consumed by its request, so each attempt builds its own.
    let form = || -> Result<Form, TelegramHttpError> {
        let part = Part::bytes(bytes.to_vec())
            .file_name(filename.clone())
            .mime_str(content_type)
            .map_err(|_| TelegramHttpError::Failed)?;
        let mut form = Form::new().text("chat_id", chat_id.to_owned());
        if let Some(caption) = captions.first() {
            form = form
                .text("caption", caption.clone())
                .text("parse_mode", "HTML");
        }
        if let Some(thread_id) = thread_id {
            form = form.text("message_thread_id", thread_id.to_string());
        }
        Ok(form.part(field, part))
    };
    let rate_limited = |wait| adapter.rate_limited(wait);
    let answer = with_retries(message.id.as_deref(), &rate_limited, || {
        let built = form();
        async move { http.call_form_once(method, built?).await }
    })
    .await
    .map_err(http_error)?;
    if !answer.get("ok").is_some_and(truthy) {
        let description = answer
            .get("description")
            .map_or_else(|| UNKNOWN_ERROR.to_owned(), py_str);
        return Err(AdapterError::Platform(format!(
            "Telegram {method} failed: {}",
            http.clean_description(&description)
        )));
    }
    // Only a positive integer is a Telegram message id; anything else in the answer stays out
    // of every result and error.
    let media_id = answer
        .get("result")
        .and_then(|result| result.get("message_id"))
        .and_then(Value::as_i64)
        .filter(|id| *id > 0)
        .ok_or_else(|| {
            AdapterError::Platform(format!("Telegram {method} returned no valid message_id"))
        })?;

    for chunk in captions.iter().skip(1) {
        let mut payload = json!({"chat_id": chat_id, "text": chunk, "parse_mode": "HTML"});
        if let Some(thread_id) = thread_id {
            payload["message_thread_id"] = json!(thread_id);
        }
        let sent = http
            .post_json(
                "sendMessage",
                &payload,
                message.id.as_deref(),
                &rate_limited,
            )
            .await;
        if !sent.is_ok_and(|follow| follow.get("ok").is_some_and(truthy)) {
            return Err(AdapterError::Platform(format!(
                "Telegram caption continuation failed after media message {media_id}"
            )));
        }
    }
    Ok(Some(media_id.to_string()))
}

/// Downloads an inbound file into `into`, refusing one larger than `max_bytes`.
pub(crate) async fn fetch_attachment(
    adapter: &TelegramAdapter,
    http: &TelegramHttp,
    attachment: &InboundAttachment,
    into: &Path,
    max_bytes: u64,
) -> Result<FetchedAttachment, AdapterError> {
    let file_id = attachment.platform_file_id.as_str();
    if file_id.is_empty() {
        return Err(platform_error("Telegram attachment file_id is missing"));
    }
    let filename = required(
        attachment.filename.as_deref(),
        "Telegram attachment filename is missing",
    )?;
    let content_type = required(
        attachment.content_type.as_deref(),
        "Telegram attachment content_type is missing",
    )?;

    let rate_limited = |wait| adapter.rate_limited(wait);
    let answer = http
        .post_json("getFile", &json!({"file_id": file_id}), None, &rate_limited)
        .await
        .map_err(http_error)?;
    let result = match answer.get("result") {
        Some(Value::Object(result)) if answer.get("ok").is_some_and(truthy) => result,
        _ => {
            let description = answer
                .get("description")
                .map_or_else(|| UNKNOWN_ERROR.to_owned(), py_str);
            return Err(AdapterError::Platform(format!(
                "Telegram getFile failed: {}",
                http.clean_description(&description)
            )));
        }
    };
    let file_path = match result.get("file_path") {
        Some(Value::String(path)) if !path.is_empty() => path.as_str(),
        _ => {
            return Err(platform_error(
                "Telegram getFile response did not include file_path",
            ));
        }
    };
    if !plain_relative_path(file_path) {
        return Err(platform_error(UNSAFE_FILE_PATH));
    }
    let url = http
        .file_url(file_path)
        .ok_or_else(|| platform_error(UNSAFE_FILE_PATH))?;
    let (filename, content_type) = stored_as(
        attachment.media_type.as_deref(),
        filename,
        content_type,
        file_path,
    );
    let size_bytes = download(adapter, http, &url, into, max_bytes).await?;
    Ok(FetchedAttachment {
        filename,
        content_type,
        size_bytes,
        platform_path: file_path.to_owned(),
    })
}

fn required<'a>(value: Option<&'a str>, missing: &str) -> Result<&'a str, AdapterError> {
    value
        .filter(|value| !value.is_empty())
        .ok_or_else(|| platform_error(missing))
}

/// Whether `path` is a plain relative path inside the bot's file directory: no empty, `.` or
/// `..` segment (so no leading `/`), and no `?`, `#`, `\`, `%` or control character.
fn plain_relative_path(path: &str) -> bool {
    !path.is_empty()
        && !path
            .chars()
            .any(|ch| ch.is_control() || matches!(ch, '?' | '#' | '\\' | '%'))
        && path
            .split('/')
            .all(|segment| !matches!(segment, "" | "." | ".."))
}

/// The name and type an inbound file is stored under: a sticker thumbnail Telegram serves as
/// a JPEG or WebP takes that file's suffix and type, as Python does.
fn stored_as(
    media_type: Option<&str>,
    filename: &str,
    content_type: &str,
    file_path: &str,
) -> (String, String) {
    let actual = suffix(last_component(file_path)).to_lowercase();
    if media_type == Some("sticker_thumbnail")
        && matches!(actual.as_str(), ".jpg" | ".jpeg" | ".webp")
    {
        let name = last_component(filename);
        let stem = name.strip_suffix(suffix(name)).unwrap_or(name);
        let content_type = if actual == ".webp" {
            "image/webp"
        } else {
            "image/jpeg"
        };
        return (format!("{stem}{actual}"), content_type.to_owned());
    }
    (filename.to_owned(), content_type.to_owned())
}

/// Python's `PurePosixPath(path).name`.
fn last_component(path: &str) -> &str {
    path.trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or_default()
}

/// Python's `PurePath.suffix` of a final component.
fn suffix(name: &str) -> &str {
    match name.rfind('.') {
        Some(at) if at > 0 && at + 1 < name.len() => &name[at..],
        _ => "",
    }
}

/// The filename as httpx writes it into a multipart header: `"` and control characters
/// other than ESC percent-encoded. The client escapes `\` itself, as httpx does, so no
/// filename can end its header or start another.
fn form_filename(filename: &str) -> String {
    let mut written = String::with_capacity(filename.len());
    for ch in filename.chars() {
        if ch == '"' || (ch <= '\u{1f}' && ch != '\u{1b}') {
            written.push_str(&format!("%{:02X}", u32::from(ch)));
        } else {
            written.push(ch);
        }
    }
    written
}

/// Downloads `url` into `into` within `max_bytes`; the file's size. The status is checked
/// before anything is written, the bytes are counted as they arrive and the file appears at
/// `into` only once complete.
async fn download(
    adapter: &TelegramAdapter,
    http: &TelegramHttp,
    url: &Url,
    into: &Path,
    max_bytes: u64,
) -> Result<u64, AdapterError> {
    let mut response = with_retries(None, &|wait| adapter.rate_limited(wait), || {
        http.download_once(url)
    })
    .await
    .map_err(http_error)?;
    if response
        .content_length()
        .is_some_and(|length| length > max_bytes)
    {
        return Err(too_large(max_bytes));
    }
    let mut temp = TempFile::create(into)?;
    let mut total: u64 = 0;
    while let Some(chunk) = response.chunk().await.map_err(http_error)? {
        total = total.saturating_add(u64::try_from(chunk.len()).unwrap_or(u64::MAX));
        if total > max_bytes {
            // Dropping the response hangs up on the rest of the file.
            return Err(too_large(max_bytes));
        }
        temp.file.write_all(&chunk).await.map_err(store_error)?;
    }
    temp.publish(into).await?;
    Ok(total)
}

fn too_large(max_bytes: u64) -> AdapterError {
    AdapterError::Platform(format!(
        "Telegram attachment is larger than the limit of {max_bytes} bytes"
    ))
}

fn store_error(error: std::io::Error) -> AdapterError {
    AdapterError::Transient(format!(
        "could not store the Telegram attachment: {}",
        error.kind()
    ))
}

/// A download's file beside `into` until it is complete. Dropping it unpublished, on a
/// failure or a cancelled future, removes it.
struct TempFile {
    path: PathBuf,
    file: tokio::fs::File,
    published: bool,
}

impl TempFile {
    /// Creates the file at once: a create still in flight when the future is dropped could
    /// otherwise outlive the removal.
    fn create(into: &Path) -> Result<Self, AdapterError> {
        let name = into
            .file_name()
            .ok_or_else(|| platform_error("the attachment destination has no file name"))?;
        let path = into.with_file_name(format!(
            ".{}.{}-{}.part",
            name.to_string_lossy(),
            std::process::id(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
        ));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        // Readable by the owner only, whatever the umask.
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let file = options.open(&path).map_err(store_error)?;
        Ok(Self {
            path,
            file: tokio::fs::File::from_std(file),
            published: false,
        })
    }

    /// Finishes every write, then renames the file to `into`. The rename is one quick call,
    /// made directly so a dropped future cannot leave it in flight.
    async fn publish(&mut self, into: &Path) -> Result<(), AdapterError> {
        self.file.flush().await.map_err(store_error)?;
        self.file.sync_all().await.map_err(store_error)?;
        std::fs::rename(&self.path, into).map_err(store_error)?;
        self.published = true;
        Ok(())
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        if self.published {
            return;
        }
        if let Err(error) = std::fs::remove_file(&self.path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(
                kind = %error.kind(),
                "could not remove an unfinished Telegram attachment"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hostile_paths_are_not_plain() {
        for path in [
            "", "..", "a/..", "/a", "//h/a", "a//b", "a/./b", "a?b", "a#b", "a\\b", "a\nb",
            "a\u{0}b", "a\u{7f}b", "%2e%2e/a", "a/%2F",
        ] {
            assert!(!plain_relative_path(path), "{path:?}");
        }
        assert!(plain_relative_path("documents/123:tok.pdf"));
    }

    #[test]
    fn local_storage_failure_is_retryable_but_provider_cap_is_not() {
        let error = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        assert!(matches!(store_error(error), AdapterError::Transient(_)));
        assert!(matches!(too_large(16), AdapterError::Platform(_)));
    }

    #[test]
    fn encoded_traversal_leaves_the_file_directory_and_is_refused() {
        let Ok(http) = TelegramHttp::new("http://127.0.0.1:9", "1:t", None) else {
            panic!("client");
        };
        assert!(http.file_url("photos/file_1.jpg").is_some());
        for path in ["%2e%2e/x", "a/%2e%2e/%2e%2e/x", "a b", "a?b", "a#b", "../x"] {
            assert!(http.file_url(path).is_none(), "{path:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn an_unfinished_download_is_private_and_removed() {
        use std::os::unix::fs::PermissionsExt;
        // A directory this test alone creates: create_dir fails if it already exists.
        let dir = std::env::temp_dir().join(format!(
            "gcomms-temp-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir(&dir).expect("dir");
        let into = dir.join("file");
        let temp = TempFile::create(&into).expect("temp");
        let path = temp.path.clone();
        let mode = std::fs::metadata(&path)
            .expect("metadata")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        drop(temp);
        assert!(!path.exists());
        assert!(!into.exists());
        // Empty now; removing it fails rather than deleting anything else.
        std::fs::remove_dir(&dir).expect("remove dir");
    }

    #[test]
    fn sticker_thumbnails_take_the_suffix() {
        let got = stored_as(
            Some("sticker_thumbnail"),
            "sticker.c.webm",
            "video/webm",
            "thumbnails/f.JPEG",
        );
        assert_eq!(got, ("sticker.c.jpeg".to_owned(), "image/jpeg".to_owned()));
        assert_eq!(form_filename("a\"b\r\n.png"), "a%22b%0D%0A.png");
    }
}
