//! `_mask_data_operands` (`workspace_read_targets.py:267-373`): operands that are data, such
//! as a literal grep regex, a sed substitution or a jq filter, are blanked so they are never
//! read as paths; a literal inline program is replaced by the paths it names.

use std::sync::LazyLock;

use regex::Regex;

use super::shell_words::{
    basename, inline_code_follows, literal_path_words, literal_raw, shlex_quote,
};
use crate::normalize::{ShellDialect, ShellParseError, ShellScan, scan_shell_command};

/// `_SUBSTITUTION`.
static SUBSTITUTION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\$\(|`|[<>]\(").expect("substitution pattern compiles"));

/// Short grep options that never take the pattern, matched whole.
static PLAIN_OPTIONS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\A-[EFGINPRUabcHhIiLlnoqrsSVvwxz0-9]+\z").expect("option pattern compiles")
});

/// The scanner's state for one simple command.
#[derive(Default)]
struct Operands {
    head: String,
    seen: bool,
    expression: bool,
    value: bool,
    after_options: bool,
    jq_name: bool,
    jq_value: bool,
    words: Vec<String>,
}

impl Operands {
    fn options(&self) -> bool {
        !self.after_options
    }

    /// The jq arm: whether the operand is a literal filter or `--arg` value to blank.
    fn jq(&mut self, word: &str, raw: &str) -> bool {
        if self.jq_name {
            // `--arg NAME VALUE` passes a string; `--rawfile NAME FILE` reads its file.
            self.jq_name = false;
        } else if self.jq_value {
            self.jq_value = false;
            return !SUBSTITUTION.is_match(raw);
        } else if self.value {
            self.value = false;
        } else if self.options() && word == "--" {
            self.after_options = true;
        } else if self.options()
            && matches!(word, "--arg" | "--argjson" | "--rawfile" | "--slurpfile")
        {
            self.jq_name = true;
            self.jq_value = matches!(word, "--arg" | "--argjson");
            self.value = !self.jq_value;
        } else if self.options() && matches!(word, "-L" | "--indent") {
            self.value = true;
        } else if self.options() && matches!(word, "-f" | "--from-file") {
            self.seen = true;
        } else if self.options() && word.starts_with('-') && word != "-" {
        } else if !self.seen {
            self.seen = true;
            return literal_raw(raw);
        }
        false
    }

    /// The grep, rg and sed arm: whether the operand is a literal pattern to blank.
    fn pattern(&mut self, word: &str, raw: &str) -> bool {
        if self.value {
            self.value = false;
            return false;
        }
        let options = self.options() && !self.expression;
        if options && word == "--" {
            self.after_options = true;
            return false;
        }
        if options && matches!(word, "-e" | "--regexp" | "--expression") {
            self.expression = true;
            return false;
        }
        if options
            && matches!(
                word,
                "-f" | "--file" | "-g" | "--glob" | "-A" | "-B" | "-C" | "-m"
            )
        {
            self.value = true;
            self.seen = self.seen || matches!(word, "-f" | "--file");
            return false;
        }
        if options && word.starts_with('-') && word != "-" {
            // Unknown or attached options may already supply the pattern. Never mistake
            // the next file for regex data (e.g. -efoo, -nefoo, --file=x).
            if !PLAIN_OPTIONS.is_match(word) {
                self.seen = true;
            }
            return false;
        }
        let mut pattern = self.expression || !self.seen;
        self.seen = true;
        self.expression = false;
        if self.head == "sed" {
            pattern = pattern && sed_substitution(word);
        }
        pattern && literal_raw(raw)
    }
}

/// Whether `word` is a whole non-executing `s` command, with its delimiter escaped as
/// Python's `re.escape` would; a regex engine keeps Python's backtracking answer.
fn sed_substitution(word: &str) -> bool {
    let Some(delimiter) = word.chars().nth(1) else {
        return false;
    };
    let d = regex::escape(delimiter.encode_utf8(&mut [0; 4]));
    Regex::new(&format!(
        r"\As{d}(?:\\.|[^{d}])*{d}(?:\\.|[^{d}])*{d}[gIp0-9]*\z"
    ))
    .is_ok_and(|pattern| pattern.is_match(word))
}

/// `_mask_data_operands`. A command Python's scanner rejects with `ValueError` is returned
/// unmasked; a scan Python would finish but Rust cannot represent (a lone surrogate from an
/// ANSI-C escape, a pattern runtime limit) is `None`, which the caller reads as an unknown place
/// (coordinator ruling 68363f40).
pub(super) fn mask_data_operands(command: &str) -> Option<String> {
    mask_scanned(command, scan_shell_command(command, ShellDialect::Bash))
}

/// `mask_data_operands` over a given scan of `command`, so a test can inject a scan failure
/// at the point where its disposition is chosen.
pub(super) fn mask_scanned(
    command: &str,
    scan: Result<ShellScan, ShellParseError>,
) -> Option<String> {
    let scan = match scan {
        Ok(scan) => scan,
        Err(
            ShellParseError::UnclosedQuoteOrEscape
            | ShellParseError::UnclosedSubstitution
            | ShellParseError::UnclosedWordExpansion
            | ShellParseError::NestingLimit,
        ) => return Some(command.to_owned()),
        Err(_) => return None,
    };
    // Python edits a list of code points, and the scan's spans count code points; the raw
    // text is sliced at their byte offsets.
    let offsets: Vec<usize> = command
        .char_indices()
        .map(|(byte, _)| byte)
        .chain([command.len()])
        .collect();
    let mut masked: Vec<String> = command.chars().map(String::from).collect();
    let mut programs: Vec<(usize, usize, String)> = Vec::new();
    let mut state = Operands::default();
    for (token, &(first, last)) in scan.tokens.iter().zip(&scan.spans) {
        let word = token.value.as_str();
        if !token.quoted && matches!(word, "|" | "||" | "&&" | ";" | "&" | "\n") {
            state = Operands::default();
            continue;
        }
        let raw = &command[offsets[first]..offsets[last]];
        if !state.words.is_empty() && literal_raw(raw) && inline_code_follows(&state.words) {
            let paths: Vec<String> = literal_path_words(word)
                .iter()
                .map(|path| shlex_quote(path))
                .collect();
            programs.push((first, last, paths.join(" ")));
        }
        state.words.push(word.to_owned());
        if state.head.is_empty() {
            state.head = basename(word).to_owned();
            continue;
        }
        let blank = match state.head.as_str() {
            "jq" => state.jq(word, raw),
            "grep" | "egrep" | "fgrep" | "rg" | "sed" => state.pattern(word, raw),
            _ => false,
        };
        if blank {
            masked[first..last].fill_with(|| " ".to_owned());
        }
    }
    // A program's paths may be shorter or longer than its text, so they go in last.
    for (first, last, paths) in programs.into_iter().rev() {
        masked.splice(first..last, [paths]);
    }
    Some(masked.concat())
}
