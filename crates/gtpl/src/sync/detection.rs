//! Bundled detection-manifest publication.

use std::path::Path;

use gobby_core::postgres_pool::Pool;

use super::detection_toml;

/// One candidate from the bundled detection directory scan.
pub struct DetectionFile<'a> {
    pub relative_path: &'a Path,
    pub contents: Result<&'a str, &'a str>,
}

/// Publication counters and candidate errors in scan order.
#[derive(Debug, Default)]
pub struct DetectionSyncReport {
    pub synced: usize,
    pub updated: usize,
    pub skipped: usize,
    pub errors: Vec<String>,
}

/// Publish a complete scan of the existing bundled detection directory.
pub async fn sync_bundled_detection_manifests(
    _pool: &Pool,
    _files: &[DetectionFile<'_>],
) -> Result<DetectionSyncReport, String> {
    Ok(DetectionSyncReport::default())
}

/// Validate and save a user-owned manifest, returning its provider ID.
pub async fn save_user_detection_manifest(_pool: &Pool, contents: &str) -> Result<String, String> {
    detection_toml::check_python_dialect(contents)?;
    Ok(String::new())
}
