//! Expand the variable command words a command line sets before they are matched, as
//! `src/gobby/workflows/engine/command_matching_variables.py` does.
//!
//! Command matching reads words as text, but the shell expands `$name` before it runs a word:
//! `x=ps; $x aux` runs `ps aux`. The pinned ps shim is known without an assignment. A name the
//! command line never sets stays text. A parameter operator other than a default and a braced
//! body this matcher cannot parse read as `ps`, the reading that must not run unseen.

use std::sync::LazyLock;

use regex::{Captures, Regex};

use crate::normalize::pyre::py_isspace;
use crate::normalize::words::shlex_quote;

/// The environment variable that names the pinned ps shim in every seat that sets it.
const PS_SHIM: &str = "GOBBY_PS_SHIM";
/// The ps reading given to an operator this matcher cannot evaluate.
const OPAQUE_VALUE: &str = "ps";
/// Builtins whose leading assignments set shell variables, as plain assignments do.
const DECLARATIONS: [&str; 5] = ["export", "declare", "local", "typeset", "readonly"];

pub(crate) static ASSIGNMENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)\A([A-Za-z_][A-Za-z0-9_]*)=(.*)\z").expect("assignment pattern")
});
// One level of nested braces is enough for `${x:-${y}}`; deeper nesting reads as opaque.
pub(crate) static REFERENCE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"\$(?:\{(?P<indirect>!?)(?P<braced>[A-Za-z_][A-Za-z0-9_]*)",
        r"(?P<operator>(?:[^{}]|\$\{[^{}]*\})*)\}",
        r"|(?P<bare>[A-Za-z_][A-Za-z0-9_]*)",
        r"|\{(?P<unparsed>(?:[^{}]|\$\{[^{}]*\})*)\})",
    ))
    .expect("reference pattern")
});
pub(crate) static DEFAULT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)\A:?-(.*)\z").expect("default pattern"));

/// The names a command line has set, in the order Python's dict keeps them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Names(Vec<(String, String)>);

impl Names {
    /// The names a command line resolves before it assigns any.
    pub(crate) fn initial() -> Self {
        Self(vec![(PS_SHIM.to_owned(), "ps".to_owned())])
    }

    fn get(&self, name: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    fn set(&mut self, name: &str, value: String) {
        match self.0.iter_mut().find(|(key, _)| key == name) {
            Some(entry) => entry.1 = value,
            None => self.0.push((name.to_owned(), value)),
        }
    }

    /// `dict.update`: later values win and keep the first key's place.
    pub(crate) fn update(&mut self, other: &Self) {
        for (name, value) in &other.0 {
            self.set(name, value.clone());
        }
    }

    /// Shell text that restores the literal names a command line assigned, ahead of a nested
    /// script that is parsed on its own. The pinned shim is not passed: every nested parse
    /// starts with it already known.
    pub(crate) fn assignment_prefix(&self) -> String {
        self.0
            .iter()
            .filter(|(name, value)| !(name == PS_SHIM && value == "ps"))
            .map(|(name, value)| format!("{name}={}; ", shlex_quote(value)))
            .collect()
    }
}

#[cfg(feature = "test-support")]
impl Names {
    /// Names in the given order, for the conformance probes.
    pub(super) fn from_pairs(pairs: Vec<(String, String)>) -> Self {
        Self(pairs)
    }

    pub(super) fn pairs(&self) -> &[(String, String)] {
        &self.0
    }
}

/// Expand one pipeline stage's words, then record the assignments it makes.
///
/// A leading assignment, or one after `export` and its kin, sets `names` for the stages that
/// follow. Its value is not split. Other words split on whitespace the way an unquoted
/// expansion does, and a word that expands to nothing drops out.
pub(crate) fn expand_stage(words: &[String], names: &mut Names) -> Vec<String> {
    let mut expanded = Vec::new();
    let mut assigned = Names(Vec::new());
    let mut leading = true;
    for (index, word) in words.iter().enumerate() {
        if leading && let Some(assignment) = ASSIGNMENT.captures(word) {
            let value = expand(&assignment[2], names);
            expanded.push(format!("{}={value}", &assignment[1]));
            assigned.set(&assignment[1], value);
            continue;
        }
        leading = index == 0 && DECLARATIONS.contains(&word.as_str());
        let value = expand(word, names);
        if value == *word {
            expanded.push(word.clone());
        } else {
            expanded.extend(
                value
                    .split(py_isspace)
                    .filter(|part| !part.is_empty())
                    .map(str::to_owned),
            );
        }
    }
    names.update(&assigned);
    expanded
}

pub(super) fn expand(text: &str, names: &Names) -> String {
    REFERENCE
        .replace_all(text, |reference: &Captures<'_>| {
            reference_value(reference, names)
        })
        .into_owned()
}

fn reference_value(reference: &Captures<'_>, names: &Names) -> String {
    if reference.name("unparsed").is_some() {
        return OPAQUE_VALUE.to_owned();
    }
    if let Some(bare) = reference.name("bare") {
        return names.get(bare.as_str()).unwrap_or(&reference[0]).to_owned();
    }
    let name = &reference["braced"];
    let operator = &reference["operator"];
    let default = DEFAULT.captures(operator);
    if !reference["indirect"].is_empty()
        || (!operator.is_empty() && (operator.contains('$') || default.is_none()))
    {
        return OPAQUE_VALUE.to_owned();
    }
    if let Some(value) = names.get(name)
        && !(default.is_some() && operator.starts_with(':') && value.is_empty())
    {
        return value.to_owned();
    }
    match default {
        Some(default) => expand(&default[1], names),
        None => reference[0].to_owned(),
    }
}
