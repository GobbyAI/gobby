//! Shell variable bindings a segment proves literal (`_normalization_bindings.py`).

use super::super::env::strip_shell_wrappers;
use super::super::shell::{is_env_assignment, looks_path_target};
use regex::Regex;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

const BASH_LOOP_BINDING_UNSTABLE_PARAMETERS: &[&str] = &[
    "RANDOM",
    "SRANDOM",
    "SECONDS",
    "LINENO",
    "BASHPID",
    "BASH_COMMAND",
    "BASH_SUBSHELL",
    "BASH_ARGV",
    "BASH_ARGC",
    "BASH_ARGV0",
    "BASH_SOURCE",
    "BASH_LINENO",
    "BASH_VERSINFO",
    "BASH_VERSION",
    "BASH_ALIASES",
    "BASH_CMDS",
    "BASH_EXECUTION_STRING",
    "BASH_REMATCH",
    "FUNCNAME",
    "HISTCMD",
    "EPOCHSECONDS",
    "EPOCHREALTIME",
    "PIPESTATUS",
    "DIRSTACK",
    "GROUPS",
    "UID",
    "EUID",
    "PPID",
    "SHELLOPTS",
    "BASHOPTS",
    "OPTIND",
    "OPTARG",
    "OPTERR",
    "REPLY",
    "COMP_WORDS",
    "COMP_CWORD",
    "COMP_LINE",
    "COMP_POINT",
    "COMP_KEY",
    "COMP_TYPE",
    "COMPREPLY",
    "IFS",
    "PATH",
    "HOME",
    "PWD",
    "OLDPWD",
    "SHLVL",
    "_",
];
const SET_OPTION_LETTERS: &str = "eEuxvT";
const SET_OPTION_NAMES: &[&str] = &[
    "errexit",
    "errtrace",
    "functrace",
    "nounset",
    "pipefail",
    "verbose",
    "xtrace",
];
const LOOP_BINDING_UNSAFE_COMMANDS: &[&str] = &[
    ".",
    "declare",
    "eval",
    "getopts",
    "mapfile",
    "read",
    "readarray",
    "source",
    "unset",
];

static SHELL_IDENTIFIER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A[A-Za-z_][\p{L}\p{N}_]*\z").expect("identifier pattern"));
/// `_BOUND_ASSIGNMENT_VALUE` after its optional surrounding double quotes are removed.
static BOUND_ASSIGNMENT_VALUE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\A\$(?:\{(?P<braced>[A-Za-z_][\p{L}\p{N}_]*)\}|(?P<bare>[A-Za-z_][\p{L}\p{N}_]*))(?P<suffix>[A-Za-z0-9_./:@%+,=-]*)\z",
    )
    .expect("bound assignment pattern")
});
static PLAIN_REFERENCE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"\A\$(?:\{(?P<braced>[A-Za-z_][\p{L}\p{N}_]*)\}|(?P<bare>[A-Za-z_][\p{L}\p{N}_]*))(?P<suffix>[^$`\\"]*)\z"#,
    )
    .expect("plain reference pattern")
});
static ASSIGNMENT_TAIL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A(?:\[[^\]]*\])?\+?=").expect("assignment tail pattern"));

fn command_name(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

/// Whether a binding fixed pattern accepts `subject`; `None` for another id.
#[cfg(feature = "test-support")]
pub(super) fn binding_fixed_regex(id: &str, subject: &str) -> Option<bool> {
    match id {
        "cwd_binding_identifier" => Some(SHELL_IDENTIFIER.is_match(subject)),
        // `(?P<q>"?)…(?P=q)`: the quotes surround the value or are absent.
        "cwd_bound_assignment" => {
            let unquoted = subject
                .strip_prefix('"')
                .and_then(|inner| inner.strip_suffix('"'))
                .unwrap_or(subject);
            Some(BOUND_ASSIGNMENT_VALUE.is_match(unquoted))
        }
        _ => None,
    }
}

/// Whether Bash gives `variable` ordinary scalar expansion semantics.
pub(crate) fn loop_binding_variable_is_stable(variable: &str) -> bool {
    SHELL_IDENTIFIER.is_match(variable)
        && !BASH_LOOP_BINDING_UNSTABLE_PARAMETERS.contains(&variable)
}

/// Prove a source word contains no active Bash expansion or glob syntax.
pub(crate) fn raw_shell_word_is_literal(raw_word: &str) -> bool {
    let mut in_single_quote = false;
    let mut in_double_quote = false;
    let mut escaped = false;
    for (index, ch) in raw_word.chars().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' && !in_single_quote {
            escaped = true;
            continue;
        }
        if ch == '\'' && !in_double_quote {
            in_single_quote = !in_single_quote;
            continue;
        }
        if ch == '"' && !in_single_quote {
            in_double_quote = !in_double_quote;
            continue;
        }
        if in_single_quote {
            continue;
        }
        if matches!(ch, '$' | '`') {
            return false;
        }
        if !in_double_quote
            && (matches!(ch, '*' | '?' | '[' | '{' | '}') || (index == 0 && ch == '~'))
        {
            return false;
        }
    }
    !escaped && !in_single_quote && !in_double_quote
}

/// Prove every word in a `for <var> in ...` header is a literal path.
pub(crate) fn loop_header_words_are_literal(words: &[String], raw_words: &[String]) -> bool {
    if words.is_empty() || raw_words.is_empty() || words.len() != raw_words.len() {
        return words.is_empty() && raw_words.is_empty();
    }
    let Some(for_index) = words.iter().position(|word| word == "for") else {
        return false;
    };
    if words.len() <= for_index + 3 || words[for_index + 2] != "in" {
        return false;
    }
    words[for_index + 3..]
        .iter()
        .zip(&raw_words[for_index + 3..])
        .all(|(value, raw)| looks_path_target(value) && raw_shell_word_is_literal(raw))
}

/// Variables whose command-local attributes make loop binding unsafe.
pub(crate) fn shell_loop_binding_disqualifications(words: &[String]) -> BTreeSet<String> {
    let mut disqualified = BTreeSet::new();
    let leading_env = words.first().is_some_and(|word| word == "env");
    let mut cursor = usize::from(leading_env);
    while let Some(word) = words.get(cursor).filter(|word| is_env_assignment(word)) {
        disqualified.insert(word.split('=').next().unwrap_or(word).to_owned());
        cursor += 1;
    }
    let parts = strip_shell_wrappers(words);
    let Some(first) = parts.first() else {
        // A bare assignment rebinds the shell variable itself, which the binding pass
        // replaces or drops; only command-scoped prefixes disqualify.
        return if leading_env {
            disqualified
        } else {
            BTreeSet::new()
        };
    };
    let command = command_name(first);
    // Exporting never changes how a value expands, like `declare -x` below.
    let mut declares_attributes = command == "readonly";
    if matches!(command, "declare" | "local" | "typeset") {
        let letters: String = parts[1..]
            .iter()
            .filter_map(|part| part.strip_prefix('-'))
            .collect();
        declares_attributes = letters.contains(['i', 'n', 'r']);
    }
    if declares_attributes {
        for part in &parts[1..] {
            if part.starts_with(['-', '+']) {
                continue;
            }
            let name = part.split('=').next().unwrap_or(part);
            let name = name.split('[').next().unwrap_or(name);
            if SHELL_IDENTIFIER.is_match(name) {
                disqualified.insert(name.to_owned());
            }
        }
    }
    disqualified
}

/// Whether a segment is only `set` toggling expansion-neutral shell options.
pub(crate) fn shell_option_setup(words: &[String], raw_words: &[String]) -> bool {
    if words.first().is_none_or(|word| word != "set") || words.len() < 2 || words != raw_words {
        return false;
    }
    let mut expect_name = false;
    for word in &words[1..] {
        if expect_name {
            if !SET_OPTION_NAMES.contains(&word.as_str()) {
                return false;
            }
            expect_name = false;
            continue;
        }
        if word.chars().count() < 2 || !word.starts_with(['-', '+']) {
            return false;
        }
        let letters = &word[1..];
        expect_name = word.ends_with('o');
        let letters = if expect_name {
            &letters[..letters.len() - 1]
        } else {
            letters
        };
        if !letters
            .chars()
            .all(|letter| SET_OPTION_LETTERS.contains(letter))
        {
            return false;
        }
    }
    !expect_name
}

/// Each name a bare-assignment segment assigns, in first-assignment order, with its
/// literal value or `None`. `None` overall means the segment is not all bare assignments.
pub(crate) fn literal_assignment_values(
    words: &[String],
    raw_words: &[String],
    bound: Option<&BTreeMap<String, String>>,
) -> Option<Vec<(String, Option<String>)>> {
    if shell_option_setup(words, raw_words) {
        return Some(Vec::new());
    }
    let (words, raw_words) = if words.first().is_some_and(|word| word == "export")
        && raw_words.first().is_some_and(|word| word == "export")
    {
        (&words[1..], &raw_words[1..])
    } else {
        (words, raw_words)
    };
    if words.is_empty() || words.len() != raw_words.len() {
        return None;
    }
    let mut known = bound.cloned().unwrap_or_default();
    let mut values: Vec<(String, Option<String>)> = Vec::new();
    for (word, raw) in words.iter().zip(raw_words) {
        let (name, value) = word.split_once('=').unwrap_or((word, ""));
        if !is_env_assignment(word) || !raw.starts_with(&format!("{name}=")) {
            return None;
        }
        let raw_value = &raw[name.len() + 1..];
        let resolved = if !raw_value.contains('~') && raw_shell_word_is_literal(raw_value) {
            Some(value.to_owned())
        } else {
            let unquoted = raw_value
                .strip_prefix('"')
                .and_then(|inner| inner.strip_suffix('"'))
                .unwrap_or(raw_value);
            BOUND_ASSIGNMENT_VALUE.captures(unquoted).and_then(|found| {
                let variable = found
                    .name("braced")
                    .or_else(|| found.name("bare"))
                    .map_or("", |name| name.as_str());
                known
                    .get(variable)
                    .map(|base| format!("{base}{}", &found["suffix"]))
            })
        };
        match values.iter_mut().find(|(known_name, _)| known_name == name) {
            Some(entry) => entry.1 = resolved.clone(),
            None => values.push((name.to_owned(), resolved.clone())),
        }
        match resolved {
            Some(resolved) if loop_binding_variable_is_stable(name) => {
                known.insert(name.to_owned(), resolved);
            }
            _ => {
                known.remove(name);
            }
        }
    }
    Some(values)
}

/// Absolute literal bindings of a bare-assignment segment, else `None`.
pub(crate) fn literal_assignment_bindings(
    words: &[String],
    raw_words: &[String],
    bound: Option<&BTreeMap<String, String>>,
) -> Option<Vec<(String, String)>> {
    Some(
        literal_assignment_values(words, raw_words, bound)?
            .into_iter()
            .filter_map(|(name, value)| {
                value
                    .filter(|value| value.starts_with('/'))
                    .map(|value| (name, value))
            })
            .collect(),
    )
}

/// `(variable, literal suffix)` for one exact double-quoted expansion.
pub(crate) fn plain_loop_binding_reference(
    path: &str,
    words: &[String],
    raw_words: &[String],
) -> Option<(String, String)> {
    let found = PLAIN_REFERENCE.captures(path)?;
    // Python's `zip(strict=True)` raises on a length mismatch; refuse the same input.
    if raw_words.is_empty() || words.len() != raw_words.len() {
        return None;
    }
    let variable = found
        .name("braced")
        .or_else(|| found.name("bare"))
        .map_or("", |name| name.as_str());
    let suffix = &found["suffix"];
    let raw_matches: Vec<&String> = words
        .iter()
        .zip(raw_words)
        .filter(|(word, _)| *word == path)
        .map(|(_, raw)| raw)
        .collect();
    let allowed = [
        format!("\"${variable}{suffix}\""),
        format!("\"${{{variable}}}{suffix}\""),
    ];
    (!raw_matches.is_empty() && raw_matches.iter().all(|raw| allowed.contains(raw)))
        .then(|| (variable.to_owned(), suffix.to_owned()))
}

/// Python's `(?<![A-Za-z0-9_])VAR(?:\[[^]]*\])?\+?=` searched anywhere in `word`.
///
/// `re.search` tries every start, so overlapping occurrences of `VAR` all count.
fn assigns_variable(word: &str, variable: &str) -> bool {
    let starts = word
        .char_indices()
        .map(|(start, _)| start)
        .chain([word.len()]);
    starts
        .filter(|&start| word[start..].starts_with(variable))
        .any(|start| {
            !word[..start]
                .chars()
                .next_back()
                .is_some_and(|before| before.is_ascii_alphanumeric() || before == '_')
                && ASSIGNMENT_TAIL.is_match(&word[start + variable.len()..])
        })
}

/// Prove that one simple shell segment cannot rebind `variable`.
pub(crate) fn shell_segment_preserves_loop_binding(
    words: &[String],
    variable: &str,
    command_is_known: bool,
) -> bool {
    if words
        .iter()
        .any(|word| word.contains("$(") || word.contains('`') || assigns_variable(word, variable))
    {
        return false;
    }
    let parts = strip_shell_wrappers(words);
    let Some(first) = parts.first() else {
        return true;
    };
    let command = command_name(first);
    if LOOP_BINDING_UNSAFE_COMMANDS.contains(&command) {
        return false;
    }
    if command == "printf" && parts[1..].iter().any(|part| part == "-v") {
        return false;
    }
    command_is_known
}

/// Literal scalar assignments that open a command and reach only its first command.
///
/// Every leading assignment must be literal; a substitution, marker or pipeline ends the
/// proof, and the bindings go to the first non-assignment segment and are then dropped.
#[derive(Debug, Clone)]
pub(crate) struct LeadingLiteralBindings {
    values: BTreeMap<String, String>,
    leading: bool,
}

impl Default for LeadingLiteralBindings {
    fn default() -> Self {
        Self {
            values: BTreeMap::new(),
            leading: true,
        }
    }
}

impl LeadingLiteralBindings {
    /// Record an assignment-only segment, or return the bindings this segment may use.
    pub(crate) fn segment(
        &mut self,
        words: &[String],
        raw_words: &[String],
        before: Option<&str>,
        after: Option<&str>,
    ) -> BTreeMap<String, String> {
        let sequential = matches!(before, None | Some("&&" | ";" | "\n"));
        let assigned = if self.leading && sequential && !matches!(after, Some("|" | "&")) {
            literal_assignment_values(words, raw_words, None)
        } else {
            None
        };
        if let Some(assigned) = assigned
            && assigned.iter().all(|(_, value)| {
                value
                    .as_ref()
                    .is_some_and(|value| !value.contains("__gobby_"))
            })
        {
            for (name, value) in assigned {
                match value {
                    Some(value) if loop_binding_variable_is_stable(&name) => {
                        self.values.insert(name, value);
                    }
                    _ => {
                        self.values.remove(&name);
                    }
                }
            }
            return BTreeMap::new();
        }
        self.leading = false;
        let values = std::mem::take(&mut self.values);
        if sequential { values } else { BTreeMap::new() }
    }
}
