//! Directory proofs of a segment's words (`shell_execution.py:120-159`).

use std::sync::LazyLock;

use regex::Regex;

use crate::normalize::commands::shell_command_name;
use crate::normalize::words::{UnwrapOptions, unwrap};

/// A command word that names one file before expansion: a slash, and no parameter,
/// command, brace, glob, quote or function-definition syntax.
static STATIC_PATH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\A[\w.~+-]*(?:/[\w.~+-]*)+\z").expect("static path pattern")
});

/// Wrappers whose options start the program elsewhere (`env -C`, `sudo -D`, `sudo -i`).
const DIRECTORY_WRAPPERS: [&str; 2] = ["env", "sudo"];

/// `preserves_directory`: whether a segment provably leaves this shell's directory
/// unchanged.
///
/// Git and the boolean builtins preserve cwd, as do programs invoked by static paths.
/// Other names may be functions or aliases that change directory. A path followed by
/// `()` defines a function under that name.
pub(super) fn preserves_directory(words: &[String]) -> bool {
    let words = unwrap(words, UnwrapOptions::default()).words;
    let Some(first) = words.first() else {
        return true;
    };
    (matches!(first.as_str(), "true" | "false" | "git") || STATIC_PATH.is_match(first))
        && !matches!(words.get(1).map(String::as_str), Some("()" | "("))
}

/// `starts_elsewhere`: whether a wrapper may start the segment's program in another
/// directory.
pub(crate) fn starts_elsewhere(words: &[String]) -> bool {
    let command = unwrap(words, UnwrapOptions::default()).words;
    let head = command
        .first()
        .and_then(|program| words.iter().position(|word| word == program))
        .map_or(words, |end| &words[..end]);
    head.iter()
        .any(|word| DIRECTORY_WRAPPERS.contains(&shell_command_name(word)))
}
