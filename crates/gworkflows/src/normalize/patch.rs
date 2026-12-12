//! Write scope of `patch` with a proven single unified diff (`_normalization_patch.py`).

use super::segments::{SegmentKind, ShellSegmentMetadata};
use super::shell::contains_unexpanded_shell_reference;
use crate::seams::{CheckoutReadError, CheckoutReads, NodeCheckoutBackend};
use regex::Regex;
use serde_json::{Map, json};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

pub(crate) const PATCH_LIMIT: usize = 64 * 1024;

pub(crate) static HUNK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\A@@ -[0-9]{1,9}(?:,([0-9]{1,9}))? \+[0-9]{1,9}(?:,([0-9]{1,9}))? @@(?: .*)?\n\z")
        .expect("hunk header pattern")
});

fn long_value(option: &str) -> Option<&'static str> {
    Some(match option {
        "--directory" => "d",
        "--input" => "i",
        "--output" => "o",
        "--reject-file" => "r",
        "--suffix" => "z",
        "--prefix" => "B",
        "--version-control" => "V",
        "--get" => "g",
        "--strip" => "p",
        "--fuzz" => "F",
        "--ifdef" => "D",
        "--debug" => "x",
        _ => return None,
    })
}

fn long_flag(option: &str) -> Option<&'static str> {
    Some(match option {
        "--check" | "--dry-run" => "C",
        "--unified" => "u",
        "--context" => "c",
        "--normal" => "n",
        "--force" => "f",
        "--batch" => "t",
        "--quiet" | "--silent" => "s",
        "--reverse" => "R",
        "--forward" => "N",
        "--ignore-whitespace" => "l",
        "--remove-empty-files" => "E",
        "--posix" => "posix",
        _ => return None,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PatchOptions {
    pub(crate) flags: BTreeSet<String>,
    pub(crate) values: Vec<(String, String)>,
    pub(crate) operands: Vec<String>,
}

/// patch's option grammar, or `None` when a word is dynamic or an option is unproven.
pub(crate) fn patch_options(arguments: &[String]) -> Option<PatchOptions> {
    if arguments.iter().any(|word| {
        contains_unexpanded_shell_reference(word) || word.contains(['*', '?', '[', '{', '}'])
    }) {
        return None;
    }
    let mut flags = BTreeSet::new();
    let mut values = Vec::new();
    let mut index = 0;
    while index < arguments.len() {
        let word = arguments[index].as_str();
        index += 1;
        if word == "--" {
            break;
        }
        if !word.starts_with('-') || word == "-" {
            index -= 1;
            break;
        }
        if word.starts_with("--") {
            let (option, attached) = match word.split_once('=') {
                Some((option, value)) => (option, Some(value)),
                None => (word, None),
            };
            if attached.is_none()
                && let Some(flag) = long_flag(option)
            {
                flags.insert(flag.to_owned());
                continue;
            }
            let letter = long_value(option)?;
            let value = match attached {
                Some(value) => value.to_owned(),
                None => {
                    let value = arguments.get(index)?.clone();
                    index += 1;
                    value
                }
            };
            if value.is_empty() {
                return None;
            }
            values.push((letter.to_owned(), value));
            continue;
        }
        let letters: Vec<char> = word.chars().skip(1).collect();
        for (offset, letter) in letters.iter().enumerate() {
            if "diorzBVgpFDx".contains(*letter) {
                let mut value: String = letters[offset + 1..].iter().collect();
                if value.is_empty() {
                    value = arguments.get(index)?.clone();
                    index += 1;
                }
                if value.is_empty() {
                    return None;
                }
                values.push((letter.to_string(), value));
                break;
            }
            // -b has incompatible optional-argument behavior across patch versions.
            if !"CucnftsRNlE".contains(*letter) {
                return None;
            }
            flags.insert(letter.to_string());
        }
    }
    Some(PatchOptions {
        flags,
        values,
        operands: arguments[index..].to_vec(),
    })
}

/// Python `str.splitlines(keepends=True)` for text without carriage returns.
fn lines_keeping_ends(text: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut start = 0;
    for (index, ch) in text.char_indices() {
        if matches!(
            ch,
            '\n' | '\u{b}'
                | '\u{c}'
                | '\u{1c}'
                | '\u{1d}'
                | '\u{1e}'
                | '\u{85}'
                | '\u{2028}'
                | '\u{2029}'
        ) {
            let end = index + ch.len_utf8();
            lines.push(&text[start..end]);
            start = end;
        }
    }
    if start < text.len() {
        lines.push(&text[start..]);
    }
    lines
}

/// Whether `data` is exactly one well-formed unified diff of bounded size.
pub(crate) fn single_unified_diff(data: &[u8]) -> bool {
    if data.is_empty() || data.len() > PATCH_LIMIT || data.contains(&0) || data.contains(&b'\r') {
        return false;
    }
    let Ok(text) = std::str::from_utf8(data) else {
        return false;
    };
    let lines = lines_keeping_ends(text);
    if lines.len() < 3 || !lines[0].starts_with("--- ") || !lines[1].starts_with("+++ ") {
        return false;
    }
    let mut index = 2;
    let mut hunks = 0;
    while index < lines.len() {
        let Some(found) = HUNK.captures(lines[index]) else {
            return false;
        };
        let count = |group: usize| -> i64 {
            found
                .get(group)
                .and_then(|value| value.as_str().parse().ok())
                .unwrap_or(1)
        };
        let (mut old, mut new) = (count(1), count(2));
        index += 1;
        hunks += 1;
        while old != 0 || new != 0 {
            let Some(line) = lines.get(index).filter(|line| line.ends_with('\n')) else {
                return false;
            };
            let marker = line.chars().next();
            if !matches!(marker, Some(' ' | '+' | '-')) {
                return false;
            }
            old -= i64::from(matches!(marker, Some(' ' | '-')));
            new -= i64::from(matches!(marker, Some(' ' | '+')));
            if old < 0 || new < 0 {
                return false;
            }
            index += 1;
            if lines.get(index) == Some(&"\\ No newline at end of file\n") {
                index += 1;
            }
        }
    }
    hunks > 0
}

fn unknown_write() -> ShellSegmentMetadata {
    let mut metadata = ShellSegmentMetadata::new(SegmentKind::Write);
    metadata.repo_mutation = true;
    metadata
}

fn parent(path: &Path) -> PathBuf {
    path.parent().unwrap_or(path).to_path_buf()
}

/// Scope persistent writes for explicit originals with `-g0` and a safe `-z` suffix.
///
/// The single diff must live outside all destination parents. Unproved input, option
/// grammar, backup placement or self-rewrite stays an unknown write.
pub(crate) fn classify_patch<B: NodeCheckoutBackend>(
    parts: &[String],
    cwd: Option<&str>,
    base_cwd: Option<&Path>,
    reads: &mut CheckoutReads<'_, B>,
) -> Result<ShellSegmentMetadata, CheckoutReadError> {
    let Some(options) = patch_options(parts.get(1..).unwrap_or_default()) else {
        return Ok(unknown_write());
    };
    if options.flags.contains("C") {
        let mut metadata = ShellSegmentMetadata::new(SegmentKind::Execute);
        metadata.read_only = Some(true);
        return Ok(metadata);
    }
    // A different input grammar, backup prefix or debug mode invalidates the proof.
    if options.flags.iter().any(|flag| {
        !matches!(
            flag.as_str(),
            "u" | "f" | "t" | "s" | "R" | "N" | "l" | "E" | "posix"
        )
    }) || options.values.iter().any(|(key, _)| {
        !matches!(
            key.as_str(),
            "d" | "i" | "o" | "r" | "z" | "V" | "g" | "p" | "F"
        )
    }) {
        return Ok(unknown_write());
    }
    let value = |key: &str| {
        options
            .values
            .iter()
            .rev()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
    };
    let suffix = value("z").unwrap_or("");
    if value("g") != Some("0") || suffix.is_empty() || suffix.contains(['/', '\\']) {
        return Ok(unknown_write());
    }
    // Directory options act in order; other duplicate options stay conservative.
    let keys: Vec<&str> = options
        .values
        .iter()
        .map(|(key, _)| key.as_str())
        .filter(|key| *key != "d")
        .collect();
    if keys.len() != keys.iter().collect::<BTreeSet<_>>().len() {
        return Ok(unknown_write());
    }
    let (original, patchfile) = match (options.operands.as_slice(), value("i")) {
        ([original, patchfile], None) => (original.as_str(), patchfile.as_str()),
        ([original], Some(input)) => (original.as_str(), input),
        _ => return Ok(unknown_write()),
    };
    let mut working = match cwd.filter(|cwd| !cwd.is_empty()) {
        Some(cwd) => reads.resolve_tool_path(cwd, base_cwd)?,
        None => base_cwd.map(Path::to_path_buf),
    };
    for (key, directory) in &options.values {
        if key == "d" {
            working = reads.resolve_tool_path(directory, working.as_deref())?;
            if working.is_none() {
                return Ok(unknown_write());
            }
        }
    }
    let Some(working) = working else {
        return Ok(unknown_write());
    };
    if original == "-" || patchfile == "-" {
        return Ok(unknown_write());
    }
    let output = value("o").unwrap_or(original).to_owned();
    let reject = value("r").map_or_else(|| format!("{output}.rej"), str::to_owned);
    // Every target resolves before any is judged, in Python's order.
    let mut resolved = Vec::new();
    for word in [original, output.as_str(), reject.as_str()] {
        resolved.push(reads.resolve_tool_path(word, Some(&working))?);
    }
    let Some(targets) = resolved.into_iter().collect::<Option<Vec<PathBuf>>>() else {
        return Ok(unknown_write());
    };
    if output == "-" || reject == "-" {
        return Ok(unknown_write());
    }
    let Some((input, data)) = reads.read_prefix(patchfile, Some(&working), PATCH_LIMIT + 1)? else {
        return Ok(unknown_write());
    };
    if !single_unified_diff(&data) {
        return Ok(unknown_write());
    }
    // Parent scope covers simple and numbered backups and backups of existing rejects.
    // The original stays in scope even with -o: patch can create a missing original first.
    let mut parents: Vec<PathBuf> = Vec::new();
    for target in &targets {
        let directory = parent(target);
        if !parents.contains(&directory) {
            parents.push(directory);
        }
    }
    if parents.iter().any(|directory| input.starts_with(directory)) {
        return Ok(unknown_write());
    }
    let parents: Vec<String> = parents
        .iter()
        .map(|directory| directory.to_string_lossy().into_owned())
        .collect();
    let mut metadata = ShellSegmentMetadata::new(SegmentKind::Write);
    metadata.paths = parents.clone();
    metadata.write_paths = parents;
    metadata.repo_mutation = true;
    let mut extra = Map::new();
    extra.insert(
        "_canonical_patch_input_paths".into(),
        json!([input.to_string_lossy()]),
    );
    metadata.extra = Some(extra);
    Ok(metadata)
}
