//! Code navigation: the metadata segment classification merges, and the recovery that
//! decides whether a navigation must go through the code index.

pub(crate) mod metadata;
pub(crate) mod recovery;

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};

use crate::normalize::cwd::apply_cd;
use crate::normalize::navigation::{Navigation, SourceRead};
use crate::normalize::paths::rebase_shell_paths;
use crate::normalize::pyre::py_word_char;

/// The most source lines a read may return and still be narrow context.
pub(crate) const MAX_NARROW_SOURCE_LINES: u64 = 40;
/// The most source bytes a read may return and still be narrow context.
pub(crate) const MAX_NARROW_SOURCE_BYTES: u64 = 4096;
const STDIN_OPERANDS: [&str; 3] = ["-", "/dev/stdin", "/dev/fd/0"];
const HEAD_TAIL_VALUE_OPTIONS: [&str; 4] = ["-n", "-c", "--lines", "--bytes"];
const COUNT_VALUE_OPTIONS: [&str; 4] = HEAD_TAIL_VALUE_OPTIONS;
const COUNT_FLAG_OPTIONS: [&str; 5] = ["-q", "-v", "--quiet", "--silent", "--verbose"];
/// Shell variables a navigation path may name (`_KNOWN_NAVIGATION_SHELL_REFERENCE`).
const KNOWN_REFERENCES: [&str; 3] = ["HOME", "PWD", "TMPDIR"];

static COUNT_WORD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\A(?:-[nc]\d+|-\d+|--(?:lines|bytes)=\d+)\z").expect("count word pattern")
});

/// Code navigation as segment classification reads it.
#[derive(Debug, Default)]
pub(crate) struct CodeNavigation;

impl Navigation for CodeNavigation {
    fn rebase_paths(&mut self, paths: &[String], cwd: Option<&str>) -> Vec<String> {
        let expanded: Vec<String> = paths
            .iter()
            .map(|path| apply_cd(None, &expand_known_references(path)))
            .collect();
        rebase_shell_paths(&expanded, cwd)
    }

    fn sed_line_count(&mut self, parts: &[String], positional: &[String]) -> Option<u64> {
        metadata::sed_line_count(parts, positional)
    }

    fn source_read(&mut self, paths: &[String], read: SourceRead) -> Map<String, Value> {
        metadata::source_read(paths, read)
    }

    fn search(&mut self, _paths: &[String]) -> Map<String, Value> {
        metadata::search()
    }

    fn find(&mut self, parts: &[String], paths: &[String]) -> Map<String, Value> {
        metadata::find(parts, paths)
    }

    fn xargs_read(&mut self, reader: &[String], replaced: bool) -> Map<String, Value> {
        let (line_count, byte_count) = metadata::head_tail_counts(reader);
        // One count bound with no operands holds per file; anything else may read whole files.
        let narrow = !replaced
            && reader
                .first()
                .is_some_and(|name| matches!(name.as_str(), "head" | "tail"))
            && count_only_reader(reader)
            && metadata::narrow_counts(line_count, byte_count);
        let scope = if line_count.is_some() {
            "line_range"
        } else if byte_count.is_some() {
            "byte_range"
        } else {
            "full_file"
        };
        let mut navigation = Map::new();
        navigation.insert("canonical_code_navigation_action".into(), json!("read"));
        navigation.insert("canonical_code_navigation_broad".into(), json!(!narrow));
        navigation.insert("canonical_narrow_source_context".into(), json!(narrow));
        navigation.insert("canonical_source_read_scope".into(), json!(scope));
        navigation.insert(
            "_canonical_code_navigation_scope_unknown".into(),
            json!(true),
        );
        navigation
    }

    fn head_tail_counts(&mut self, parts: &[String]) -> (Option<u64>, Option<u64>) {
        metadata::head_tail_counts(parts)
    }

    fn head_tail_value_options(&mut self) -> Vec<String> {
        HEAD_TAIL_VALUE_OPTIONS.map(String::from).to_vec()
    }

    fn stdin_operands(&mut self) -> Vec<String> {
        STDIN_OPERANDS.map(String::from).to_vec()
    }
}

/// `_count_only_reader`: head/tail with exactly one count option and no operands or
/// follow mode.
pub(crate) fn count_only_reader(reader: &[String]) -> bool {
    let mut counts = 0;
    let mut index = 1;
    while let Some(word) = reader.get(index) {
        if COUNT_VALUE_OPTIONS.contains(&word.as_str()) {
            counts += 1;
            index += 2;
        } else if COUNT_WORD.is_match(word) {
            counts += 1;
            index += 1;
        } else if COUNT_FLAG_OPTIONS.contains(&word.as_str()) {
            index += 1;
        } else {
            return false;
        }
    }
    counts == 1 && index == reader.len()
}

/// Replace `$HOME`, `${HOME}`, `$TMPDIR` and `${TMPDIR}` with the environment's value and
/// `$PWD` with `.`, unless escaped or preceded by `$`; an unset variable stays literal.
fn expand_known_references(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    let mut previous = None;
    let mut rest = path;
    while let Some(ch) = rest.chars().next() {
        if ch == '$'
            && !matches!(previous, Some('\\' | '$'))
            && let Some((name, length)) = known_reference(&rest[1..])
        {
            let reference = &rest[..1 + length];
            if name == "PWD" {
                out.push('.');
            } else {
                match std::env::var(name) {
                    Ok(value) => out.push_str(&value),
                    Err(_) => out.push_str(reference),
                }
            }
            previous = reference.chars().last();
            rest = &rest[1 + length..];
            continue;
        }
        out.push(ch);
        previous = Some(ch);
        rest = &rest[ch.len_utf8()..];
    }
    out
}

/// The known variable a reference body names, with the body's length.
fn known_reference(body: &str) -> Option<(&'static str, usize)> {
    KNOWN_REFERENCES.into_iter().find_map(|name| {
        if let Some(rest) = body.strip_prefix('{')
            && rest.strip_prefix(name)?.starts_with('}')
        {
            return Some((name, name.len() + 2));
        }
        let rest = body.strip_prefix(name)?;
        (!rest.chars().next().is_some_and(py_word_char)).then_some((name, name.len()))
    })
}
