//! Inline Ruby and Node program classification (`_inline_interpreter_classifier.py`).
//!
//! Python matches these patterns with Unicode `\w`, `\s` and `\b`. The token stream is
//! folded to ASCII first: a non-ASCII word character becomes `0` (a word character outside
//! every literal and `[A-Za-z_$]` class), non-ASCII whitespace and U+001C to U+001F become a
//! space, and any other non-ASCII character becomes U+0001. On the folded text the `regex`
//! crate's classes agree with Python's, and each character keeps its place, so the
//! security-relevant tokens and argument splits are unchanged. Python's two lookaheads are
//! checked by hand after a plain match, which keeps every search linear.

use std::sync::LazyLock;

use regex::Regex;

use crate::normalize::interpreter_segments::InlineProgram;
use crate::normalize::pyre::{py_isspace, py_word_char};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Language {
    Ruby,
    Node,
}

fn pattern(source: &str) -> Regex {
    Regex::new(source).expect("inline interpreter pattern")
}

static RUBY_MUTATION: LazyLock<Regex> = LazyLock::new(|| {
    pattern(concat!(
        r"(?:\bFile\s*\.\s*(?:delete|rename|unlink|write)\b",
        r"|\bFileUtils\s*\.\s*\w+\b",
        r"|\bIO\s*\.\s*write\b",
        r"|\bDir\s*\.\s*mkdir\b",
        r"|\bsystem\s*(?:\(|\s))",
    ))
});
static RUBY_FILE_OPEN: LazyLock<Regex> = LazyLock::new(|| pattern(r"\bFile\s*\.\s*open\s*\("));
/// `_RUBY_FILE_OPEN_BARE` up to its `(?!\s*\()` lookahead.
static RUBY_FILE_OPEN_BARE: LazyLock<Regex> = LazyLock::new(|| pattern(r"\bFile\s*\.\s*open\b"));
static RUBY_DYNAMIC_EXECUTION: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"\b(?:eval|instance_eval|class_eval|module_eval|send)\s*\("));
static NODE_FS_MUTATION: LazyLock<Regex> = LazyLock::new(|| {
    pattern(concat!(
        r"(?:\bfs\b|require\s*\(\s*__NODE_FS_MODULE__\s*\))",
        r"(?:\s*\.\s*[A-Za-z_$][\w$]*)*",
        r"\s*\.\s*(?:[A-Za-z_$][\w$]*)?",
        r"(?:write|append|unlink|rm|mkdir|rename|copy)[\w$]*\s*\(",
    ))
});
static NODE_CHILD_PROCESS: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"(?:\bchild_process\b|__NODE_CHILD_PROCESS_MODULE__)"));
/// `_NODE_DYNAMIC_EXECUTION` without its `require` branch.
static NODE_DYNAMIC_EXECUTION: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"\b(?:eval|Function)\s*\(|\bfs\s*\["));
/// The `require` branch of `_NODE_DYNAMIC_EXECUTION` up to its `(?!\s*__NODE_)` lookahead.
static NODE_REQUIRE: LazyLock<Regex> = LazyLock::new(|| pattern(r"\brequire\s*\("));

fn ascii_fold(code: &str) -> String {
    code.chars()
        .map(|ch| match ch {
            '\u{1c}'..='\u{1f}' => ' ',
            ch if ch.is_ascii() => ch,
            ch if py_word_char(ch) => '0',
            ch if py_isspace(ch) => ' ',
            _ => '\u{1}',
        })
        .collect()
}

/// `text[at:]` with Python's `\s*` skipped.
fn after_space(text: &str, at: usize) -> &str {
    text[at..].trim_start_matches(|ch: char| ch.is_ascii_whitespace() || ch == '\u{b}')
}

/// `_quoted_token`: the placeholder for one string literal and whether it is dynamic.
fn quoted_token(value: &str, language: Language) -> (&'static str, bool) {
    if language == Language::Node {
        return match value {
            "fs" | "node:fs" => ("__NODE_FS_MODULE__", false),
            "child_process" | "node:child_process" => ("__NODE_CHILD_PROCESS_MODULE__", false),
            _ => ("__STRING__", false),
        };
    }
    if value.contains("#{") {
        return ("__STRING__", true);
    }
    if value.chars().all(|ch| "rawbt+".contains(ch)) {
        if value.starts_with(['w', 'a']) {
            return ("__RUBY_MODE_WRITE__", false);
        }
        if value.starts_with('r') && !value.contains('+') {
            return ("__RUBY_MODE_READ__", false);
        }
    }
    ("__STRING__", false)
}

fn find_from(source: &[char], from: usize, needle: &str) -> Option<usize> {
    let needle: Vec<char> = needle.chars().collect();
    (from..source.len()).find(|&index| source[index..].starts_with(&needle))
}

/// `_code_tokens`: the source without comments and string bodies, keeping the literals
/// that matter, and whether it holds an unclosed or interpolated construct.
fn code_tokens(source: &str, language: Language) -> (String, bool) {
    let source: Vec<char> = source.chars().collect();
    let mut output = String::new();
    let mut indeterminate = false;
    let mut index = 0;
    while index < source.len() {
        let rest = &source[index..];
        let line_comment = match language {
            Language::Ruby => rest[0] == '#',
            Language::Node => rest.starts_with(&['/', '/']),
        };
        if line_comment {
            index = find_from(&source, index, "\n").unwrap_or(source.len());
            continue;
        }
        if language == Language::Node && rest.starts_with(&['/', '*']) {
            let Some(end) = find_from(&source, index + 2, "*/") else {
                return (output, true);
            };
            index = end + 2;
            continue;
        }
        let quote = rest[0];
        if !matches!(quote, '\'' | '"' | '`') {
            output.push(quote);
            index += 1;
            continue;
        }
        let backtick_command = language == Language::Ruby && quote == '`';
        if backtick_command {
            output.push_str("__RUBY_BACKTICK__");
        }
        index += 1;
        let mut value = String::new();
        while index < source.len() && source[index] != quote {
            if source[index] == '\\' && index + 1 < source.len() {
                value.push(source[index + 1]);
                index += 2;
            } else {
                value.push(source[index]);
                index += 1;
            }
        }
        if index >= source.len() {
            return (output, true);
        }
        index += 1;
        if language == Language::Node && quote == '`' && value.contains("${") {
            indeterminate = true;
        }
        if !backtick_command {
            let (token, token_indeterminate) = quoted_token(&value, language);
            output.push_str(token);
            indeterminate |= token_indeterminate;
        }
    }
    (output, indeterminate)
}

/// `_parenthesized_arguments`: the comma-split arguments up to the matching `)`.
fn parenthesized_arguments(code: &str, start: usize) -> Option<Vec<&str>> {
    let mut arguments = Vec::new();
    let mut argument_start = start;
    let mut depth = 1;
    for (offset, ch) in code[start..].char_indices() {
        let index = start + offset;
        match ch {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    arguments.push(&code[argument_start..index]);
                    return Some(arguments);
                }
            }
            ',' if depth == 1 => {
                arguments.push(&code[argument_start..index]);
                argument_start = index + 1;
            }
            _ => {}
        }
    }
    None
}

fn ruby_open_mode(arguments: &[&str]) -> Option<InlineProgram> {
    let mode = arguments.get(1)?;
    if mode.contains("__RUBY_MODE_WRITE__") {
        Some(InlineProgram::Mutation)
    } else if !mode.contains("__RUBY_MODE_READ__") {
        Some(InlineProgram::Indeterminate)
    } else {
        None
    }
}

/// `_ruby_file_open_classification`.
fn ruby_file_open(code: &str) -> Option<InlineProgram> {
    for found in RUBY_FILE_OPEN.find_iter(code) {
        let Some(arguments) = parenthesized_arguments(code, found.end()) else {
            return Some(InlineProgram::Indeterminate);
        };
        if let Some(classification) = ruby_open_mode(&arguments) {
            return Some(classification);
        }
    }
    let mut at = 0;
    while let Some(found) = RUBY_FILE_OPEN_BARE.find_at(code, at) {
        at = found.end();
        if after_space(code, at).starts_with('(') {
            continue;
        }
        let length = code[at..].find([';', '\n']).unwrap_or(code.len() - at);
        if length == 0 {
            continue;
        }
        let arguments: Vec<&str> = code[at..at + length].split(',').collect();
        at += length;
        if arguments.len() == 1 {
            continue;
        }
        if let Some(classification) = ruby_open_mode(&arguments) {
            return Some(classification);
        }
    }
    None
}

/// Whether the owner of an inline-classifier fixed pattern accepts `subject`, read through
/// the same ASCII fold the classifier applies; `None` for another id.
#[cfg(feature = "test-support")]
pub(in crate::normalize) fn fixed_regex(id: &str, subject: &str) -> Option<bool> {
    let code = ascii_fold(subject);
    Some(match id {
        "ruby_mutation" => RUBY_MUTATION.is_match(&code),
        "ruby_file_open" => RUBY_FILE_OPEN.is_match(&code),
        // `(?!\s*\()(?P<arguments>[^;\n]+)` after the bare match.
        "ruby_file_open_bare" => RUBY_FILE_OPEN_BARE.find_iter(&code).any(|found| {
            !after_space(&code, found.end()).starts_with('(')
                && code[found.end()..]
                    .chars()
                    .next()
                    .is_some_and(|ch| !matches!(ch, ';' | '\n'))
        }),
        "ruby_dynamic" => RUBY_DYNAMIC_EXECUTION.is_match(&code),
        "ruby_open_mode" => subject.chars().all(|ch| "rawbt+".contains(ch)),
        "node_mutation" => NODE_FS_MUTATION.is_match(&code),
        "node_process" => NODE_CHILD_PROCESS.is_match(&code),
        "node_dynamic" => node_dynamic_execution(&code),
        _ => return None,
    })
}

fn node_dynamic_execution(code: &str) -> bool {
    NODE_DYNAMIC_EXECUTION.is_match(code)
        || NODE_REQUIRE
            .find_iter(code)
            .any(|found| !after_space(code, found.end()).starts_with("__NODE_"))
}

/// `_classify_interpreter_source(interpreter, source)`.
pub(crate) fn classify_interpreter_source(interpreter: &str, source: &str) -> InlineProgram {
    match interpreter {
        "ruby" => {
            let (code, indeterminate) = code_tokens(source, Language::Ruby);
            let code = ascii_fold(&code);
            if code.contains("__RUBY_BACKTICK__") || RUBY_MUTATION.is_match(&code) {
                return InlineProgram::Mutation;
            }
            if let Some(classification) = ruby_file_open(&code) {
                return classification;
            }
            if indeterminate || RUBY_DYNAMIC_EXECUTION.is_match(&code) {
                return InlineProgram::Indeterminate;
            }
            InlineProgram::ReadOnly
        }
        "node" => {
            let (code, indeterminate) = code_tokens(source, Language::Node);
            let code = ascii_fold(&code);
            if NODE_CHILD_PROCESS.is_match(&code) || NODE_FS_MUTATION.is_match(&code) {
                return InlineProgram::Mutation;
            }
            if indeterminate || node_dynamic_execution(&code) {
                return InlineProgram::Indeterminate;
            }
            InlineProgram::ReadOnly
        }
        _ => InlineProgram::Indeterminate,
    }
}

/// `_classify_inline_interpreter(interpreter, arguments)`.
pub(crate) fn classify_inline_interpreter(
    interpreter: &str,
    arguments: &[String],
) -> InlineProgram {
    let node = interpreter == "node";
    for (index, argument) in arguments.iter().enumerate() {
        if argument == "-e" || (node && argument == "--eval") {
            return arguments
                .get(index + 1)
                .map_or(InlineProgram::Indeterminate, |source| {
                    classify_interpreter_source(interpreter, source)
                });
        }
        if node && let Some(source) = argument.strip_prefix("--eval=") {
            return classify_interpreter_source(interpreter, source);
        }
    }
    InlineProgram::Indeterminate
}
