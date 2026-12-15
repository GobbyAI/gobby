//! Bounded image preparation for generation requests: Python `llm/image_payloads.py`.

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use gobby_runtime::pystr::{isspace, lower, repr};

use super::generation::GenerationError;

/// `MAX_IMAGE_BYTES` (image_payloads.py:17).
pub(crate) const MAX_IMAGE_BYTES: usize = 5 * 1024 * 1024;
/// `MAX_REQUEST_IMAGES` (image_payloads.py:18).
pub(crate) const MAX_REQUEST_IMAGES: usize = 8;
/// `MAX_REQUEST_IMAGE_BYTES` (image_payloads.py:19).
pub(crate) const MAX_REQUEST_IMAGE_BYTES: usize = 24 * 1024 * 1024;
const SUPPORTED_MIME_TYPES: [&str; 4] = ["image/jpeg", "image/png", "image/gif", "image/webp"];
const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// One prepared image: its standard base64, its `data:` URL, its accepted MIME type and,
/// for a local image, its path in pathlib form (image_payloads.py:66, 107).
pub(super) struct PreparedImage {
    pub encoded: String,
    pub data_url: String,
    pub mime_type: &'static str,
    /// `None` for a `data:` URL.
    pub path: Option<PathBuf>,
}

/// `prepare_image_inputs` (image_payloads.py:118-136): count, per-image and aggregate bounds,
/// checked before any provider I/O. Every refusal is Python's `VisionInputError` (a ValueError).
pub(super) async fn prepare_image_inputs(
    images: &[String],
) -> Result<Vec<PreparedImage>, GenerationError> {
    if let Some(extra) = images.get(MAX_REQUEST_IMAGES) {
        return Err(GenerationError::Rejected(format!(
            "Too many images (max {MAX_REQUEST_IMAGES}): {}",
            image_ref(extra)
        )));
    }
    let mut prepared = Vec::with_capacity(images.len());
    let mut total = 0usize;
    for image in images {
        let owned = image.clone();
        // Python reads and decodes off the event loop (`asyncio.to_thread`).
        let (bytes, item) = tokio::task::spawn_blocking(move || prepare_image(&owned))
            .await
            .map_err(|_| GenerationError::Failed("image preparation stopped".into()))??;
        total = total.saturating_add(bytes);
        if total > MAX_REQUEST_IMAGE_BYTES {
            return Err(GenerationError::Rejected(format!(
                "Images exceed {MAX_REQUEST_IMAGE_BYTES} byte aggregate limit: {}",
                image_ref(image)
            )));
        }
        prepared.push(item);
    }
    Ok(prepared)
}

/// `_image_ref` (image_payloads.py:23-26).
fn image_ref(image: &str) -> String {
    if image.starts_with("data:") && image.chars().count() > 80 {
        let head: String = image.chars().take(80).collect();
        return format!("{head}\u{2026}");
    }
    image.to_owned()
}

fn rejected(message: String) -> GenerationError {
    GenerationError::Rejected(message)
}

/// `_prepare_image_data_sync` (image_payloads.py:59-107). Returns the decoded length too.
fn prepare_image(image: &str) -> Result<(usize, PreparedImage), GenerationError> {
    if image.starts_with("data:") {
        return prepare_data_url(image);
    }
    let path = Path::new(image);
    if !path.is_absolute() {
        return Err(rejected(format!("Image path must be absolute: {image}")));
    }
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(rejected(format!("Image not found: {image}")));
        }
        Err(error) => return Err(rejected(format!("Failed to stat image: {error}"))),
    };
    check_regular(&metadata, image)?;
    let mut file = File::open(path).map_err(|error| read_failure(&error))?;
    let opened = file.metadata().map_err(|error| read_failure(&error))?;
    check_regular(&opened, image)?;
    let mut bytes = Vec::new();
    (&mut file)
        .take(MAX_IMAGE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| read_failure(&error))?;
    if bytes.len() > MAX_IMAGE_BYTES {
        return Err(rejected(format!(
            "Image grew beyond {MAX_IMAGE_BYTES} byte limit while reading"
        )));
    }
    let mime_type = guess_mime_type(path);
    match mime_type {
        Some(mime_type) if SUPPORTED_MIME_TYPES.contains(&mime_type) => {
            let normalized = path.components().collect();
            Ok((
                bytes.len(),
                encode_image(Some(normalized), mime_type, &bytes),
            ))
        }
        Some(other) => Err(rejected(format!(
            "Disallowed image MIME type {}: {image}",
            repr(other)
        ))),
        None => Err(rejected(format!(
            "Disallowed image MIME type None: {image}"
        ))),
    }
}

fn check_regular(metadata: &std::fs::Metadata, image: &str) -> Result<(), GenerationError> {
    if !metadata.is_file() {
        return Err(rejected(format!("Image is not a regular file: {image}")));
    }
    if metadata.len() > MAX_IMAGE_BYTES as u64 {
        return Err(rejected(format!(
            "Image exceeds {MAX_IMAGE_BYTES} byte limit: {} bytes",
            metadata.len()
        )));
    }
    Ok(())
}

fn read_failure(error: &std::io::Error) -> GenerationError {
    rejected(format!("Failed to read image: {error}"))
}

/// The subset of Python's `mimetypes.guess_type` table that image paths reach.
fn guess_mime_type(path: &Path) -> Option<&'static str> {
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    Some(match extension.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" | "jpe" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "ico" => "image/vnd.microsoft.icon",
        "svg" => "image/svg+xml",
        "tif" | "tiff" => "image/tiff",
        "avif" => "image/avif",
        "heic" => "image/heic",
        _ => return None,
    })
}

/// `_prepare_data_url` (image_payloads.py:34-56).
fn prepare_data_url(image: &str) -> Result<(usize, PreparedImage), GenerationError> {
    let malformed = || rejected(format!("Malformed data URL: {}", image_ref(image)));
    let Some((header, payload)) = image[5..].split_once(',') else {
        return Err(malformed());
    };
    let tokens: Vec<&str> = header
        .split(';')
        .map(gobby_runtime::pystr::strip)
        .filter(|token| !token.is_empty())
        .collect();
    let Some(first) = tokens.first() else {
        return Err(malformed());
    };
    if !tokens[1..].iter().any(|token| lower(token) == "base64") {
        return Err(malformed());
    }
    let mime_type = lower(first);
    let Some(mime_type) = SUPPORTED_MIME_TYPES
        .iter()
        .copied()
        .find(|supported| *supported == mime_type)
    else {
        return Err(rejected(format!(
            "Disallowed image MIME type {}: {}",
            repr(&mime_type),
            image_ref(image)
        )));
    };
    let compact: String = payload.chars().filter(|c| !isspace(*c)).collect();
    let bytes = match decode_base64(&compact) {
        Some(bytes) if !bytes.is_empty() => bytes,
        _ => {
            return Err(rejected(format!(
                "Invalid image base64: {}",
                image_ref(image)
            )));
        }
    };
    if bytes.len() > MAX_IMAGE_BYTES {
        return Err(rejected(format!(
            "Image exceeds {MAX_IMAGE_BYTES} byte limit: {} bytes",
            bytes.len()
        )));
    }
    Ok((bytes.len(), encode_image(None, mime_type, &bytes)))
}

/// `_encode_image` (image_payloads.py:29-31).
fn encode_image(path: Option<PathBuf>, mime_type: &'static str, bytes: &[u8]) -> PreparedImage {
    let encoded = encode_base64(bytes);
    let data_url = format!("data:{mime_type};base64,{encoded}");
    PreparedImage {
        encoded,
        data_url,
        mime_type,
        path,
    }
}

fn encode_base64(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for (index, shift) in [18u32, 12, 6, 0].into_iter().enumerate() {
            if index <= chunk.len() {
                out.push(char::from(ALPHABET[((n >> shift) & 63) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// `base64.b64decode(value, validate=True)`: the input must match `[A-Za-z0-9+/]*={0,2}`,
/// and binascii's non-strict decoder then refuses a dangling character or missing padding.
pub(super) fn decode_base64(value: &str) -> Option<Vec<u8>> {
    let data = value.trim_end_matches('=');
    let pads = value.len() - data.len();
    if pads > 2 {
        return None;
    }
    let mut sextets = Vec::with_capacity(data.len());
    for byte in data.bytes() {
        sextets.push(match byte {
            b'A'..=b'Z' => u32::from(byte - b'A'),
            b'a'..=b'z' => u32::from(byte - b'a') + 26,
            b'0'..=b'9' => u32::from(byte - b'0') + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        });
    }
    // `b64decode(validate=True)` accepts exactly the padding that completes a quantum:
    // "AA=" is incorrect padding, "AAAA==" and "AAA==" are excess padding.
    if !value.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity(sextets.len() * 3 / 4);
    for chunk in sextets.chunks(4) {
        let mut n = 0u32;
        for (index, sextet) in chunk.iter().enumerate() {
            n |= sextet << (18 - 6 * index as u32);
        }
        out.push((n >> 16) as u8);
        if chunk.len() > 2 {
            out.push((n >> 8) as u8);
        }
        if chunk.len() > 3 {
            out.push(n as u8);
        }
    }
    Some(out)
}
