use std::fs;
use std::path::{Path, PathBuf};

use super::super::generation::GenerationError;
use super::super::images::{PreparedImage, decode_base64};

/// Stage already prepared data URLs in the caller-owned temporary workspace.
/// Call on a blocking worker; local path images are passed through unchanged.
pub(in crate::llm) fn materialize(
    prepared: &[PreparedImage],
    cwd: &Path,
) -> Result<Vec<PathBuf>, GenerationError> {
    let mut paths = Vec::with_capacity(prepared.len());
    for (index, image) in prepared.iter().enumerate() {
        if let Some(path) = &image.path {
            paths.push(path.clone());
            continue;
        }
        // Python's mimetypes.guess_extension for the admitted image media types.
        let extension = match image.mime_type {
            "image/jpeg" => ".jpg",
            "image/png" => ".png",
            "image/gif" => ".gif",
            "image/webp" => ".webp",
            _ => ".bin",
        };
        let bytes = decode_base64(&image.encoded).ok_or_else(|| {
            GenerationError::Failed("Could not decode prepared Codex image".into())
        })?;
        let path = cwd.join(format!("image-{index}{extension}"));
        fs::write(&path, bytes).map_err(|error| {
            GenerationError::Failed(format!("Could not stage Codex image: {error}"))
        })?;
        paths.push(path);
    }
    Ok(paths)
}

#[cfg(test)]
#[path = "codex_images/tests.rs"]
mod tests;
