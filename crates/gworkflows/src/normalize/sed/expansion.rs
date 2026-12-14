//! Expand a sed program word whose expansions are proven before sed parses it
//! (`_sed_expansion.py`).
//!
//! Only two expansions qualify, both inside double quotes so no splitting or globbing
//! follows: `$((...))` arithmetic, whose result is an integer, and `$name`/`${name}`
//! bound to a literal by the command's leading bare assignments. Anything else leaves
//! the program unresolved.

use super::super::pyre::{py_isspace, py_word_char as word_char};
use std::collections::BTreeMap;

/// Stands in for an arithmetic result when the program is checked for write commands.
const ARITHMETIC_RESULT: &str = "1";

fn name_start(ch: char) -> bool {
    ch.is_ascii_alphabetic() || ch == '_'
}

/// `(?:[\w\s+\-*/%()]|\$[A-Za-z_])*` over the whole body: names, numbers and operators
/// only, so no subscript, substitution or quote reaches eval.
fn arithmetic_body(body: &[char]) -> bool {
    let mut index = 0;
    while index < body.len() {
        let ch = body[index];
        if word_char(ch) || py_isspace(ch) || "+-*/%()".contains(ch) {
            index += 1;
        } else if ch == '$' && body.get(index + 1).is_some_and(|&next| name_start(next)) {
            index += 2;
        } else {
            return false;
        }
    }
    true
}

/// Index of the `))` closing an arithmetic expansion whose body begins at `start`.
fn arithmetic_end(word: &[char], start: usize) -> Option<usize> {
    let mut depth = 0usize;
    for index in start..word.len() {
        match word[index] {
            '(' => depth += 1,
            ')' if depth == 0 => {
                return (word.get(index + 1) == Some(&')')).then_some(index);
            }
            ')' => depth -= 1,
            _ => {}
        }
    }
    None
}

/// `\$(?:\{([A-Za-z_]\w*)\}|([A-Za-z_]\w*))` at `start`: the name and the match end.
fn parameter(word: &[char], start: usize) -> Option<(String, usize)> {
    let braced = word.get(start + 1) == Some(&'{');
    let begin = start + 1 + usize::from(braced);
    if !word.get(begin).is_some_and(|&ch| name_start(ch)) {
        return None;
    }
    let mut end = begin + 1;
    while word.get(end).is_some_and(|&ch| word_char(ch)) {
        end += 1;
    }
    let name: String = word[begin..end].iter().collect();
    if braced {
        return (word.get(end) == Some(&'}')).then_some((name, end + 1));
    }
    Some((name, end))
}

/// The program sed receives and whether arithmetic stood in for a value; `None` when
/// some part of the word is not proven literal.
pub(crate) fn expand_sed_program(
    raw_word: &str,
    bindings: &BTreeMap<String, String>,
) -> Option<(String, bool)> {
    let word: Vec<char> = raw_word.chars().collect();
    let mut expanded = String::new();
    let mut arithmetic = false;
    let mut quoted = false;
    let mut index = 0;
    while index < word.len() {
        let ch = word[index];
        if ch == '\'' && !quoted {
            let end = (index + 1..word.len()).find(|&at| word[at] == '\'')?;
            expanded.extend(&word[index + 1..end]);
            index = end + 1;
        } else if ch == '"' {
            quoted = !quoted;
            index += 1;
        } else if ch == '\\' {
            let escaped = *word.get(index + 1)?;
            if quoted && !"$`\"\\\n".contains(escaped) {
                expanded.push(ch);
            }
            expanded.push(escaped);
            index += 2;
        } else if ch == '$' {
            if !quoted {
                return None;
            }
            if word.get(index + 1) == Some(&'(') && word.get(index + 2) == Some(&'(') {
                let close = arithmetic_end(&word, index + 3)?;
                if !arithmetic_body(&word[index + 3..close]) {
                    return None;
                }
                expanded.push_str(ARITHMETIC_RESULT);
                arithmetic = true;
                index = close + 2;
                continue;
            }
            let (name, end) = parameter(&word, index)?;
            expanded.push_str(bindings.get(&name)?);
            index = end;
        } else if ch == '`' || (!quoted && (py_isspace(ch) || "*?[]{}~".contains(ch))) {
            return None;
        } else {
            expanded.push(ch);
            index += 1;
        }
    }
    (!quoted).then_some((expanded, arithmetic))
}
