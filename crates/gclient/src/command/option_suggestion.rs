//! Click's unknown-option suggestion, shared by every operator verb.
//!
//! Click 8.4.2 (`click/parser.py` `_match_long_opt`, `click/exceptions.py` `NoSuchOption`) reports
//! an unknown `--option` with `difflib.get_close_matches(option, long_options)` (n = 3, cutoff 0.6).
//! This tests-first stub suggests nothing; the port lands with the fix.

/// The long options close to `word`, best first, as `difflib.get_close_matches` returns them.
pub(crate) fn close_matches<'a>(_word: &str, _possibilities: &[&'a str]) -> Vec<&'a str> {
    Vec::new()
}

/// Click's `No such option` message for `option`, with its suggestion when one applies.
pub(crate) fn no_such_option(option: &str, _long_options: &[&str]) -> String {
    format!("No such option '{option}'.")
}

#[cfg(test)]
#[path = "../../tests/option_suggestion.rs"]
mod tests;
