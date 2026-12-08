//! Read targets a Bash or file tool touches (`workspace_read_targets.py:376-683`), judged by
//! the agent workspace read-scope rule. Shell words are extracted and expanded without
//! enumerating the filesystem, and a relative operand is anchored to every place the shell
//! may be in when it runs.

mod mask;
mod shell_words;

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

use self::mask::{mask_data_operands, mask_scanned};
use self::shell_words::{
    basename, data_consumer, lenient_tokens, literal_path_words, path_words, py_split,
    split_heredoc_bodies, wrapped_commands,
};
pub(crate) use self::shell_words::{shlex_quote, shlex_split};
use super::paths::{Fault, PathHost, field, tool_base};
use super::read_path_patterns::{
    HostEnvironment, brace_read_words, extglob_read_word, has_extglob, is_read_pattern,
    lexical_read_target, py_join_parts, py_parts, resolve_read_target, shell_dot_read_words,
};
use crate::condition::HelperError;
use crate::condition::value::{Value, truthy};
use crate::normalize::ShellParseError;
use crate::normalize::paths::{join, normpath};
use crate::normalize::pyre::{py_str_isdigit, py_strip};
use crate::seams::{CheckoutReads, NodeCheckoutBackend};

/// A resolved read target and the index of its first pattern component, if any.
pub type ReadTarget = (PathBuf, Option<usize>);

/// `_UNKNOWN_CWD`: a word read from a place no literal `cd` names.
const UNKNOWN_CWD: &str = "\0unknown-cwd";

/// `_SHELL_SEPARATORS`.
const SHELL_SEPARATORS: [&str; 9] = ["&&", "||", ";", "|", "|&", "&", "(", ")", "\n"];

/// `_COMMAND_STARTS` beyond the separators.
const COMMAND_STARTS: [&str; 16] = [
    "{",
    "!",
    "then",
    "do",
    "else",
    "elif",
    "if",
    "while",
    "until",
    "time",
    "command",
    "builtin",
    "exec",
    "noglob",
    "nocorrect",
    "-",
];

/// `_CD_COMMANDS`.
const CD_COMMANDS: [&str; 4] = ["cd", "chdir", "pushd", "popd"];

/// `_EVALUATORS`.
const EVALUATORS: [&str; 6] = ["eval", "source", ".", "exec", "alias", "trap"];

/// `_BODY_CONSUMERS`: the shell wrappers, `eval`, `source` and `.`.
const BODY_CONSUMERS: [&str; 8] = ["sh", "bash", "zsh", "dash", "ksh", "eval", "source", "."];

/// Nested shell bodies judged in one call. Python recurses without a bound; past either
/// limit the port reads from an unknown place, which the callers judge a violation
/// (coordinator ruling 68363f40).
const SHELL_BODY_LIMIT: usize = 4096;
const SHELL_DEPTH_LIMIT: usize = 64;

/// `_ASSIGNMENT`, matched at the start.
static ASSIGNMENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\A[A-Za-z_][A-Za-z0-9_]*(?:\[[^\]]*\])?\+?=").expect("assignment compiles")
});

/// `_DYNAMIC_NAME`.
static DYNAMIC_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"[$`\\'"\[\]*?{}]"#).expect("dynamic name compiles"));

/// `_AUTOCD_FLAG`, matched whole.
static AUTOCD_FLAG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A[-+][A-Za-z]*J[A-Za-z]*\z").expect("autocd flag compiles"));

fn separator(token: &str) -> bool {
    SHELL_SEPARATORS.contains(&token)
}

fn command_start(token: &str) -> bool {
    separator(token) || COMMAND_STARTS.contains(&token)
}

/// A place the shell may be in: its directory and whether a `cd` moved it there.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Place {
    directory: Option<PathBuf>,
    moved: bool,
}

/// `frozenset[_Place]`, kept in insertion order so words come out deterministically; `None`
/// is a place no literal `cd` names.
#[derive(Clone, Debug, Default)]
struct Places(Vec<Option<Place>>);

impl Places {
    fn insert(&mut self, place: Option<Place>) {
        if !self.0.contains(&place) {
            self.0.push(place);
        }
    }

    fn union(&self, other: &Self) -> Self {
        let mut joined = self.clone();
        for place in &other.0 {
            joined.insert(place.clone());
        }
        joined
    }
}

/// `_anchored`: relative words joined to a place a `cd` moved the shell to.
fn anchored(words: Vec<String>, place: &Place) -> Vec<String> {
    let Some(directory) = place.directory.as_deref().filter(|_| place.moved) else {
        return words;
    };
    let directory = directory.to_string_lossy();
    words
        .into_iter()
        .map(|word| {
            if word.starts_with(['/', '~']) {
                word
            } else {
                join(&directory, &word)
            }
        })
        .collect()
}

/// `_redirect_at`: whether `tokens[index]` starts a redirection such as `>x` or `2>x`.
fn redirect_at(tokens: &[String], index: usize) -> bool {
    let token = &tokens[index];
    let following = tokens.get(index + 1).map_or("", String::as_str);
    token.starts_with(['<', '>']) || (py_str_isdigit(token) && following.starts_with(['<', '>']))
}

/// `_literal_places_words`: literal path words anchored to every place.
fn literal_places_words(found: &[String], places: &Places) -> Vec<String> {
    let mut words = Vec::new();
    for place in &places.0 {
        match place {
            None => {
                if found.iter().any(|word| !word.starts_with(['/', '~'])) {
                    words.push(UNKNOWN_CWD.to_owned());
                }
                words.extend(
                    found
                        .iter()
                        .filter(|word| word.starts_with(['/', '~']))
                        .cloned(),
                );
            }
            Some(place) => words.extend(anchored(found.to_vec(), place)),
        }
    }
    words
}

/// One shell judgment: the checkout reads, the hub environment and the nesting budget.
struct Shell<'w, 'c, B: NodeCheckoutBackend> {
    reads: &'w mut CheckoutReads<'c, B>,
    environment: &'w HostEnvironment,
    bodies: usize,
    depth: usize,
    scan_failure: Option<ShellParseError>,
}

impl<B: NodeCheckoutBackend> Shell<'_, '_, B> {
    /// `_enterable` (coordinator ruling 83ad508f): a place `cd` certainly enters. A node's
    /// directory cannot be probed, so it counts as `unknown`: not enterable where entering
    /// would narrow the places, enterable where it would widen them.
    fn enterable(&self, place: &Option<Place>, unknown: bool) -> bool {
        match place {
            Some(Place {
                directory: Some(directory),
                ..
            }) => self.reads.enterable(directory).unwrap_or(unknown),
            _ => false,
        }
    }

    /// `_logical_cd_target`: where `cd arg` lands on the logical path, `..` folded lexically.
    fn logical_cd_target(&self, arg: &str, directory: Option<&Path>) -> Option<PathBuf> {
        let mut parts = py_parts(arg);
        if parts.first().is_some_and(|first| first.starts_with('~')) {
            // `Path.expanduser` raises `RuntimeError` for a home it cannot find.
            let home = self.environment.expanduser(&parts[0]);
            if home.starts_with('~') {
                return None;
            }
            parts = py_parts(&home)
                .into_iter()
                .chain(parts.into_iter().skip(1))
                .collect();
        }
        if parts.first().is_none_or(|first| !first.starts_with('/')) {
            let directory = py_parts(&directory?.to_string_lossy());
            parts = directory.into_iter().chain(parts).collect();
        }
        Some(PathBuf::from(normpath(&py_join_parts(&parts))))
    }

    /// `_place_words`: the words one token reads from each place.
    fn place_words(&self, token: &str, places: &Places) -> Vec<String> {
        let mut words = Vec::new();
        for place in &places.0 {
            let Some(place) = place else {
                if !token.starts_with(['/', '~', '-']) {
                    words.push(UNKNOWN_CWD.to_owned());
                }
                continue;
            };
            let found = if place.moved {
                py_split(&self.environment.expandvars(token))
                    .map(str::to_owned)
                    .collect()
            } else {
                path_words(self.environment, &[token])
            };
            words.extend(anchored(found, place));
        }
        words
    }

    /// `_cd_places`: the places the shell may be in after `cd arg` from any of `places`.
    fn cd_places(&mut self, arg: &str, places: &Places, certain: bool) -> Result<Places, Fault> {
        let literal = !arg.starts_with(['-', '+']) && !arg.contains('$') && !is_read_pattern(arg);
        let mut landed = Places::default();
        for place in &places.0 {
            if !literal || (place.is_none() && !arg.starts_with(['/', '~'])) {
                landed.insert(None);
                continue;
            }
            let directory = place.as_ref().and_then(|place| place.directory.as_deref());
            let logical = self.logical_cd_target(arg, directory);
            let physical = self.reads.resolve_tool_path(arg, directory)?;
            for target in [logical, physical] {
                landed.insert(target.map(|directory| Place {
                    directory: Some(directory),
                    moved: true,
                }));
            }
        }
        if certain && landed.0.iter().all(|place| self.enterable(place, false)) {
            return Ok(landed);
        }
        Ok(places.union(&landed))
    }

    /// `_cd_anchored_words`: read words anchored to every place the shell may be in when
    /// each operand runs, and the places after the last token.
    fn cd_anchored_words(
        &mut self,
        tokens: &[String],
        mut places: Places,
    ) -> Result<(Vec<String>, Places), Fault> {
        let mut saved: Vec<(&str, Places)> = Vec::new();
        let mut skip = None;
        let mut words = Vec::new();
        let cdpath = tokens.iter().any(|token| token.contains("CDPATH"));
        let case_seen = tokens.iter().any(|token| token == "case");
        let autocd = tokens
            .iter()
            .any(|token| token.to_lowercase().replace('_', "").contains("autocd"))
            || (tokens
                .iter()
                .any(|token| token == "set" || token == "setopt")
                && tokens.iter().any(|token| AUTOCD_FLAG.is_match(token)));
        let mut command_word = 0;
        for (index, token) in tokens.iter().enumerate() {
            if skip == Some(index) {
                continue;
            }
            let token = token.as_str();
            let previous = if index > 0 {
                tokens[index - 1].as_str()
            } else {
                ""
            };
            if matches!(token, "(" | "{") {
                saved.push((token, places.clone()));
            } else if matches!(token, ")" | "}") {
                let (opener, before) = saved.pop().unwrap_or(("", places.clone()));
                let restore = opener == "(" && token == ")" && !case_seen;
                places = if restore {
                    before
                } else {
                    before.union(&places)
                };
            } else if CD_COMMANDS.contains(&token.trim_start_matches('`')) {
                let name = token.trim_start_matches('`');
                let consumed = tokens.get(index + 1).is_some_and(|next| !separator(next));
                let raw = if consumed {
                    tokens[index + 1].as_str()
                } else {
                    "~"
                };
                skip = consumed.then_some(index + 1);
                words.extend(self.place_words(raw, &places));
                let after = if consumed { index + 2 } else { index + 1 };
                // zsh `cd old new` swaps `old` for `new` in the current directory.
                let swapped = tokens.get(after).is_some_and(|next| !separator(next))
                    && !redirect_at(tokens, after);
                let target = if name == "popd" || cdpath || !consumed || swapped {
                    "-"
                } else {
                    raw
                };
                // Only a leading `cd` whose segment ends at `&&`, `;` or a newline may narrow,
                // and only when no `&` follows anywhere after it.
                let ends_segment = tokens
                    .get(after)
                    .is_none_or(|next| matches!(next.as_str(), "&&" | ";" | "\n"));
                let certain = name == "cd"
                    && index == 0
                    && consumed
                    && ends_segment
                    && !tokens[after..].iter().any(|next| next == "&");
                places = self.cd_places(target, &places, certain)?;
            } else if !separator(token) {
                words.extend(self.place_words(token, &places));
                let at_start = index == 0 || index == command_word || command_start(previous);
                if at_start && ASSIGNMENT.is_match(token) {
                    // A `NAME=value` prefix keeps the next word in command position.
                    command_word = index + 1;
                } else if at_start
                    && (EVALUATORS.contains(&token)
                        || (!matches!(token, "[" | "[[") && DYNAMIC_NAME.is_match(token))
                        || autocd)
                {
                    // An evaluator body or a dynamic command name may move the shell.
                    places.insert(None);
                } else if at_start {
                    // zsh AUTO_CD enters a directory named as a command, like `cd` would.
                    let entered = self.cd_places(token, &places, false)?;
                    let widens = entered
                        .0
                        .iter()
                        .filter(|place| !places.0.contains(place))
                        .any(|place| self.enterable(place, true));
                    if widens {
                        places = entered;
                    }
                }
            }
        }
        Ok((words, places))
    }

    /// `_command_places_words`: a nested shell body judged from every place.
    fn command_places_words(
        &mut self,
        command: &str,
        places: &Places,
    ) -> Result<Vec<String>, Fault> {
        let mut words = Vec::new();
        for place in &places.0 {
            match place {
                None => words.push(UNKNOWN_CWD.to_owned()),
                Some(place) => {
                    words.extend(self.shell_path_words(
                        command,
                        place.directory.as_deref(),
                        place.moved,
                    )?);
                }
            }
        }
        Ok(words)
    }

    /// `_shell_path_words`, within the nesting budget.
    fn shell_path_words(
        &mut self,
        command: &str,
        base: Option<&Path>,
        moved: bool,
    ) -> Result<Vec<String>, Fault> {
        self.bodies += 1;
        if self.bodies > SHELL_BODY_LIMIT || self.depth >= SHELL_DEPTH_LIMIT {
            return Ok(vec![UNKNOWN_CWD.to_owned()]);
        }
        self.depth += 1;
        let words = self.shell_body_words(command, base, moved);
        self.depth -= 1;
        words
    }

    /// The body of `_shell_path_words`: a literal heredoc body is shell code when a shell or
    /// `eval` may read it; otherwise a data consumer's body is skipped and any other body is
    /// judged by the paths it names. Wrappers and `eval` recurse.
    fn shell_body_words(
        &mut self,
        command: &str,
        base: Option<&Path>,
        moved: bool,
    ) -> Result<Vec<String>, Fault> {
        let split = split_heredoc_bodies(command);
        let stripped = py_strip(&split.text);
        let masked = match self.scan_failure.take() {
            Some(failure) => mask_scanned(stripped, Err(failure)),
            None => mask_data_operands(stripped),
        };
        let Some(text) = masked else {
            return Ok(vec![UNKNOWN_CWD.to_owned()]);
        };
        let tokens = lenient_tokens(&text);
        // `.` sources a file only as a command word; as an operand it is the current directory.
        let shell_reads = tokens.iter().enumerate().any(|(index, token)| {
            let expanded = self.environment.expandvars(token);
            let name = basename(&expanded);
            BODY_CONSUMERS.contains(&name)
                && (name != "." || index == 0 || command_start(&tokens[index - 1]))
        });
        let start = Places(vec![Some(Place {
            directory: base.map(Path::to_path_buf),
            moved,
        })]);
        let (mut words, places) = self.cd_anchored_words(&tokens, start.clone())?;
        // The operator-aware lexer splits extglob parentheses and alternatives; a whole-word
        // view keeps their literal path prefix.
        let whole_words = shlex_split(&text).unwrap_or_default();
        let (whole, _) = self.cd_anchored_words(&whole_words, start)?;
        words.extend(whole.into_iter().filter(|word| has_extglob(word)));
        for (body, segment) in &split.bodies {
            if shell_reads {
                words.extend(self.command_places_words(body, &places)?);
            } else if !data_consumer(self.environment, &lenient_tokens(py_strip(segment))) {
                words.extend(literal_places_words(&literal_path_words(body), &places));
            }
        }
        for wrapped in wrapped_commands(self.environment, &tokens) {
            words.extend(self.command_places_words(&wrapped, &places)?);
        }
        Ok(words)
    }
}

/// A nonempty string field.
fn text_value(value: Option<&Value>) -> Option<&str> {
    match value {
        Some(Value::Str(text)) if !text.is_empty() => Some(text),
        _ => None,
    }
}

/// `tool_read_targets`: the resolved paths a tool reads, from its path-like Bash words or the
/// path fields of a file tool. `None` when a word reads from an unknown place or expands
/// past a bound, which the caller judges as a violation. `preserve_lexical` adds each
/// target's lexical form beside its resolved one.
pub fn tool_read_targets<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    host: &PathHost,
    event_data: &Value,
    tool_input: &Value,
    preserve_lexical: bool,
) -> Result<Option<Vec<ReadTarget>>, HelperError> {
    tool_read_targets_seeded(
        reads,
        host,
        event_data,
        tool_input,
        preserve_lexical,
        ReadSeed::default(),
    )
}

/// The starting state of a Bash command's walk. Production starts empty; a test seeds the
/// budget counters or the first scan's failure to pin the bound and scan dispositions
/// without building inputs that reach them.
#[doc(hidden)]
#[derive(Debug, Default)]
pub struct ReadSeed {
    /// Bodies already judged before the command.
    pub bodies: usize,
    /// Nesting depth the command is judged at.
    pub depth: usize,
    /// The failure the command's first scan reports in place of scanning.
    pub scan_failure: Option<ShellParseError>,
}

/// `tool_read_targets` from a seeded walk.
#[doc(hidden)]
pub fn tool_read_targets_seeded<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    host: &PathHost,
    event_data: &Value,
    tool_input: &Value,
    preserve_lexical: bool,
    seed: ReadSeed,
) -> Result<Option<Vec<ReadTarget>>, HelperError> {
    if !matches!(tool_input, Value::Dict(_)) {
        return Ok(Some(Vec::new()));
    }
    if !matches!(event_data, Value::Dict(_)) && truthy(event_data) {
        // `(event_data or {}).get` raises on a mapping-less value.
        return Err(HelperError::Exception);
    }
    let environment = &host.environment;
    let base =
        tool_base(reads, event_data).map_err(|error| HelperError::from(Fault::from(error)))?;
    let tool_name = text_value(field(event_data, "tool_name"));
    let bash = tool_name == Some("Bash");
    let mut raws: Vec<String> = Vec::new();
    if bash {
        if let Some(Value::Str(command)) = field(tool_input, "command") {
            let mut shell = Shell {
                reads: &mut *reads,
                environment,
                bodies: seed.bodies,
                depth: seed.depth,
                scan_failure: seed.scan_failure,
            };
            raws = shell.shell_path_words(command, base.as_deref(), false)?;
        }
        if raws.iter().any(|raw| raw == UNKNOWN_CWD) {
            return Ok(None);
        }
    } else {
        raws.extend(text_value(field(tool_input, "file_path")).map(str::to_owned));
        raws.extend(text_value(field(tool_input, "path")).map(str::to_owned));
        for source in [event_data, tool_input] {
            for name in ["file_paths", "canonical_file_paths"] {
                if let Some(Value::List(values)) = field(source, name) {
                    raws.extend(
                        values
                            .iter()
                            .filter_map(|value| text_value(Some(value)))
                            .map(str::to_owned),
                    );
                }
            }
        }
    }
    let mut inputs: Vec<(String, Option<PathBuf>, bool)> = raws
        .into_iter()
        .map(|raw| (raw, base.clone(), bash))
        .collect();
    if tool_name == Some("Glob") {
        let path = match field(tool_input, "path") {
            Some(Value::Str(path)) => reads
                .resolve_tool_path(path, base.as_deref())
                .map_err(Fault::from)?,
            _ => None,
        };
        if let Some(pattern) = text_value(field(tool_input, "pattern")) {
            inputs.push((pattern.to_owned(), path.or_else(|| base.clone()), true));
        }
    }
    let mut paths: Vec<ReadTarget> = Vec::new();
    for (raw, directory, expand) in inputs {
        let directory = directory.as_deref();
        // A quoted or structured path can hold literal glob or brace characters, so the
        // literal filename is checked before any expansion.
        if let Some(literal) = reads
            .resolve_tool_path(&raw, directory)
            .map_err(Fault::from)?
        {
            paths.push((literal, None));
        }
        if preserve_lexical {
            paths.extend(lexical_read_target(environment, &raw, directory, false));
        }
        if !expand {
            continue;
        }
        let Some(words) = brace_read_words(&environment.expand(&raw)) else {
            return Ok(None);
        };
        for word in words {
            let Some(pattern) = extglob_read_word(&word) else {
                return Ok(None);
            };
            let patterns = if bash {
                shell_dot_read_words(&word, &pattern)?
            } else {
                Some(vec![pattern])
            };
            let Some(patterns) = patterns else {
                return Ok(None);
            };
            for item in patterns {
                let target = resolve_read_target(reads, environment, &item, directory)
                    .map_err(Fault::from)?;
                paths.extend(target);
                if preserve_lexical {
                    paths.extend(lexical_read_target(environment, &item, directory, true));
                }
            }
        }
    }
    let mut unique: Vec<ReadTarget> = Vec::with_capacity(paths.len());
    for path in paths {
        if !unique.contains(&path) {
            unique.push(path);
        }
    }
    Ok(Some(unique))
}

#[cfg(test)]
#[path = "read_targets/tests.rs"]
mod tests;
