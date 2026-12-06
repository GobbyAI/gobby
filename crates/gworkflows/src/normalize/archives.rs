//! Archive extraction destinations (`_normalization_archives.py`).

use super::segments::{SegmentKind, ShellSegmentMetadata};

pub(crate) fn unzip_destination(_parts: &[String], _cwd: Option<&str>) -> Option<Vec<String>> {
    None
}

pub(crate) fn option_directories(_parts: &[String], _cwd: Option<&str>, _short: &str, _long: &str) -> Vec<String> {
    Vec::new()
}

pub(crate) fn other_archive_destinations(_cmd: &str, _parts: &[String], _cwd: Option<&str>) -> Option<Vec<String>> {
    None
}

pub(crate) fn classify_ditto_command(_parts: &[String], _cwd: Option<&str>) -> ShellSegmentMetadata {
    ShellSegmentMetadata::new(SegmentKind::Execute)
}

pub(crate) fn classify_archive_command(
    _cmd: &str,
    _parts: &[String],
    _cwd: Option<&str>,
) -> Option<ShellSegmentMetadata> {
    None
}
