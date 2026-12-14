//! `credential_file_access` (`credential_file_policy.py`): whether a tool's operands name a
//! local credential file. Nothing is opened or executed: operands are classified lexically,
//! and an inline interpreter body is parsed and folded, never run.
//!
//! Where Python skips a body it cannot parse or fold, this port answers protected and names
//! the cause. Only a syntax error keeps Python's quoted-literal fallback.

use std::sync::{Arc, LazyLock};

use regex::{Captures, Regex};

use super::paths::{PathHost, casefold, field};
use super::posix_glob::segment_match;
use super::read_path_patterns::{HostEnvironment, py_join_parts, py_parts};
use super::read_targets::{shlex_quote, shlex_split, tool_read_targets};
use crate::condition::HelperError;
use crate::condition::value::{Dict, Value, truthy};
use crate::normalize::paths::join;
use crate::normalize::pyre::py_word_char;
use crate::normalize::python_source::{PythonSourceError, parse_module};
use crate::seams::{CheckoutReads, NodeCheckoutBackend};

#[path = "credential_file/fold.rs"]
pub(super) mod fold;

#[cfg(test)]
#[path = "credential_file/tests.rs"]
mod tests;

/// `_FILE_TOOLS`: the tools whose operands are classified.
const FILE_TOOLS: [&str; 7] = ["Read", "Grep", "Glob", "Bash", "Edit", "Write", "MultiEdit"];
/// `_TOP_LEVEL`: credential names protected directly below a root.
const TOP_LEVEL: [&str; 2] = ["bootstrap.yaml", "local_cli_token"];
/// `_ANY_DEPTH`: credential names protected at any depth below a root.
const ANY_DEPTH: [&str; 2] = [".secret_kek", ".secret_salt"];

/// The most literal targets one delivery resolves, across every inline body and the
/// quoted-literal fallback; the next one answers protected with cause `resource`. Recorded
/// commands resolve at most 1 and the largest corpus string 26.
const LITERAL_RESOLUTION_BUDGET: usize = 64;

/// `_BARE_CREDENTIAL`, applied to a whole run of `[\w./-]` characters: its lookarounds make a
/// match exactly such a run.
static BARE_CREDENTIAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\A(?:bootstrap\.yaml|local_cli_token|\.secret_kek|\.secret_salt)\z")
        .expect("bare credential pattern compiles")
});
/// `_TREE_READER`, applied to a whole run of `[\w-]` characters, as its lookarounds require.
static TREE_READER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)\A(?:[efr]?grep|rg|ripgrep|ag|find|cp|tar|rsync|ditto|zip|scp|pax|cpio|",
        r"7z|7za|rar|walk|rglob|glob|iterdir)\z",
    ))
    .expect("tree reader pattern compiles")
});
/// `_ANSI_STRING`: a `$'...'` word.
static ANSI_STRING: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\$'((?:\\.|[^'\\])*)'").expect("ANSI string pattern compiles"));
/// `_ANSI_ESCAPE`: one escape inside a `$'...'` word.
static ANSI_ESCAPE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\\(x[0-9a-fA-F]{1,2}|u[0-9a-fA-F]{4}|U[0-9a-fA-F]{8}|[0-7]{1,3}|.)")
        .expect("ANSI escape pattern compiles")
});
/// A Perl-style `$ENV{HOME}` or `$ENV{GOBBY_HOME}`, rewritten to its shell spelling.
static PERL_HOME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\$ENV\{(HOME|GOBBY_HOME)\}").expect("Perl home pattern compiles")
});
/// `\{([\w.-]+)\}`: a brace pair around one word, unwrapped.
static BRACED_WORD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\{([\p{L}\p{N}_.-]+)\}").expect("braced word pattern compiles"));
/// `_PATH_ASSIGNMENT` without its word boundary and lookahead, which are checked by hand.
static ASSIGNMENT_NAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[A-Za-z_][\p{L}\p{N}_]*=").expect("assignment name pattern compiles")
});
/// An interpreter's inline-source flag, such as `-c`, `-e` or `-Ie`.
static INLINE_FLAG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A-[A-Za-z]*[ce]\z").expect("inline flag pattern compiles"));
/// The quoted literals of a body that is not Python.
static QUOTED_LITERAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"'([^'\\]*(?:\\.[^'\\]*)*)'|"([^"\\]*(?:\\.[^"\\]*)*)""#)
        .expect("quoted literal pattern compiles")
});

/// Why an operand answered protected without being classified. Each names a fixed cause and
/// carries no operand text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CredentialCause {
    /// An inline body holds a NUL.
    Nul,
    /// The parser ran out of a recoverable resource.
    Resource,
    /// The parser broke its contract.
    Opaque,
    /// The body passed the parser's structural limit.
    Depth,
    /// The body uses syntax Python 3.14 does not accept.
    Unsupported,
    /// A `$'...'` escape names no character, such as a lone surrogate.
    Decode,
    /// The body is a value Python refuses to parse.
    Value,
    /// A folded value or a body's folded total passed its limit.
    Fold,
    /// The host named no credential root.
    Roots,
}

impl CredentialCause {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Nul => "nul",
            Self::Resource => "resource",
            Self::Opaque => "opaque",
            Self::Depth => "depth",
            Self::Unsupported => "unsupported",
            Self::Decode => "decode",
            Self::Value => "value",
            Self::Fold => "fold",
            Self::Roots => "roots",
        }
    }
}

/// The classification of one tool call. A protected verdict reached by classifying an operand
/// has no cause.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CredentialVerdict {
    pub protected: bool,
    pub cause: Option<CredentialCause>,
}

impl CredentialVerdict {
    const OPEN: Self = Self {
        protected: false,
        cause: None,
    };

    fn protected(cause: Option<CredentialCause>) -> Self {
        Self {
            protected: true,
            cause,
        }
    }
}

/// Why an inline body yielded no folded literals.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceRefusal {
    /// The body is not Python; its quoted literals are read instead.
    Syntax,
    /// The body answers protected.
    Protected(CredentialCause),
}

/// Parses and folds one inline body: `fold_inline_source` in production.
pub type InlineFold<'p> = &'p dyn Fn(&str, &HostEnvironment) -> Result<Vec<String>, SourceRefusal>;

/// The `ast.parse` and `ast.walk` fold of `_interpreter_paths` for one body.
pub fn fold_inline_source(
    source: &str,
    environment: &HostEnvironment,
) -> Result<Vec<String>, SourceRefusal> {
    let module = parse_module(source).map_err(|error| {
        let cause = match error {
            PythonSourceError::Syntax { .. } => return SourceRefusal::Syntax,
            PythonSourceError::UnsupportedSyntax { .. } => CredentialCause::Unsupported,
            PythonSourceError::OpaqueParserFailure => CredentialCause::Opaque,
            PythonSourceError::Depth { .. } => CredentialCause::Depth,
            PythonSourceError::Resource => CredentialCause::Resource,
        };
        SourceRefusal::Protected(cause)
    })?;
    let mut budget = fold::Budget::new(environment);
    fold::literal_paths(&module, &mut budget)
        .map_err(|fold::FoldLimitExceeded| SourceRefusal::Protected(CredentialCause::Fold))
}

/// `_interpreter_paths`: the statically named paths of each inline interpreter body. A
/// command that does not lex names none.
pub fn interpreter_paths(
    command: &str,
    inline: InlineFold<'_>,
    environment: &HostEnvironment,
) -> Result<Vec<String>, CredentialCause> {
    let Ok(tokens) = shlex_split(command) else {
        return Ok(Vec::new());
    };
    let mut paths = Vec::new();
    for pair in tokens.windows(2) {
        if !INLINE_FLAG.is_match(&pair[0]) {
            continue;
        }
        let body = PERL_HOME.replace_all(&pair[1], "$$${1}");
        if body.contains('\0') {
            return Err(CredentialCause::Nul);
        }
        match inline(&body, environment) {
            Ok(values) => paths.extend(values),
            Err(SourceRefusal::Syntax) => {
                paths.extend(QUOTED_LITERAL.captures_iter(&body).map(|captures| {
                    captures
                        .get(1)
                        .or_else(|| captures.get(2))
                        .map_or_else(String::new, |found| found.as_str().to_owned())
                }));
            }
            Err(SourceRefusal::Protected(cause)) => return Err(cause),
        }
    }
    Ok(paths)
}

/// `_ansi_literal` over every `$'...'` word: each is decoded and requoted.
fn ansi_literals(command: &str) -> Result<String, CredentialCause> {
    let mut undecodable = false;
    let rewritten = ANSI_STRING.replace_all(command, |captures: &Captures<'_>| {
        decode_ansi(&captures[1]).map_or_else(
            || {
                undecodable = true;
                String::new()
            },
            |decoded| shlex_quote(&decoded),
        )
    });
    if undecodable {
        Err(CredentialCause::Decode)
    } else {
        Ok(rewritten.into_owned())
    }
}

/// The escapes of one `$'...'` body. `None` when an escape names a surrogate, which Python
/// would carry into a path it cannot encode.
fn decode_ansi(body: &str) -> Option<String> {
    let mut decoded = String::with_capacity(body.len());
    let mut last = 0;
    for captures in ANSI_ESCAPE.captures_iter(body) {
        let whole = captures.get(0)?;
        decoded.push_str(&body[last..whole.start()]);
        last = whole.end();
        let value = &captures[1];
        let first = value.chars().next()?;
        if matches!(first, 'x' | 'u' | 'U') && value.len() > 1 {
            let number = u32::from_str_radix(&value[1..], 16).ok()?;
            if number <= 0x10_FFFF {
                decoded.push(char::from_u32(number)?);
            } else {
                decoded.push_str(value);
            }
        } else if ('0'..='7').contains(&first) {
            decoded.push(char::from_u32(u32::from_str_radix(value, 8).ok()?)?);
        } else {
            decoded.push(match first {
                'a' => '\x07',
                'b' => '\x08',
                'e' => '\x1b',
                'f' => '\x0c',
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                'v' => '\x0b',
                other => other,
            });
        }
    }
    decoded.push_str(&body[last..]);
    Some(decoded)
}

/// The byte ranges of the maximal runs of `text` whose characters satisfy `member`.
fn runs(text: &str, member: impl Fn(char) -> bool) -> Vec<(usize, usize)> {
    let mut found = Vec::new();
    let mut start = None;
    for (index, ch) in text.char_indices() {
        match (member(ch), start) {
            (true, None) => start = Some(index),
            (false, Some(begin)) => {
                found.push((begin, index));
                start = None;
            }
            _ => {}
        }
    }
    if let Some(begin) = start {
        found.push((begin, text.len()));
    }
    found
}

/// `_PATH_ASSIGNMENT.sub("", command)`: a `NAME=` that starts a word and precedes a path. A
/// rejected candidate hides no other: every later start inside it follows a word character.
fn drop_path_assignments(command: &str) -> String {
    let mut kept = String::with_capacity(command.len());
    let mut last = 0;
    for found in ASSIGNMENT_NAME.find_iter(command) {
        let starts_word = !command[..found.start()]
            .chars()
            .next_back()
            .is_some_and(py_word_char);
        let precedes_path = command[found.end()..]
            .chars()
            .next()
            .is_some_and(|ch| "~/$.'\"".contains(ch));
        if starts_word && precedes_path {
            kept.push_str(&command[last..found.start()]);
            last = found.end();
        }
    }
    kept.push_str(&command[last..]);
    kept
}

/// `_BARE_CREDENTIAL.sub(r"./\1", command)`.
fn promote_bare_credentials(command: &str) -> String {
    let mut promoted = String::with_capacity(command.len());
    let mut last = 0;
    for (start, end) in runs(command, |ch| py_word_char(ch) || "./-".contains(ch)) {
        if BARE_CREDENTIAL.is_match(&command[start..end]) {
            promoted.push_str(&command[last..start]);
            promoted.push_str("./");
            last = start;
        }
    }
    promoted.push_str(&command[last..]);
    promoted
}

/// The Bash rewrites of `credential_file_access`, in order: the command the shared reader
/// sees, and whether it names a tree reader.
fn rewrite_command(command: &str) -> Result<(String, bool), CredentialCause> {
    let command = ansi_literals(command)?;
    let command = PERL_HOME.replace_all(&command, "$$${1}");
    let command = BRACED_WORD.replace_all(&command, "${1}");
    let command = drop_path_assignments(&command);
    let recursive = runs(&command, |ch| py_word_char(ch) || ch == '-')
        .into_iter()
        .any(|(start, end)| TREE_READER.is_match(&command[start..end]));
    Ok((promote_bare_credentials(&command), recursive))
}

/// `PurePath.is_relative_to` over `Path.parts`.
fn relative_to(path: &[String], other: &[String]) -> bool {
    let absolute = path.first().is_some_and(|part| part.starts_with('/'));
    path.starts_with(other) && !(other.is_empty() && absolute)
}

/// `PurePath.name` over `Path.parts`: empty for a bare root.
fn name_of(parts: &[String]) -> &str {
    match parts {
        [root] if root.starts_with('/') => "",
        [.., name] => name,
        [] => "",
    }
}

/// `_protected_target`: the casefolded target names a credential under the casefolded root. A
/// pattern target (`start` set) protects every credential it could match.
fn protected_target(target: &str, root: &str, start: Option<usize>) -> bool {
    let target = py_parts(&casefold(target));
    let root = py_parts(&casefold(root));
    let target_text = py_join_parts(&target);
    let root_text = py_join_parts(&root);
    let top_level = TOP_LEVEL.iter().any(|name| {
        let candidate = join(&root_text, name);
        match start {
            Some(_) => segment_match(&candidate, &target_text),
            None => target == py_parts(&candidate),
        }
    });
    if top_level {
        return true;
    }
    let prefix = match start {
        Some(start) => &target[..start.min(target.len())],
        None => &target[..],
    };
    if !(relative_to(prefix, &root) || (start.is_some() && relative_to(&root, prefix))) {
        return false;
    }
    let name = name_of(&target);
    ANY_DEPTH.iter().any(|credential| match start {
        Some(_) => segment_match(credential, name),
        None => name == *credential,
    })
}

fn text(value: &str) -> Value {
    Value::Str(Arc::from(value))
}

/// Whether `value` may be a set member; Python raises `TypeError` on any other.
fn hashable(value: &Value) -> bool {
    Dict::new().insert(value.clone(), Value::None).is_ok()
}

/// `{**dict, name: value}`.
fn with(dict: &Dict, name: &str, value: Value) -> Result<Value, HelperError> {
    let mut dict = dict.clone();
    dict.insert(text(name), value)
        .map_err(|_| HelperError::Exception)?;
    Ok(Value::Dict(dict))
}

/// One read target as text, with the pattern start of a glob target.
type Target = (String, Option<usize>);

/// `tool_read_targets(..., preserve_lexical=True)`. `None` is indeterminate, an unavailable
/// reader included, and answers protected.
fn read_targets<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    host: &PathHost,
    event_data: &Value,
    tool_input: &Value,
) -> Result<Option<Vec<Target>>, HelperError> {
    match tool_read_targets(reads, host, event_data, tool_input, true) {
        Ok(Some(targets)) => Ok(Some(
            targets
                .into_iter()
                .map(|(target, start)| (target.to_string_lossy().into_owned(), start))
                .collect(),
        )),
        Ok(None) | Err(HelperError::UnavailableReader) => Ok(None),
        Err(error) => Err(error),
    }
}

/// `credential_file_access` with its inline fold supplied, naming the cause of a protected
/// answer that classified no operand.
pub fn credential_verdict<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    host: &PathHost,
    inline: InlineFold<'_>,
    event_data: &Value,
    tool_input: &Value,
) -> Result<CredentialVerdict, HelperError> {
    let event = match event_data {
        Value::Dict(dict) => dict.clone(),
        other if !truthy(other) => Dict::new(),
        _ => return Err(HelperError::Exception),
    };
    let data = with(&event, "tool_input", tool_input.clone())?;
    let tool = match field(&data, "tool_name") {
        Some(Value::Str(name)) => FILE_TOOLS.iter().copied().find(|tool| *tool == &**name),
        Some(other) if !hashable(other) => return Err(HelperError::Exception),
        _ => None,
    };
    let Some(tool) = tool else {
        return Ok(CredentialVerdict::OPEN);
    };
    if host.credential_roots.is_empty() {
        return Ok(CredentialVerdict::protected(Some(CredentialCause::Roots)));
    }
    let mut literals = Vec::new();
    let mut recursive = tool == "Grep";
    let mut operands = tool_input.clone();
    if let ("Bash", Value::Dict(input)) = (tool, tool_input)
        && let Some(Value::Str(command)) =
            field(tool_input, "command").or_else(|| field(tool_input, "cmd"))
    {
        let classified = interpreter_paths(command, inline, &host.environment)
            .and_then(|paths| Ok((paths, rewrite_command(command)?)));
        let (paths, (command, tree)) = match classified {
            Ok(classified) => classified,
            Err(cause) => return Ok(CredentialVerdict::protected(Some(cause))),
        };
        literals = paths;
        recursive = tree;
        operands = with(input, "command", text(&command))?;
    }
    if let ("Grep", Value::Dict(input)) = (tool, tool_input)
        && !field(tool_input, "path").is_some_and(truthy)
    {
        let cwd = field(&data, "cwd").cloned().unwrap_or(Value::None);
        operands = with(input, "path", cwd)?;
    }
    let Some(mut targets) = read_targets(reads, host, &data, &operands)? else {
        return Ok(CredentialVerdict::protected(None));
    };
    if !literals.is_empty() {
        let Value::Dict(data_dict) = &data else {
            return Err(HelperError::Exception);
        };
        let read_data = with(data_dict, "tool_name", text("Read"))?;
        for (resolved, literal) in literals.into_iter().enumerate() {
            if resolved == LITERAL_RESOLUTION_BUDGET {
                return Ok(CredentialVerdict::protected(Some(
                    CredentialCause::Resource,
                )));
            }
            let read_input = with(&Dict::new(), "file_path", text(&literal))?;
            let Some(extra) = read_targets(reads, host, &read_data, &read_input)? else {
                return Ok(CredentialVerdict::protected(None));
            };
            targets.extend(extra);
        }
    }
    let protected = targets.iter().any(|(target, start)| {
        host.credential_roots.iter().any(|root| {
            let root = root.to_string_lossy();
            protected_target(target, &root, *start)
                || (recursive
                    && relative_to(&py_parts(&casefold(&root)), &py_parts(&casefold(target))))
        })
    });
    Ok(if protected {
        CredentialVerdict::protected(None)
    } else {
        CredentialVerdict::OPEN
    })
}

/// `credential_file_access(event_data, tool_input)`.
pub fn credential_file_access<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    host: &PathHost,
    event_data: &Value,
    tool_input: &Value,
) -> Result<bool, HelperError> {
    credential_verdict(reads, host, &fold_inline_source, event_data, tool_input)
        .map(|verdict| verdict.protected)
}
