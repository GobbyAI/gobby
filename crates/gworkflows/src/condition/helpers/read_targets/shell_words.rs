//! Shell text views ported from `workspace_read_targets.py:36-264`: quoted-heredoc bodies,
//! operator-aware words and the path-like words that program text names.

use std::sync::LazyLock;

use regex::Regex;

use crate::condition::helpers::read_path_patterns::{
    HostEnvironment, has_extglob, is_read_pattern,
};
use crate::normalize::pyre::py_isspace;
use crate::normalize::words::rtk_git;

/// `_SHELL_UNIT`: one lexical unit. Each `'…'` heredoc quote is its own alternative, which
/// matches Python's `(?P=quote)` backreference.
static SHELL_UNIT: LazyLock<fancy_regex::Regex> = LazyLock::new(|| {
    fancy_regex::Regex::new(concat!(
        r"(?s)\$'(?:\\.|[^'\\])*'",
        r#"|'[^']*'"#,
        r#"|"(?:\\.|[^"\\])*""#,
        r"|`(?:\\.|[^`\\])*`",
        r"|\\.",
        r"|(?<![^\s\x1c-\x1f;&|()])#[^\n]*",
        r#"|(?<!<)<<(?P<dash>-?)[ \t]*(?:'(?P<single>\w+)'|"(?P<double>\w+)"|\\(?P<bare>\w+))"#,
        r"|.",
    ))
    .expect("shell unit pattern compiles")
});

/// `_SHELL_OPERATORS`.
static SHELL_OPERATORS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[<>|;&()]").expect("shell operator pattern compiles"));

/// `_OPERATOR_RUN`.
static OPERATOR_RUN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"&&|\|\||\|&|[();<>|&\n]").expect("operator run pattern compiles")
});

/// `_SHELL_COMMAND_FLAG`, matched whole.
static SHELL_COMMAND_FLAG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A-[A-Za-z]*c[A-Za-z]*\z").expect("shell -c flag compiles"));

/// `_QUOTED_LITERAL`.
static QUOTED_LITERAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"'([^'\n]*)'|"((?:\\.|[^"\\\n])*)"|`([^`\n]*)`"#)
        .expect("quoted literal pattern compiles")
});

/// `_OPERATOR_CHARS`.
const OPERATOR_CHARS: &str = "();<>|&\n";

/// `_SHELL_WRAPPERS`.
const SHELL_WRAPPERS: [&str; 5] = ["sh", "bash", "zsh", "dash", "ksh"];

/// A body read whole, beside the list element whose header opened it.
pub(super) struct HeredocSplit {
    pub(super) text: String,
    pub(super) bodies: Vec<(String, String)>,
}

/// Python's `str.split()` with no argument.
pub(super) fn py_split(text: &str) -> impl Iterator<Item = &str> {
    text.split(py_isspace).filter(|part| !part.is_empty())
}

/// `os.path.basename`.
pub(super) fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// `_skip_heredoc_bodies`: the position past the last delimiter line, and each body.
fn skip_heredoc_bodies(
    command: &str,
    mut pos: usize,
    pending: &[(String, bool, usize)],
) -> (usize, Vec<String>) {
    let mut bodies = Vec::with_capacity(pending.len());
    for (tag, strip_tabs, _segment) in pending {
        let mut lines: Vec<&str> = Vec::new();
        while pos < command.len() {
            let end = command[pos..].find('\n').map(|offset| pos + offset);
            let line_end = end.unwrap_or(command.len());
            let line = &command[pos..line_end];
            pos = end.map_or(command.len(), |end| end + 1);
            let compared = if *strip_tabs {
                line.trim_start_matches('\t')
            } else {
                line
            };
            if compared == tag {
                break;
            }
            lines.push(line);
        }
        bodies.push(lines.join("\n"));
    }
    (pos, bodies)
}

/// `_ends_list_segment`: whether an unquoted unit ends an and-or list element.
fn ends_list_segment(text: &str, kept: &[&str], following: &str) -> bool {
    let previous = if kept.len() > 1 {
        kept[kept.len() - 2]
    } else {
        ""
    };
    match text {
        "&" => !matches!(previous, "|" | ">" | "<") && !following.starts_with('>'),
        "|" => previous == "|",
        _ => matches!(text, ";" | "\n" | "(" | ")"),
    }
}

/// `_split_heredoc_bodies`: the command without its quoted-delimiter heredoc bodies, and each
/// body paired with the list element that reads it.
pub(super) fn split_heredoc_bodies(command: &str) -> HeredocSplit {
    let mut kept: Vec<&str> = Vec::new();
    let mut bodies = Vec::new();
    let mut pending: Vec<(String, bool, usize)> = Vec::new();
    let mut starts = vec![0_usize];
    let mut pos = 0;
    while pos < command.len() {
        let Ok(Some(unit)) = SHELL_UNIT.captures_from_pos(command, pos) else {
            // Unreachable in Python, whose final alternative matches any character.
            return HeredocSplit {
                text: command.to_owned(),
                bodies: Vec::new(),
            };
        };
        let whole = unit.get(0).expect("group 0 is the match");
        let text = whole.as_str();
        pos = whole.end();
        let tag = ["single", "double", "bare"]
            .into_iter()
            .find_map(|name| unit.name(name));
        if let Some(tag) = tag {
            let dash = unit.name("dash").is_some_and(|dash| dash.as_str() == "-");
            pending.push((tag.as_str().to_owned(), dash, starts.len() - 1));
        } else if text == "\n" && !pending.is_empty() {
            let (next, texts) = skip_heredoc_bodies(command, pos, &pending);
            pos = next;
            let ends: Vec<usize> = starts[1..].iter().copied().chain([kept.len()]).collect();
            for ((_, _, segment), body) in pending.drain(..).zip(texts) {
                bodies.push((body, kept[starts[segment]..ends[segment]].concat()));
            }
        }
        kept.push(text);
        let following = command[pos..]
            .chars()
            .next()
            .map_or("", |ch| &command[pos..pos + ch.len_utf8()]);
        if ends_list_segment(text, &kept, following) {
            starts.push(kept.len());
        }
    }
    HeredocSplit {
        text: kept.concat(),
        bodies,
    }
}

/// CPython's posix `shlex.shlex` with `whitespace_split` and no commenters, which reads a
/// run of punctuation characters as one token.
struct Lexer<'a> {
    chars: std::str::Chars<'a>,
    whitespace: &'static str,
    punctuation: &'static str,
    pushback: Option<char>,
    state: State,
}

#[derive(Clone, Copy)]
enum State {
    Space,
    Word,
    Punctuation,
    Quote(char),
    Escape(Option<char>),
    End,
}

/// `shlex` raised `ValueError`: an unclosed quote or a trailing escape.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct LexError;

impl<'a> Lexer<'a> {
    fn new(text: &'a str, whitespace: &'static str, punctuation: &'static str) -> Self {
        Self {
            chars: text.chars(),
            whitespace,
            punctuation,
            pushback: None,
            state: State::Space,
        }
    }

    fn next_token(&mut self) -> Result<Option<String>, LexError> {
        let mut token = String::new();
        let mut quoted = false;
        loop {
            let next = self.pushback.take().or_else(|| self.chars.next());
            match self.state {
                State::End => break,
                State::Space => match next {
                    None => {
                        self.state = State::End;
                        break;
                    }
                    Some(c) if self.whitespace.contains(c) => {
                        if !token.is_empty() || quoted {
                            break;
                        }
                    }
                    Some('\\') => self.state = State::Escape(None),
                    Some(c) if self.punctuation.contains(c) => {
                        token.push(c);
                        self.state = State::Punctuation;
                    }
                    Some(c @ ('\'' | '"')) => self.state = State::Quote(c),
                    Some(c) => {
                        token.push(c);
                        self.state = State::Word;
                    }
                },
                State::Quote(quote) => {
                    quoted = true;
                    match next {
                        None => return Err(LexError),
                        Some(c) if c == quote => self.state = State::Word,
                        Some('\\') if quote == '"' => self.state = State::Escape(Some(quote)),
                        Some(c) => token.push(c),
                    }
                }
                State::Escape(resume) => {
                    let Some(c) = next else {
                        return Err(LexError);
                    };
                    if let Some(quote) = resume
                        && c != '\\'
                        && c != quote
                    {
                        token.push('\\');
                    }
                    token.push(c);
                    self.state = resume.map_or(State::Word, State::Quote);
                }
                State::Word | State::Punctuation => {
                    let Some(c) = next else {
                        self.state = State::End;
                        break;
                    };
                    if self.whitespace.contains(c) {
                        self.state = State::Space;
                        if !token.is_empty() || quoted {
                            break;
                        }
                    } else if matches!(self.state, State::Punctuation) {
                        if self.punctuation.contains(c) {
                            token.push(c);
                        } else {
                            self.pushback = Some(c);
                            self.state = State::Space;
                            break;
                        }
                    } else if c == '\'' || c == '"' {
                        self.state = State::Quote(c);
                    } else if c == '\\' {
                        self.state = State::Escape(None);
                    } else if self.punctuation.contains(c) {
                        self.pushback = Some(c);
                        self.state = State::Space;
                        if !token.is_empty() || quoted {
                            break;
                        }
                    } else {
                        token.push(c);
                    }
                }
            }
        }
        Ok((quoted || !token.is_empty()).then_some(token))
    }

    fn tokens(mut self) -> Result<Vec<String>, LexError> {
        let mut tokens = Vec::new();
        while let Some(token) = self.next_token()? {
            tokens.push(token);
        }
        Ok(tokens)
    }
}

/// `shlex.split(text)`: posix words with no comments.
pub(crate) fn shlex_split(text: &str) -> Result<Vec<String>, LexError> {
    Lexer::new(text, " \t\r\n", "").tokens()
}

/// `shlex.quote`.
pub(crate) fn shlex_quote(text: &str) -> String {
    if text.is_empty() {
        return "''".to_owned();
    }
    if text
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "@%+=:,./-_".contains(c))
    {
        return text.to_owned();
    }
    format!("'{}'", text.replace('\'', "'\"'\"'"))
}

/// `_shell_tokens`: words with operators split off outside quotes. A run of operator
/// characters, quoted or not, is split back into its operators, as Python judges the text.
pub(super) fn shell_tokens(command: &str) -> Result<Vec<String>, LexError> {
    let text = command.replace("\\\n", " ");
    let mut tokens = Vec::new();
    for token in Lexer::new(&text, " \t\r", OPERATOR_CHARS).tokens()? {
        if !token.is_empty() && token.chars().all(|c| OPERATOR_CHARS.contains(c)) {
            tokens.extend(
                OPERATOR_RUN
                    .find_iter(&token)
                    .map(|run| run.as_str().to_owned()),
            );
        } else {
            tokens.push(token);
        }
    }
    Ok(tokens)
}

/// `_lenient_tokens`: shell words, or every word between operators for unreadable text.
pub(super) fn lenient_tokens(command: &str) -> Vec<String> {
    shell_tokens(command).unwrap_or_else(|LexError| {
        py_split(&SHELL_OPERATORS.replace_all(command, " "))
            .map(str::to_owned)
            .collect()
    })
}

/// `_data_consumer`: one pipeline that is a lone `cat`, `tee` or `git commit`.
pub(super) fn data_consumer(environment: &HostEnvironment, tokens: &[String]) -> bool {
    let tokens = rtk_git(tokens).unwrap_or(tokens);
    let expanded = tokens.first().map(|first| environment.expandvars(first));
    let name = expanded.as_deref().map_or("", basename);
    let consumer = matches!(name, "cat" | "tee")
        || (name == "git" && tokens.get(1).is_some_and(|word| word == "commit"));
    consumer && !tokens.iter().any(|token| token == "|" || token == "|&")
}

/// `_wrapped_commands`: what a shell runs with `-c`, or what `eval` runs.
pub(super) fn wrapped_commands(environment: &HostEnvironment, tokens: &[String]) -> Vec<String> {
    let mut commands = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        let expanded = environment.expandvars(token);
        let name = basename(&expanded);
        if name == "eval" {
            commands.push(tokens[index + 1..].join(" "));
        } else if SHELL_WRAPPERS.contains(&name)
            && let Some(flag) =
                (index + 1..tokens.len()).find(|&flag| SHELL_COMMAND_FLAG.is_match(&tokens[flag]))
        {
            commands.extend(tokens.get(flag + 1).cloned());
        }
    }
    commands
}

/// `_path_words`: words that look like paths; a quoted token is judged word by word.
pub(super) fn path_words(environment: &HostEnvironment, tokens: &[&str]) -> Vec<String> {
    let mut found = Vec::new();
    for token in tokens {
        let expanded = environment.expandvars(token);
        for part in py_split(&expanded) {
            if part.contains('/')
                || part.starts_with('~')
                || is_read_pattern(part)
                || has_extglob(part)
                || (part.contains('{') && (part.contains(',') || part.contains("..")))
            {
                found.push(part.to_owned());
            }
        }
    }
    found
}

/// `_literal_raw`: quoted text the shell passes on without expanding.
pub(super) fn literal_raw(raw: &str) -> bool {
    // Both ends are one-byte quotes, so the inner slice falls on character boundaries.
    let inner = |quote: char| {
        (raw.len() >= 2 && raw.starts_with(quote) && raw.ends_with(quote))
            .then(|| &raw[1..raw.len() - 1])
    };
    inner('\'').is_some_and(|inner| !inner.contains('\''))
        || inner('"').is_some_and(|inner| !inner.contains(['$', '`', '"']))
}

/// `_inline_interpreter_parts`: the interpreter words, past a leading `uv run`.
fn inline_interpreter_parts(parts: &[String]) -> &[String] {
    let Some(first) = parts.first() else {
        return parts;
    };
    if basename(first) != "uv" || parts.get(1).is_none_or(|word| word != "run") {
        return parts;
    }
    parts
        .iter()
        .skip(2)
        .position(|part| matches!(basename(part), "python" | "python3" | "node" | "ruby"))
        .map_or(&[], |index| &parts[index + 2..])
}

/// `_inline_code_follows`: the next word is the program of `python -c`, `node -e` or `ruby -e`.
pub(super) fn inline_code_follows(words: &[String]) -> bool {
    let parts = inline_interpreter_parts(words);
    if parts.len() < 2 {
        return false;
    }
    let flags: &[&str] = match basename(&parts[0]) {
        "python" | "python3" => &["-c"],
        "node" => &["-e", "--eval", "-p", "--print"],
        "ruby" => &["-e"],
        _ => return false,
    };
    words
        .last()
        .is_some_and(|last| flags.contains(&last.as_str()))
}

/// `_literal_path_words`: paths that program text or the data a program reads names literally.
pub(super) fn literal_path_words(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    for literal in QUOTED_LITERAL.captures_iter(text) {
        let value = (1..=3)
            .find_map(|group| literal.get(group))
            .map_or("", |group| group.as_str());
        let spaced = value.chars().any(py_isspace);
        if value.starts_with(['/', '~']) || (value.contains('/') && !spaced) {
            found.push(value.to_owned());
        }
        if spaced {
            found.extend(bare_path_words(value));
        }
    }
    found.extend(bare_path_words(&QUOTED_LITERAL.replace_all(text, " ")));
    found
}

/// `_bare_path_words`: words that start at `/`, `~`, `./` or `../`.
fn bare_path_words(text: &str) -> Vec<String> {
    py_split(text)
        .map(|raw| raw.trim_matches(|c| "()[]{},;:=".contains(c)))
        .filter(|word| {
            (word.starts_with(['/', '~']) || word.starts_with("./") || word.starts_with("../"))
                && !word.trim_matches('/').is_empty()
        })
        .map(str::to_owned)
        .collect()
}
