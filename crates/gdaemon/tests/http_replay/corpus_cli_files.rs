//! The `cli_files_write` side-effect rule of the loader (Python `corpus_v3._check_cli_files`).
//!
//! A `cli_files_write` side effect belongs to a cli case. Its `match.root` is `home` or `cwd`,
//! and its `match.glob` is a non-empty relative glob with no `..` segment and no backslash.

use serde_json::Value;

use super::{CorpusError, shape};

const CHANNEL: &str = "cli_files_write";
/// The roots a capture may snapshot: the CLI home or the case's cwd (Python `CLI_FILES_ROOTS`).
const ROOTS: [&str; 2] = ["home", "cwd"];

/// A non-empty relative path that stays below its base (Python `corpus_v3._relative_file`).
fn relative_glob(glob: &str) -> bool {
    !glob.is_empty()
        && !glob.starts_with('/')
        && !glob.contains('\\')
        && !glob.split('/').any(|segment| segment == "..")
}

pub(super) fn check_cli_files(
    case: &str,
    kind: Option<&str>,
    effect: &Value,
) -> Result<(), CorpusError> {
    if effect.get("channel").and_then(Value::as_str) != Some(CHANNEL) {
        return Ok(());
    }
    if kind != Some("cli") {
        return Err(shape(
            case,
            "a cli_files_write side effect is only for kind cli",
        ));
    }
    let root = effect.pointer("/match/root").and_then(Value::as_str);
    if !root.is_some_and(|root| ROOTS.contains(&root)) {
        return Err(shape(
            case,
            format!("a cli_files_write side effect needs a root in {ROOTS:?}"),
        ));
    }
    let glob = effect.pointer("/match/glob").and_then(Value::as_str);
    if !glob.is_some_and(relative_glob) {
        return Err(shape(
            case,
            "a cli_files_write side effect needs a relative glob with no .. segment",
        ));
    }
    Ok(())
}
