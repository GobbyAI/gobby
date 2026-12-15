use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};

use super::{Failure, Group};
use crate::llm::images::{MAX_IMAGE_BYTES, MAX_REQUEST_IMAGE_BYTES, MAX_REQUEST_IMAGES};

const BOX_SIDE: std::ops::RangeInclusive<u32> = 280..=1568;

pub(super) struct BoxImage {
    url_prefix: &'static str,
    bytes: Vec<u8>,
}

impl BoxImage {
    pub(super) fn attach_envelope(&self, question: &mut Value) {
        let instructions = question["instructions"].take();
        question["instructions"] = json!([
            instructions,
            {"type": "image_url", "image_url": {"url": self.url_prefix}},
        ]);
    }

    pub(super) fn attach_data(self, question: &mut Value) {
        let mut url = self.url_prefix.to_owned();
        STANDARD.encode_string(self.bytes, &mut url);
        question["instructions"][1]["image_url"]["url"] = Value::String(url);
    }
}

pub(super) async fn prepare_box_images<'a>(
    group: &Group<'a>,
) -> Result<Vec<(&'a str, BoxImage)>, Failure> {
    let (names, paths): (Vec<_>, Vec<_>) = group
        .questions
        .iter()
        .filter_map(|question| question.image_path.map(|path| (question.name, path)))
        .unzip();
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    if paths.len() > MAX_REQUEST_IMAGES {
        return Err(Failure::new(
            "invalid_request",
            format!("Box takes at most {MAX_REQUEST_IMAGES} images per request"),
        ));
    }
    let paths: Vec<_> = paths.into_iter().map(PathBuf::from).collect();
    let images = tokio::task::spawn_blocking(move || read_images(paths))
        .await
        .map_err(|_| Failure::new("invalid_request", "Box image preparation stopped"))??;
    Ok(names.into_iter().zip(images).collect())
}

fn read_images(paths: Vec<PathBuf>) -> Result<Vec<BoxImage>, Failure> {
    let mut images = Vec::with_capacity(paths.len());
    let mut total = 0;
    for path in paths {
        let image = read_image(&path)?;
        total += image.bytes.len();
        if total > MAX_REQUEST_IMAGE_BYTES {
            return Err(Failure::new(
                "invalid_request",
                "Box images exceed aggregate byte limit",
            ));
        }
        images.push(image);
    }
    Ok(images)
}

fn read_image(path: &Path) -> Result<BoxImage, Failure> {
    if !path.is_absolute() {
        return Err(Failure::new(
            "invalid_request",
            "image_path must be an absolute path",
        ));
    }
    let file = open_image(path)?;
    let metadata = file.metadata().map_err(|_| unreadable_image())?;
    if !metadata.is_file() {
        return Err(Failure::new(
            "invalid_request",
            "image_path must name a regular file",
        ));
    }
    if metadata.len() > MAX_IMAGE_BYTES as u64 {
        return Err(Failure::new("invalid_request", "image exceeds byte limit"));
    }
    let mut bytes = Vec::new();
    file.take(MAX_IMAGE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| unreadable_image())?;
    if bytes.len() > MAX_IMAGE_BYTES {
        return Err(Failure::new("invalid_request", "image exceeds byte limit"));
    }
    let (url_prefix, dimensions) = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        ("data:image/png;base64,", png_dimensions(&bytes))
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        ("data:image/jpeg;base64,", jpeg_dimensions(&bytes))
    } else {
        return Err(Failure::new(
            "invalid_request",
            "image must be a PNG or JPEG file",
        ));
    };
    let (width, height) = dimensions
        .ok_or_else(|| Failure::new("invalid_request", "Box image dimensions are unreadable"))?;
    if !BOX_SIDE.contains(&width) || !BOX_SIDE.contains(&height) {
        return Err(Failure::new(
            "invalid_request",
            format!("image is {width}x{height} px; Box takes 280 to 1568 px per side"),
        ));
    }
    Ok(BoxImage { url_prefix, bytes })
}

#[cfg(unix)]
fn open_image(path: &Path) -> Result<File, Failure> {
    use std::os::unix::fs::OpenOptionsExt;

    // A path can become a FIFO before open. Validate the returned descriptor after a nonblocking open.
    File::options()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .map_err(|_| unreadable_image())
}

#[cfg(not(unix))]
fn open_image(_: &Path) -> Result<File, Failure> {
    Err(Failure::new(
        "invalid_request",
        "Box image files are unsupported on this platform",
    ))
}

fn unreadable_image() -> Failure {
    Failure::new("invalid_request", "image_path must name a readable file")
}

fn png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    let header = bytes
        .strip_prefix(b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR")?
        .get(..17)?;
    let width = u32::from_be_bytes(header.get(..4)?.try_into().ok()?);
    let height = u32::from_be_bytes(header.get(4..8)?.try_into().ok()?);
    Some((width, height))
}

fn jpeg_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    let mut bytes = bytes.strip_prefix(b"\xff\xd8")?;
    loop {
        bytes = bytes.strip_prefix(b"\xff")?;
        while let Some(rest) = bytes.strip_prefix(b"\xff") {
            bytes = rest;
        }
        let (&marker, rest) = bytes.split_first()?;
        if matches!(marker, 0x00 | 0xD0..=0xDA) {
            return None;
        }
        if marker == 0x01 {
            bytes = rest;
            continue;
        }
        let length = usize::from(u16::from_be_bytes(rest.get(..2)?.try_into().ok()?));
        if length < 2 {
            return None;
        }
        let segment = rest.get(..length)?;
        if matches!(marker, 0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF) {
            let height = u16::from_be_bytes(segment.get(3..5)?.try_into().ok()?);
            let width = u16::from_be_bytes(segment.get(5..7)?.try_into().ok()?);
            let components = usize::from(*segment.get(7)?);
            return (components > 0 && length == 8 + 3 * components)
                .then_some((u32::from(width), u32::from(height)));
        }
        bytes = rest.get(length..)?;
    }
}
