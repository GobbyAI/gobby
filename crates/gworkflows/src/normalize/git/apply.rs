//! Git apply scope (`_normalization_git_apply.py`): inspection and index modes, or the
//! files a literal saved patch names. Anything unproven stays an unknown-scope write.

use super::rewrite::{APPLY_READ_PATHS_KEY, VALIDATED_APPLY_TEXT, read_validated_patch};
use crate::normalize::paths::{pure_path, rebase_shell_path};
use crate::normalize::segments::{SegmentKind, ShellSegmentMetadata};
use crate::normalize::shell::contains_unexpanded_shell_reference;
use crate::seams::{CheckoutReads, NodeCheckoutBackend};
use regex::Regex;
use serde_json::{Map, Value};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

/// Whether the patch may be read for this command (`apply_rewrite_scope`). Only the
/// normalization of a command that is exactly one literal `git apply`, for a provider
/// that runs the rewritten input, is granted it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ApplyRewriteScope {
    Granted,
    Denied,
}

const VALUE_OPTIONS: &[&str] = &[
    "--include",
    "--exclude",
    "--directory",
    "--whitespace",
    "--build-fake-ancestor",
    "-p",
    "-C",
];
const SWITCHES: &[&str] = &[
    "--stat",
    "--numstat",
    "--summary",
    "--check",
    "--index",
    "--cached",
    "--apply",
    "--3way",
    "--ours",
    "--theirs",
    "--union",
    "--intent-to-add",
    "--unsafe-paths",
    "--allow-empty",
    "--no-add",
    "--reverse",
    "--reject",
    "--binary",
    "--allow-binary-replacement",
    "--inaccurate-eof",
    "--recount",
    "--ignore-space-change",
    "--ignore-whitespace",
    "--verbose",
    "--quiet",
    "--help",
    "-3",
    "-N",
    "-R",
    "-z",
    "-v",
    "-q",
    "-h",
];
/// Options that leave the written files exactly the root-relative paths the patch names.
const TARGET_PRESERVING: &[&str] = &[
    "--index",
    "--3way",
    "-3",
    "--ours",
    "--theirs",
    "--union",
    "--reverse",
    "-R",
    "--whitespace",
    "-C",
    "--recount",
    "--ignore-space-change",
    "--ignore-whitespace",
    "--allow-empty",
    "--no-add",
    "--intent-to-add",
    "-N",
    "--binary",
    "--allow-binary-replacement",
    "--inaccurate-eof",
    "--verbose",
    "-v",
    "--quiet",
    "-q",
];
const NAMED_LINES: &[&str] = &["rename from ", "rename to ", "copy from ", "copy to "];

/// Python `str.isdecimal`: one or more Unicode `Nd` characters.
static DECIMAL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A\p{Nd}+\z").expect("decimal pattern"));

/// Whether a word's expansion may yield an option such as `--apply`. A glob or brace can
/// only produce one when it leads the word.
pub(crate) fn may_become_option(word: &str) -> bool {
    contains_unexpanded_shell_reference(word) || word.starts_with(['*', '?', '[', '{'])
}

/// Whether a word names exactly itself, with no expansion or pattern.
pub(crate) fn is_literal(word: &str) -> bool {
    !contains_unexpanded_shell_reference(word) && !word.contains(['*', '?', '[', '{', '}'])
}

/// Prove apply options and collect patch operands without treating values as flags.
pub(crate) fn git_apply_options(arguments: &[String]) -> Option<(BTreeSet<String>, Vec<String>)> {
    let mut flags = BTreeSet::new();
    let mut operands = Vec::new();
    let mut index = 0;
    while index < arguments.len() {
        let argument = &arguments[index];
        index += 1;
        if argument == "--" {
            // Operands after `--` cannot become options, however they expand.
            operands.extend(arguments[index..].iter().cloned());
            break;
        }
        if may_become_option(argument) {
            return None;
        }
        if !argument.starts_with('-') || argument == "-" {
            operands.push(argument.clone());
            continue;
        }
        if argument.starts_with("--") {
            let (option, value) = match argument.split_once('=') {
                Some((option, value)) => (option, Some(value)),
                None => (argument.as_str(), None),
            };
            if VALUE_OPTIONS.contains(&option) {
                let value = match value {
                    Some(value) => value,
                    None => {
                        let value = arguments.get(index)?;
                        index += 1;
                        if may_become_option(value) {
                            return None;
                        }
                        value
                    }
                };
                if value.is_empty() {
                    return None;
                }
            } else if !SWITCHES.contains(&option) || value.is_some() {
                return None;
            }
            flags.insert(option.to_owned());
            continue;
        }
        for (offset, character) in argument.char_indices().skip(1) {
            let option = format!("-{character}");
            if VALUE_OPTIONS.contains(&option.as_str()) {
                let mut value = &argument[offset + character.len_utf8()..];
                if value.is_empty() {
                    value = arguments.get(index)?;
                    index += 1;
                }
                if !DECIMAL.is_match(value) {
                    return None;
                }
                flags.insert(option);
                break;
            }
            if !SWITCHES.contains(&option.as_str()) {
                return None;
            }
            flags.insert(option);
        }
    }
    Some((flags, operands))
}

/// `classify_git_apply`: inspection modes execute, a validated literal patch scopes
/// its write, and everything else is an unknown-scope repository write.
pub(crate) fn classify_git_apply<B: NodeCheckoutBackend>(
    arguments: &[String],
    unknown_selector: bool,
    git_cwd: Option<&str>,
    root: Option<&Path>,
    scope: ApplyRewriteScope,
    reads: &CheckoutReads<'_, B>,
) -> ShellSegmentMetadata {
    match apply_without_patch(arguments, unknown_selector) {
        Ok((flags, operands)) => {
            classify_patch_apply(&flags, &operands, arguments, git_cwd, root, scope, reads)
        }
        Err(metadata) => *metadata,
    }
}

fn unknown_write() -> ShellSegmentMetadata {
    let mut metadata = ShellSegmentMetadata::new(SegmentKind::Write);
    metadata.repo_mutation = true;
    metadata
}

/// The verdict of a `git apply` that reads no patch, or the flags and operands of one
/// whose scope depends on its patch. A caller looks up the checkout root only for the
/// latter, since the root serves only the patch proof.
pub(crate) fn apply_without_patch(
    arguments: &[String],
    unknown_selector: bool,
) -> Result<(BTreeSet<String>, Vec<String>), Box<ShellSegmentMetadata>> {
    let Some((flags, operands)) = git_apply_options(arguments) else {
        return Err(Box::new(unknown_write()));
    };
    if unknown_selector {
        return Err(Box::new(unknown_write()));
    }
    let has = |names: &[&str]| names.iter().any(|name| flags.contains(*name));
    if has(&["-h", "--help"]) {
        return Err(Box::new(ShellSegmentMetadata::new(SegmentKind::Execute)));
    }
    // This writes a separate index file even in inspection modes; its destination
    // stays unproven.
    if has(&["--build-fake-ancestor"]) {
        return Err(Box::new(unknown_write()));
    }
    if !has(&["--apply"]) && has(&["--check", "--stat", "--numstat", "--summary"]) {
        return Err(Box::new(ShellSegmentMetadata::new(SegmentKind::Execute)));
    }
    if has(&["--reject"]) {
        // Rejected hunks create worktree .rej files even with --cached.
        return Err(Box::new(unknown_write()));
    }
    Ok((flags, operands))
}

/// The rest of [`classify_git_apply`] for a `git apply` that
/// [`apply_without_patch`] leaves to its patch.
pub(crate) fn classify_patch_apply<B: NodeCheckoutBackend>(
    flags: &BTreeSet<String>,
    operands: &[String],
    arguments: &[String],
    git_cwd: Option<&str>,
    root: Option<&Path>,
    scope: ApplyRewriteScope,
    reads: &CheckoutReads<'_, B>,
) -> ShellSegmentMetadata {
    let unknown_write = unknown_write();
    if flags.contains("--cached") {
        // Only a validated literal patch has a known scope: it is rewritten to the bytes
        // checked here. Any other --cached apply lets git read the patch path at run time.
        let Some((text, patch)) =
            validated_patch_text(operands, arguments, git_cwd, root, scope, reads)
        else {
            return unknown_write;
        };
        let mut metadata = ShellSegmentMetadata::new(SegmentKind::Execute);
        metadata.repo_mutation = true;
        metadata.extra = Some(checked_extra(text, &patch));
        return metadata;
    }
    literal_patch_write(flags, operands, arguments, git_cwd, root, scope, reads)
        .unwrap_or(unknown_write)
}

fn checked_extra(text: String, patch: &Path) -> Map<String, Value> {
    let patch = Value::String(patch.to_string_lossy().into_owned());
    Map::from_iter([
        (VALIDATED_APPLY_TEXT.to_owned(), Value::String(text)),
        (APPLY_READ_PATHS_KEY.to_owned(), Value::Array(vec![patch])),
    ])
}

/// The validated text and path of the single literal patch operand, or None unread.
/// A node-origin event is refused before any I/O: its root names the node's
/// filesystem, so a hub-local read would return the hub's bytes to the node's CLI.
pub(crate) fn validated_patch_text<B: NodeCheckoutBackend>(
    operands: &[String],
    arguments: &[String],
    git_cwd: Option<&str>,
    root: Option<&Path>,
    scope: ApplyRewriteScope,
    reads: &CheckoutReads<'_, B>,
) -> Option<(String, PathBuf)> {
    if reads.node_origin() || scope != ApplyRewriteScope::Granted {
        return None;
    }
    let root = root?;
    let git_cwd = git_cwd.filter(|cwd| !cwd.is_empty() && Path::new(cwd).is_absolute())?;
    let [operand] = operands else {
        return None;
    };
    if arguments.last() != Some(operand)
        || operand == "-"
        || operand.starts_with('~')
        || !is_literal(operand)
    {
        return None;
    }
    let patch = PathBuf::from(pure_path(&rebase_shell_path(operand, Some(git_cwd))));
    let text = read_validated_patch(root, &patch, reads)?;
    Some((text, patch))
}

fn literal_patch_write<B: NodeCheckoutBackend>(
    flags: &BTreeSet<String>,
    operands: &[String],
    arguments: &[String],
    git_cwd: Option<&str>,
    root: Option<&Path>,
    scope: ApplyRewriteScope,
    reads: &CheckoutReads<'_, B>,
) -> Option<ShellSegmentMetadata> {
    let root_path = root?;
    git_cwd?;
    if !flags.iter().all(|flag| TARGET_PRESERVING.contains(&flag.as_str())) {
        return None;
    }
    let (text, patch) = validated_patch_text(operands, arguments, git_cwd, root, scope, reads)?;
    let targets = patch_targets_from_text(&text).filter(|targets| !targets.is_empty())?;
    // Git resolves patch paths from the checkout root, even when run in a subdirectory.
    let mut metadata = ShellSegmentMetadata::new(SegmentKind::Write);
    metadata.paths = targets
        .iter()
        .map(|target| root_path.join(target).to_string_lossy().into_owned())
        .collect();
    metadata.repo_mutation = true;
    metadata.navigation_paths = vec![patch.to_string_lossy().into_owned()];
    metadata.extra = Some(checked_extra(text, &patch));
    Some(metadata)
}

/// Python `str.splitlines()`: every Unicode line boundary, `\r\n` as one.
fn python_lines(text: &str) -> Vec<&str> {
    const BREAKS: &[char] = &[
        '\n', '\r', '\u{0b}', '\u{0c}', '\u{1c}', '\u{1d}', '\u{1e}', '\u{85}', '\u{2028}',
        '\u{2029}',
    ];
    let mut lines = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find(BREAKS) {
        lines.push(&rest[..at]);
        let width = if rest[at..].starts_with("\r\n") {
            2
        } else {
            rest[at..].chars().next().map_or(1, char::len_utf8)
        };
        rest = &rest[at + width..];
    }
    if !rest.is_empty() {
        lines.push(rest);
    }
    lines
}

/// Every path the patch text can write, or None when any header is unprovable. Every
/// `---`/`+++`, rename and copy line counts, even inside hunk text, so a match can only
/// add a path or fail closed.
pub(crate) fn patch_targets_from_text(text: &str) -> Option<BTreeSet<String>> {
    let mut targets = BTreeSet::new();
    let mut header: Option<&str> = None;
    let mut named = true;
    for line in python_lines(text).into_iter().chain(["diff --git "]) {
        let target = if let Some(rest) = line.strip_prefix("diff --git ") {
            if !named {
                // Mode-only and binary changes name their file only in the header.
                targets.insert(same_sides(header.unwrap_or(""))?);
            }
            header = Some(rest);
            named = false;
            continue;
        } else if line.starts_with("--- ") || line.starts_with("+++ ") {
            let name = &line[4..];
            if name == "/dev/null" {
                None
            } else {
                Some(strip_prefix(name)?)
            }
        } else if NAMED_LINES.iter().any(|prefix| line.starts_with(prefix)) {
            Some(safe_path(line.splitn(3, ' ').nth(2).unwrap_or(""))?)
        } else {
            continue;
        };
        named = true;
        targets.extend(target);
    }
    Some(targets)
}

/// The one path a `diff --git a/x b/x` header names on both sides, or None.
pub(crate) fn same_sides(header: &str) -> Option<String> {
    let characters: Vec<char> = header.chars().collect();
    if characters.len().is_multiple_of(2) {
        return None;
    }
    let half = characters.len() / 2;
    if characters[half] != ' ' {
        return None;
    }
    let left: String = characters[..half].iter().collect();
    let right: String = characters[half + 1..].iter().collect();
    let left = strip_prefix(&left)?;
    (strip_prefix(&right).as_ref() == Some(&left)).then_some(left)
}

/// The path after a diff side's first `/`, when it is a safe unquoted path.
pub(crate) fn strip_prefix(name: &str) -> Option<String> {
    let (_, rest) = name.split_once('/')?;
    if name.starts_with('"') {
        return None;
    }
    safe_path(rest)
}

/// A non-empty relative path with no quote, tab, or empty, `.` or `..` part.
pub(crate) fn safe_path(path: &str) -> Option<String> {
    if path.is_empty() || path.starts_with(['"', '/']) || path.contains('\t') {
        return None;
    }
    if path.split('/').any(|part| matches!(part, "" | "." | "..")) {
        return None;
    }
    Some(path.to_owned())
}
