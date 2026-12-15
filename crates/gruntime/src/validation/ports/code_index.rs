//! `gobby.config.code_index.CodeIndexConfig` validators.

use super::{Port, error, map_text};
use crate::json::Json;

/// The `zones` file of the Python package tzdata 2026.1.
const ZONES: &str = include_str!("../../../assets/tzdata_zones.txt");

pub(super) fn lookup(name: &str) -> Option<Port> {
    match name {
        "gobby.config.code_index.CodeIndexConfig.validate_nightly_repair_cron" => {
            Some(validate_nightly_repair_cron)
        }
        "gobby.config.code_index.CodeIndexConfig.validate_nightly_repair_timezone" => {
            Some(validate_nightly_repair_timezone)
        }
        _ => None,
    }
}

/// `CodeIndexConfig.validate_nightly_repair_cron`: Python asks `croniter.is_valid`,
/// and gcron's grammar answers for it.
fn validate_nightly_repair_cron(value: &Json) -> Result<Json, String> {
    map_text(value, |text| {
        if gobby_cron::schedule::valid_cron_expression(text) {
            Ok(text.to_string())
        } else {
            error("nightly_repair_cron must be a valid cron expression")
        }
    })
}

/// `CodeIndexConfig.validate_nightly_repair_timezone`. Python loads the zone from the
/// host's files, so its answer varies by host; this accepts exactly tzdata's names.
/// `ZoneInfo` refuses a malformed key before it looks for a file, with its own message.
fn validate_nightly_repair_timezone(value: &Json) -> Result<Json, String> {
    map_text(value, |key| {
        if ZONES.lines().any(|zone| zone == key) {
            return Ok(key.to_string());
        }
        if key.starts_with('/') {
            return error(format!(
                "ZoneInfo keys may not be absolute paths, got: {key}"
            ));
        }
        if !is_normalized(key) {
            return error(format!(
                "ZoneInfo keys must be normalized relative paths, got: {key}"
            ));
        }
        // Python resolves the key under a directory named `_`, so `../_/x` stays inside.
        if key == "." || key == ".." || (key.starts_with("../") && !key.starts_with("../_/")) {
            return error(format!(
                "ZoneInfo keys must refer to subdirectories of TZPATH, got: {key}"
            ));
        }
        error("nightly_repair_timezone must be a valid IANA timezone")
    })
}

/// Whether `posixpath.normpath` returns the relative path `key` unchanged.
fn is_normalized(key: &str) -> bool {
    let mut named = false;
    key == "."
        || key.split('/').all(|part| {
            let kept = !matches!(part, "" | ".") && !(named && part == "..");
            named |= part != "..";
            kept
        })
}
