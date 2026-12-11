//! Code-navigation metadata for shell segments (`code_navigation.py`).

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};

use super::{MAX_NARROW_SOURCE_BYTES, MAX_NARROW_SOURCE_LINES};
use crate::normalize::navigation::SourceRead;

const CODE_FILE_EXTENSIONS: [&str; 17] = [
    "py", "rs", "ts", "tsx", "js", "jsx", "go", "java", "rb", "c", "cpp", "h", "hpp", "cs", "kt",
    "swift", "scala",
];
const GCODE_NAVIGATION_COMMANDS: [&str; 19] = [
    "grep",
    "search",
    "search-symbol",
    "search-text",
    "search-content",
    "outline",
    "symbol",
    "symbol-at",
    "symbols",
    "callers",
    "callees",
    "graph view",
    "usages",
    "imports",
    "path",
    "blast-radius",
    "tree",
    "repo-outline",
    "kinds",
];
const GCODE_SEARCH_COMMANDS: [&str; 5] = [
    "grep",
    "search",
    "search-symbol",
    "search-text",
    "search-content",
];
const FIND_FILESYSTEM_ONLY_PREDICATES: [&str; 31] = [
    "-amin",
    "-anewer",
    "-atime",
    "-cmin",
    "-cnewer",
    "-ctime",
    "-delete",
    "-empty",
    "-exec",
    "-execdir",
    "-executable",
    "-fls",
    "-fprint",
    "-fprintf",
    "-fstype",
    "-inum",
    "-links",
    "-ls",
    "-mmin",
    "-mount",
    "-mtime",
    "-newer",
    "-ok",
    "-okdir",
    "-perm",
    "-printf",
    "-readable",
    "-samefile",
    "-size",
    "-writable",
    "-xdev",
];
const LONG_COUNT_OPTIONS: [(&str, char); 2] = [("--lines", 'n'), ("--bytes", 'c')];

static SED_QUIET_LINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A(\d+)p\z").expect("sed line pattern"));
static SED_QUIET_RANGE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A(\d+),(\d+)p\z").expect("sed range pattern"));
static SED_QUIET_OFFSET: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A(\d+),\+(\d+)p\z").expect("sed offset pattern"));
static SED_KEEP_RANGE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A(\d+),(\d+)!d\z").expect("sed keep range pattern"));
static SED_KEEP_LINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A(\d+)!d\z").expect("sed keep line pattern"));
static NUMERIC_OPTION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A-\d+\z").expect("numeric option pattern"));

/// Whether a navigation-window fixed pattern accepts `subject`; `None` for another id.
#[cfg(feature = "test-support")]
pub(crate) fn fixed_regex(id: &str, subject: &str) -> Option<bool> {
    let owner: &Regex = match id {
        "navigation_sed_line" => &SED_QUIET_LINE,
        "navigation_sed_range" => &SED_QUIET_RANGE,
        "navigation_sed_relative" => &SED_QUIET_OFFSET,
        "navigation_sed_delete_range" => &SED_KEEP_RANGE,
        "navigation_sed_delete_line" => &SED_KEEP_LINE,
        "navigation_numeric_flag" => &NUMERIC_OPTION,
        _ => return None,
    };
    Some(owner.is_match(subject))
}

/// `code_navigation.shell_command_name`.
fn shell_command_name(command: &str) -> &str {
    command.rsplit('/').next().unwrap_or(command)
}

/// The value of one Unicode decimal digit (`Nd`), which come in runs starting at zero.
fn digit_value(ch: char) -> Option<u64> {
    static ND: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\A\p{Nd}\z").expect("Nd"));
    let is_nd = |ch: char| ND.is_match(ch.encode_utf8(&mut [0; 4]));
    if !is_nd(ch) {
        return None;
    }
    let mut start = u32::from(ch);
    while let Some(previous) = start.checked_sub(1).and_then(char::from_u32)
        && is_nd(previous)
    {
        start -= 1;
    }
    Some(u64::from((u32::from(ch) - start) % 10))
}

/// Python `int(text)` for a `str.isdecimal()` string, saturating past `u64`.
pub(crate) fn decimal(text: &str) -> Option<u64> {
    if text.is_empty() {
        return None;
    }
    text.chars().try_fold(0u64, |total, ch| {
        Some(total.saturating_mul(10).saturating_add(digit_value(ch)?))
    })
}

/// `_positive_int` for a string value.
pub(crate) fn positive_int(text: &str) -> Option<u64> {
    decimal(text).filter(|&value| value > 0)
}

/// `sed_line_count`: the sum of literal sed window sizes, or `None` without any.
pub(crate) fn sed_line_count(parts: &[String], positional: &[String]) -> Option<u64> {
    let quiet = sed_has_quiet_option(parts);
    let total: u64 = positional
        .iter()
        .filter_map(|token| literal_sed_window_line_count(token, quiet))
        .fold(0, u64::saturating_add);
    (total > 0).then_some(total)
}

fn literal_sed_window_line_count(token: &str, quiet: bool) -> Option<u64> {
    let number = |captures: &regex::Captures<'_>, group: usize| decimal(&captures[group]);
    let range = |captures: &regex::Captures<'_>| window_size(&captures[1], &captures[2]);
    if quiet {
        if SED_QUIET_LINE.is_match(token) {
            return Some(1);
        }
        if let Some(captures) = SED_QUIET_RANGE.captures(token) {
            return range(&captures);
        }
        if let Some(captures) = SED_QUIET_OFFSET.captures(token) {
            return Some(number(&captures, 2)?.saturating_add(1));
        }
    }
    if let Some(captures) = SED_KEEP_RANGE.captures(token) {
        return range(&captures);
    }
    SED_KEEP_LINE.is_match(token).then_some(1)
}

/// `end - start + 1` over decimal numerals of any length, as Python's integers compute it;
/// `None` when `end < start`. A size past `u64::MAX` saturates there.
fn window_size(start: &str, end: &str) -> Option<u64> {
    let digits = |text: &str| -> Option<Vec<u64>> {
        let values = text
            .chars()
            .map(digit_value)
            .collect::<Option<Vec<u64>>>()?;
        let first = values.iter().position(|&digit| digit != 0);
        Some(first.map_or_else(Vec::new, |first| values[first..].to_vec()))
    };
    let (start, end) = (digits(start)?, digits(end)?);
    if (end.len(), &end) < (start.len(), &start) {
        return None;
    }
    let mut borrow = 0;
    let mut difference = Vec::with_capacity(end.len());
    for (place, &digit) in end.iter().rev().enumerate() {
        let below = start
            .len()
            .checked_sub(place + 1)
            .map_or(0, |index| start[index])
            + borrow;
        borrow = u64::from(digit < below);
        difference.push(digit + 10 * borrow - below);
    }
    let size = difference.iter().rev().fold(0u64, |total, &digit| {
        total.saturating_mul(10).saturating_add(digit)
    });
    Some(size.saturating_add(1))
}

fn sed_has_quiet_option(parts: &[String]) -> bool {
    parts.iter().skip(1).any(|part| {
        matches!(part.as_str(), "--quiet" | "--silent")
            || (!part.starts_with("--") && part.starts_with('-') && part[1..].contains('n'))
    })
}

/// The last head/tail count option as `('n' | 'c', value)`; head obeys the last one.
fn last_count_option(parts: &[String]) -> Option<(char, Option<String>)> {
    if !matches!(shell_command_name(parts.first()?), "head" | "tail") {
        return None;
    }
    let mut last = None;
    let mut index = 1;
    while index < parts.len() {
        let part = parts[index].as_str();
        let following = parts.get(index + 1).cloned();
        index += 1;
        if part == "--" {
            break;
        }
        let (name, value) = match part.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (part, None),
        };
        // getopt_long accepts any unambiguous abbreviation, such as `--l` or `--byt`.
        let mode = LONG_COUNT_OPTIONS
            .iter()
            .find(|(option, _)| name.chars().count() > 2 && option.starts_with(name))
            .map(|&(_, short)| short);
        if let Some(mode) = mode {
            match value {
                Some(value) => last = Some((mode, Some(value.to_owned()))),
                None => {
                    last = Some((mode, following));
                    index += 1;
                }
            }
        } else if NUMERIC_OPTION.is_match(part) {
            last = Some(('n', Some(part[1..].to_owned())));
        } else if part.starts_with('-') && !part.starts_with("--") {
            // Short options bundle (`-qc`, `-qn5`); a count takes the rest or the next word.
            for (offset, flag) in part.char_indices().skip(1) {
                if matches!(flag, 'n' | 'c') {
                    let rest = &part[offset + flag.len_utf8()..];
                    if rest.is_empty() {
                        last = Some((flag, following));
                        index += 1;
                    } else {
                        last = Some((flag, Some(rest.to_owned())));
                    }
                    break;
                }
            }
        }
    }
    last
}

/// `(count_option_line_count(parts), count_option_byte_count(parts))`.
pub(crate) fn head_tail_counts(parts: &[String]) -> (Option<u64>, Option<u64>) {
    match last_count_option(parts) {
        Some((mode, Some(value))) => {
            let count = positive_int(&value);
            if mode == 'n' {
                (count, None)
            } else {
                (None, count)
            }
        }
        _ => (None, None),
    }
}

fn is_source_file_path(path: &str) -> bool {
    let extension = path.rsplit('.').next().unwrap_or(path).to_lowercase();
    CODE_FILE_EXTENSIONS.contains(&extension.as_str())
}

/// Whether `path` may hold source: anything but a file whose extension marks it non-source.
fn may_hold_source(path: &str) -> bool {
    if path.ends_with('/') || matches!(path, "." | "..") {
        return true;
    }
    let name = path.rsplit('/').next().unwrap_or(path);
    match name.rsplit_once('.') {
        // No extension, or a lone leading dot (`.github` may be a directory).
        None | Some(("", _)) => true,
        Some((_, extension)) => CODE_FILE_EXTENSIONS.contains(&extension.to_lowercase().as_str()),
    }
}

/// Whether a count bounds a read to narrow source context.
pub(crate) fn narrow_counts(line_count: Option<u64>, byte_count: Option<u64>) -> bool {
    line_count.is_some_and(|count| count <= MAX_NARROW_SOURCE_LINES)
        || byte_count.is_some_and(|count| count <= MAX_NARROW_SOURCE_BYTES)
}

/// `source_read_navigation_metadata`.
pub(crate) fn source_read(paths: &[String], read: SourceRead) -> Map<String, Value> {
    let has_source_path = paths.iter().any(|path| is_source_file_path(path));
    let deferred = read.defer_unresolved
        && paths
            .iter()
            .any(|path| path.contains('$') || path.contains('`'));
    if !has_source_path && !deferred {
        return Map::new();
    }
    let narrow = narrow_counts(read.line_count, read.byte_count);
    let mut metadata = Map::new();
    metadata.insert("canonical_code_navigation_action".into(), json!("read"));
    metadata.insert("canonical_code_navigation_broad".into(), json!(!narrow));
    metadata.insert("canonical_narrow_source_context".into(), json!(narrow));
    metadata.insert(
        "canonical_source_read_scope".into(),
        json!(read.read_scope.as_str()),
    );
    if let Some(count) = read.line_count {
        metadata.insert("canonical_source_line_count".into(), json!(count));
    }
    if let Some(count) = read.byte_count {
        metadata.insert("canonical_source_byte_count".into(), json!(count));
    }
    if !has_source_path {
        // Unproven operands must not suppress the read-kind fallback.
        let mut deferred = Map::new();
        deferred.insert(
            "_canonical_deferred_source_read".into(),
            Value::Object(metadata),
        );
        return deferred;
    }
    metadata
}

/// `search_navigation_metadata`: gcode content search covers safe project text too.
pub(crate) fn search() -> Map<String, Value> {
    let mut metadata = Map::new();
    metadata.insert("canonical_code_navigation_action".into(), json!("search"));
    metadata.insert("canonical_code_navigation_broad".into(), json!(true));
    metadata
}

/// `find_navigation_metadata`: enumeration that `gcode tree` serves unless a predicate
/// depends on live filesystem metadata, output formatting or side effects.
pub(crate) fn find(parts: &[String], paths: &[String]) -> Map<String, Value> {
    let broad = paths.is_empty() || paths.iter().any(|path| may_hold_source(path));
    let supported = !parts.iter().skip(1).any(|part| {
        FIND_FILESYSTEM_ONLY_PREDICATES.contains(&part.as_str()) || part.starts_with("-newer")
    });
    let mut metadata = Map::new();
    metadata.insert(
        "canonical_code_navigation_action".into(),
        json!("enumerate"),
    );
    metadata.insert("canonical_code_navigation_broad".into(), json!(broad));
    metadata.insert(
        "canonical_code_navigation_gcode_supported".into(),
        json!(supported),
    );
    metadata
}

/// `gcode_navigation_metadata`: the action and metadata of a gcode navigation command.
pub(crate) fn gcode_navigation(parts: &[String]) -> Option<(&'static str, Map<String, Value>)> {
    if parts.len() < 2 || shell_command_name(&parts[0]) != "gcode" {
        return None;
    }
    let mut index = 1;
    while let Some(option) = parts.get(index) {
        if matches!(option.as_str(), "--project" | "--format") {
            index += 2;
        } else if matches!(option.as_str(), "--quiet" | "--verbose" | "--allow-stale")
            || option.starts_with("--project=")
            || option.starts_with("--format=")
        {
            index += 1;
        } else {
            break;
        }
    }
    let mut subcommand = parts.get(index)?.clone();
    if subcommand == "graph" && parts.get(index + 1).is_some_and(|next| next == "view") {
        subcommand = "graph view".to_owned();
    }
    if !GCODE_NAVIGATION_COMMANDS.contains(&subcommand.as_str()) {
        return None;
    }
    let kind = if GCODE_SEARCH_COMMANDS.contains(&subcommand.as_str()) {
        "search"
    } else {
        "read"
    };
    let mut metadata = Map::new();
    metadata.insert("canonical_code_index_navigation".into(), json!(true));
    metadata.insert(
        "canonical_code_index_command".into(),
        json!(format!("gcode {subcommand}")),
    );
    metadata.insert("canonical_code_navigation_action".into(), json!(kind));
    Some((kind, metadata))
}
