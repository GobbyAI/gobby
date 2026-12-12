//! The UV standalone proof on the hub's disk (`_normalization_base_commands.py:153-181`).
//!
//! Python reads each ancestor's pyproject.toml with `tomllib`, which speaks TOML 1.0.
//! The `toml` crate speaks TOML 1.1, so a token and value guard refuses what 1.1 added.
//! Text either parser refuses counts as declaring a workspace, which leaves the project
//! unproven. The crate alone refuses nesting 80 deep and dotted keys of 80 or more parts.
//! An ancestor pyproject.toml whose metadata fails with anything but not-found also
//! counts as declared, where Python reads it as absent.

use super::LocalProof;
use super::probes::resolve_lenient;
use std::path::Path;
use toml::de::{DeTable, DeValue};
use toml_parser::Source;
use toml_parser::lexer::TokenKind::{
    BasicString, Comma, Comment, LeftCurlyBracket, LeftSquareBracket, MlBasicString, Newline,
    RightCurlyBracket, RightSquareBracket, Whitespace,
};

/// `_uv_project_is_proven` for a hub-local checkout: its own pyproject.toml, and no
/// ancestor pyproject.toml that declares `[tool.uv.workspace]`.
pub(super) fn standalone_proof(directory: &Path) -> LocalProof<()> {
    // A directory behind a link that loops or cannot be read is never a proven project.
    let Ok(project) = resolve_lenient(directory) else {
        return LocalProof::Unproven;
    };
    if !project.join("pyproject.toml").is_file() {
        return LocalProof::Unproven;
    }
    let declared = project
        .ancestors()
        .skip(1)
        .any(|ancestor| workspace_declared(&ancestor.join("pyproject.toml")));
    if declared {
        LocalProof::Unproven
    } else {
        LocalProof::Proven(())
    }
}

/// `_uv_workspace_declared`: unreadable or invalid counts as declared. Python's `is_file`
/// reads any stat error as absent; here only a clean not-found is absent, so a file that
/// cannot be inspected also counts as declared.
fn workspace_declared(path: &Path) -> bool {
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => return false,
        Err(error) => return error.kind() != std::io::ErrorKind::NotFound,
    }
    let Ok(bytes) = std::fs::read(path) else {
        return true;
    };
    let Ok(text) = String::from_utf8(bytes) else {
        return true;
    };
    // `read_text` decodes with universal newlines.
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    declares_workspace(&text).unwrap_or(true)
}

/// Whether TOML text declares `tool.uv.workspace`, or None when `tomllib` would refuse it.
pub(super) fn declares_workspace(text: &str) -> Option<bool> {
    if !toml_10_tokens(text) {
        return None;
    }
    let table = DeTable::parse(text).ok()?.into_inner();
    if !table.values().all(|value| toml_10_value(value.get_ref())) {
        return None;
    }
    let Some(DeValue::Table(tool)) = entry(&table, "tool") else {
        return Some(false);
    };
    let Some(DeValue::Table(uv)) = entry(tool, "uv") else {
        return Some(false);
    };
    Some(entry(uv, "workspace").is_some())
}

fn entry<'t, 'i>(table: &'t DeTable<'i>, key: &str) -> Option<&'t DeValue<'i>> {
    table
        .iter()
        .find(|(name, _)| name.get_ref().as_ref() == key)
        .map(|(_, value)| value.get_ref())
}

/// The lexical TOML 1.1 additions: a byte order mark, the `\e` and `\x` escapes, and an
/// inline table holding a newline, a comment or a trailing comma.
fn toml_10_tokens(text: &str) -> bool {
    if text.starts_with('\u{feff}') {
        return false;
    }
    let mut containers = Vec::new();
    let mut previous = None;
    for token in Source::new(text).lex() {
        let kind = token.kind();
        // An array inside an inline table may hold newlines and comments.
        let inline_table = containers.last() == Some(&LeftCurlyBracket);
        match kind {
            BasicString | MlBasicString => {
                let span = token.span();
                if has_toml_11_escape(&text.as_bytes()[span.start()..span.end()]) {
                    return false;
                }
            }
            Newline | Comment if inline_table => return false,
            Newline | Comment | Whitespace => continue,
            LeftCurlyBracket | LeftSquareBracket => containers.push(kind),
            RightCurlyBracket if inline_table && previous == Some(Comma) => return false,
            RightCurlyBracket | RightSquareBracket => {
                containers.pop();
            }
            _ => {}
        }
        previous = Some(kind);
    }
    true
}

fn has_toml_11_escape(string: &[u8]) -> bool {
    let mut bytes = string.iter().copied();
    while let Some(byte) = bytes.next() {
        if byte == b'\\' && matches!(bytes.next(), Some(b'x' | b'e')) {
            return true;
        }
    }
    false
}

/// The value TOML 1.1 additions and `datetime` refusals: a time without seconds, a leap
/// second, year zero, and a radix prefix with no digits.
fn toml_10_value(value: &DeValue<'_>) -> bool {
    match value {
        DeValue::Integer(integer) => !integer.as_str().is_empty(),
        DeValue::Datetime(datetime) => {
            datetime.date.is_none_or(|date| date.year != 0)
                && datetime
                    .time
                    .is_none_or(|time| time.second.is_some_and(|second| second < 60))
        }
        DeValue::Array(array) => array.iter().all(|item| toml_10_value(item.get_ref())),
        DeValue::Table(table) => table.values().all(|item| toml_10_value(item.get_ref())),
        DeValue::String(_) | DeValue::Float(_) | DeValue::Boolean(_) => true,
    }
}

#[cfg(test)]
#[path = "uv/tests.rs"]
mod tests;
