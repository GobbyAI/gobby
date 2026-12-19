//! The fixed `delete-lines` proof grammar of a Targets entry, ported from Python's
//! `gobby.plans.production_size.parse_delete_lines_proof`. Text only: no blob is read.

use std::cmp::Ordering;
use std::fmt::Write as _;
use std::sync::LazyLock;

use regex::Regex;

use super::inventory::{is_py_space, py_strip};

/// One parsed `delete-lines` proof.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeleteLinesProof {
    pub path: String,
    pub base_blob: String,
    /// Inclusive line ranges as canonical decimal text (no zero, no leading zero). Python's
    /// integers are unbounded, so a bound may exceed every fixed-width integer type.
    pub ranges: Vec<(String, String)>,
}

/// A `delete-lines` proof that does not parse; the text is Python's exception message.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct DeleteLinesProofError(pub(super) String);

/// Python's `\s` is `str.isspace()`, which adds U+001C..U+001F to Unicode `White_Space`.
/// Python's `$` also matches before one final newline, which `.` never consumes.
static PROOF: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"\A[\s\x1c-\x1f]*(?:[-*+][\s\x1c-\x1f]+)?`(?P<path>[^`]*)::\*`",
        " \u{2014} operation: delete-lines",
        " \u{2014} base-blob: (?P<blob>[0-9a-f]{40})",
        " \u{2014} lines: (?P<ranges>[0-9]+(?:-[0-9]+)?(?:, [0-9]+(?:-[0-9]+)?)*)",
        " \u{2014} scope-reason: (?P<reason>[^\n]*)\n?\\z",
    ))
    .expect("valid delete-lines proof pattern")
});

const RESERVED_FIELDS: [&str; 4] = [
    " \u{2014} operation:",
    " \u{2014} base-blob:",
    " \u{2014} lines:",
    " \u{2014} scope-reason:",
];

/// Parse one Targets entry in the fixed `delete-lines` proof grammar.
pub fn parse_delete_lines_proof(line: &str) -> Result<DeleteLinesProof, DeleteLinesProofError> {
    let fail = |message: String| Err(DeleteLinesProofError(message));
    let Some(captures) = PROOF.captures(line) else {
        return fail(
            "entry does not match `<path>::*` \u{2014} operation: delete-lines \u{2014} \
             base-blob: <40 hex> \u{2014} lines: <ranges> \u{2014} scope-reason: <text>"
                .to_owned(),
        );
    };
    let path = &captures["path"];
    if path.split('/').any(|part| matches!(part, "" | "." | "..")) {
        return fail(format!(
            "path {} is not a canonical repository-relative path",
            py_str_repr(path)
        ));
    }
    if path
        .chars()
        .any(|character| is_py_space(character) || matches!(character, '\\' | ':'))
    {
        return fail(format!(
            "path {} has whitespace, a backslash or a colon",
            py_str_repr(path)
        ));
    }
    // The separator's space before a reason was consumed by the match, so restore it.
    let reason = &captures["reason"];
    let spaced = format!(" {reason}");
    if py_strip(reason).is_empty()
        || reason.contains('`')
        || RESERVED_FIELDS.iter().any(|key| spaced.contains(key))
    {
        return fail(
            "scope-reason must be non-empty, with no backtick and no further reserved field"
                .to_owned(),
        );
    }
    let mut ranges: Vec<(String, String)> = Vec::new();
    for item in captures["ranges"].split(", ") {
        let bounds: Vec<&str> = item.split('-').collect();
        if bounds.iter().any(|bound| bound.starts_with('0')) {
            return fail(format!(
                "lines item {} has a zero or a leading zero",
                py_str_repr(item)
            ));
        }
        let (start, end) = (bounds[0], bounds[bounds.len() - 1]);
        if bounds.len() == 2 && decimal_cmp(start, end) != Ordering::Less {
            return fail(format!(
                "lines item {} must be N or A-B with A < B",
                py_str_repr(item)
            ));
        }
        if let Some((_, previous)) = ranges.last()
            && decimal_cmp(start, &decimal_increment(previous)) != Ordering::Greater
        {
            return fail(format!(
                "lines item {} must ascend and keep a line after {previous}",
                py_str_repr(item)
            ));
        }
        ranges.push((start.to_owned(), end.to_owned()));
    }
    Ok(DeleteLinesProof {
        path: path.to_owned(),
        base_blob: captures["blob"].to_owned(),
        ranges,
    })
}

/// Compare two ASCII decimals with no leading zero by value.
pub(super) fn decimal_cmp(left: &str, right: &str) -> Ordering {
    left.len().cmp(&right.len()).then_with(|| left.cmp(right))
}

/// `value + 1` for an ASCII decimal with no leading zero.
fn decimal_increment(value: &str) -> String {
    let mut digits = value.as_bytes().to_vec();
    for digit in digits.iter_mut().rev() {
        if *digit == b'9' {
            *digit = b'0';
        } else {
            *digit += 1;
            return String::from_utf8(digits).expect("ASCII digits");
        }
    }
    let mut carried = String::with_capacity(digits.len() + 1);
    carried.push('1');
    carried.push_str(std::str::from_utf8(&digits).expect("ASCII digits"));
    carried
}

/// Python's `repr()` of a `str`: quote choice, backslash escapes, and `\x`, `\u` or `\U`
/// escapes for every character `str.isprintable()` rejects (general categories C* and Z*
/// except the ASCII space). The categories come from the regex crate's Unicode tables.
pub(super) fn py_str_repr(text: &str) -> String {
    static NOT_PRINTABLE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"[\p{Cc}\p{Cf}\p{Co}\p{Cn}\p{Zl}\p{Zp}\p{Zs}]")
            .expect("valid printable-class pattern")
    });
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut shown = String::with_capacity(text.len() + 2);
    shown.push(quote);
    let mut rest = text;
    while !rest.is_empty() {
        let (plain, escaped) = match NOT_PRINTABLE.find(rest) {
            Some(found) => (
                &rest[..found.start()],
                Some(&rest[found.start()..found.end()]),
            ),
            None => (rest, None),
        };
        for character in plain.chars() {
            match character {
                '\\' => shown.push_str("\\\\"),
                _ if character == quote => {
                    shown.push('\\');
                    shown.push(character);
                }
                _ => shown.push(character),
            }
        }
        let Some(escaped) = escaped else { break };
        for character in escaped.chars() {
            let code = u32::from(character);
            // Writing into a String cannot fail.
            let _ = match character {
                '\t' => write!(shown, "\\t"),
                '\n' => write!(shown, "\\n"),
                '\r' => write!(shown, "\\r"),
                ' ' => write!(shown, " "),
                _ if code <= 0xff => write!(shown, "\\x{code:02x}"),
                _ if code <= 0xffff => write!(shown, "\\u{code:04x}"),
                _ => write!(shown, "\\U{code:08x}"),
            };
        }
        rest = &rest[plain.len() + escaped.len()..];
    }
    shown.push(quote);
    shown
}
