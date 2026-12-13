//! The contained read of a Claude saved MCP result.
//!
//! Claude saves an MCP result over its token limit to a file and puts a notice naming that
//! file in the hook (Python's `_saved_mcp_result`, claude_code.py:74-98). The notice's path is
//! delivery text. Only a file exactly `<folder>/<session>/tool-results/<name>` below the trusted
//! root is opened, through `files_home`'s no-follow, single-link admission.

use std::io::{self, ErrorKind};
use std::path::Path;

use gobby_core::files_home::{ReadOnlyFilesHome, RelPath};
use gobby_ingress::adapters::grok::read_stable;
use serde_json::{Map, Value};

/// The size limit's configuration key, and the limit when the configuration holds no
/// positive integer for it.
const LIMIT_KEY: &str = "hooks.claude_saved_result_bytes";
const DEFAULT_LIMIT: u64 = 16 * 1024 * 1024;

/// The largest saved result read, in bytes, inclusive.
pub fn saved_result_limit(values: &Map<String, Value>) -> u64 {
    values
        .get(LIMIT_KEY)
        .and_then(Value::as_u64)
        .filter(|limit| *limit > 0)
        .unwrap_or(DEFAULT_LIMIT)
}

/// The text of the saved result at `path`, which the caller has matched against the payload's
/// session with `spill_path`. `InvalidData` means only that the file is not UTF-8, which fails
/// the hook as it does in Python. Every other refusal is `PermissionDenied`, so a refused file
/// leaves the notice in place.
pub fn read_saved_result(root: &Path, path: &Path, limit: u64) -> io::Result<String> {
    let bytes = read_contained(root, path, limit).ok_or(ErrorKind::PermissionDenied)?;
    let text = String::from_utf8(bytes).map_err(|_| ErrorKind::InvalidData)?;
    // Python opens the file in text mode, which reads CRLF and CR as LF.
    Ok(text.replace("\r\n", "\n").replace('\r', "\n"))
}

fn read_contained(root: &Path, path: &Path, limit: u64) -> Option<Vec<u8>> {
    // Compared as text, so a `.`, `..` or empty part stays visible and `RelPath` refuses it.
    let below = path
        .to_str()?
        .strip_prefix(root.to_str()?)?
        .strip_prefix('/')?;
    let file = RelPath::new(below).ok()?;
    if below.split('/').count() != 4 {
        return None;
    }
    read_stable(&ReadOnlyFilesHome::hold(root).ok()?, &file, limit)
}
