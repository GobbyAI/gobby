//! CPython `shlex` in POSIX mode: `split` (with `comments=False`), `join` and `quote`,
//! plus the shell-command lexing of `gobby.config.shell_lexing` built on it.
//!
//! Answers equal Python's, the places where Python's tokens lose shell structure included:
//! a quoted or escaped operator still separates or redirects, adjacent operator characters
//! are one token (`&\n` and a blank line separate nothing), an unquoted backslash-newline is
//! a newline character in a word, and the token after a redirection is its target even when
//! it is an operator.
//!
//! One answer differs. Python skips an unquoted newline right after a redirection as the
//! redirection's target, or skips the token after it, so `pytest >\nrm -rf x` drops `rm`
//! and folds its arguments into the pytest segment. Here that newline separates when Python
//! would drop or fold a word of a later command, which keeps its own segment. With no such
//! word (`pytest >\n \n`, or a separator next) the answer is Python's.

use super::pystr;

/// The `ValueError` messages CPython's `shlex.split` raises.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ShlexError {
    /// Input ended inside a single- or double-quoted string.
    #[error("No closing quotation")]
    NoClosingQuotation,
    /// Input ended right after an escape character.
    #[error("No escaped character")]
    NoEscapedCharacter,
}

/// `shlex.split`'s whitespace (the class default).
const SPLIT_WHITESPACE: &str = " \t\r\n";
/// The whitespace `parse_shell_command` sets, leaving newline to punctuation.
const SHELL_WHITESPACE: &str = " \t\r";
/// `shell_lexing._SHELL_PUNCTUATION`.
const SHELL_PUNCTUATION: &str = ";&|<>\n";
/// `shell_lexing.SHELL_SEGMENT_SEPARATORS`.
const SEGMENT_SEPARATORS: [&str; 7] = ["&&", "||", ";", "|", "|&", "&", "\n"];

#[derive(Debug, Clone, Copy)]
enum State {
    Space,
    Word,
    Punctuation,
    Quote(char),
    /// An escape character was read; it returns to this quote, or to a word.
    Escape(Option<char>),
    End,
}

/// One lexed token: its text, and whether it is a run of unquoted operator characters.
///
/// Python has only the text. The flag tells an unquoted newline after a redirection from a
/// quoted or escaped one, which stays the redirection's target, and a command's words from
/// operator runs such as blank lines.
struct Token {
    text: String,
    operator: bool,
}

/// CPython's `shlex.shlex(posix=True)` with `whitespace_split = True` and no comment
/// characters, reading one token per call as `get_token` does.
struct Lexer<'a> {
    chars: std::str::Chars<'a>,
    whitespace: &'static str,
    punctuation: &'static str,
    state: State,
    pushback: Option<char>,
}

impl<'a> Lexer<'a> {
    fn new(text: &'a str, whitespace: &'static str, punctuation: &'static str) -> Self {
        Self {
            chars: text.chars(),
            whitespace,
            punctuation,
            state: State::Space,
            pushback: None,
        }
    }

    fn is_space(&self, c: char) -> bool {
        self.whitespace.contains(c)
    }

    fn is_punctuation(&self, c: char) -> bool {
        self.punctuation.contains(c)
    }

    /// `read_token`: the next token, `None` at the end of input.
    fn next_token(&mut self) -> Result<Option<Token>, ShlexError> {
        let mut token = String::new();
        let mut quoted = false;
        let mut operator = false;
        loop {
            let next = self.pushback.take().or_else(|| self.chars.next());
            match self.state {
                State::End => break,
                State::Space => match next {
                    None => {
                        self.state = State::End;
                        break;
                    }
                    Some(c) if self.is_space(c) => {
                        if !token.is_empty() || quoted {
                            break;
                        }
                    }
                    Some('\\') => self.state = State::Escape(None),
                    Some(c) if self.is_punctuation(c) => {
                        token.push(c);
                        operator = true;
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
                        None => return Err(ShlexError::NoClosingQuotation),
                        Some(c) if c == quote => self.state = State::Word,
                        Some('\\') if quote == '"' => self.state = State::Escape(Some(quote)),
                        Some(c) => token.push(c),
                    }
                }
                State::Escape(resume) => {
                    let Some(c) = next else {
                        return Err(ShlexError::NoEscapedCharacter);
                    };
                    // Inside quotes only the quote itself or the escape may be escaped.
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
                    if self.is_space(c) {
                        self.state = State::Space;
                        if !token.is_empty() || quoted {
                            break;
                        }
                    } else if matches!(self.state, State::Punctuation) {
                        if self.is_punctuation(c) {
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
                    } else if self.is_punctuation(c) {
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
        Ok((quoted || !token.is_empty()).then_some(Token {
            text: token,
            operator,
        }))
    }

    fn tokens(mut self) -> Result<Vec<Token>, ShlexError> {
        let mut tokens = Vec::new();
        while let Some(token) = self.next_token()? {
            tokens.push(token);
        }
        Ok(tokens)
    }
}

/// Python's `str.isspace` for one character.
pub(crate) fn is_py_space(c: char) -> bool {
    c.is_whitespace() || ('\x1c'..='\x1f').contains(&c)
}

/// Split `text` into words as `shlex.split(text)` does.
pub fn split(text: &str) -> Result<Vec<String>, ShlexError> {
    let tokens = Lexer::new(text, SPLIT_WHITESPACE, "").tokens()?;
    Ok(tokens.into_iter().map(|token| token.text).collect())
}

/// Join `args` into one shell-escaped string as `shlex.join(args)` does.
pub fn join<I, S>(args: I) -> String
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    args.into_iter()
        .map(|arg| quote(arg.as_ref()))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Return a shell-escaped form of `text` as `shlex.quote(text)` does.
pub fn quote(text: &str) -> String {
    if text.is_empty() {
        return "''".to_owned();
    }
    if text
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "%+,-./:=@_".contains(c))
    {
        return text.to_owned();
    }
    format!("'{}'", text.replace('\'', "'\"'\"'"))
}

/// Tokenized shell segments, the operators joining them, and the shell features seen.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ParsedShellCommand {
    /// The words of each command segment, redirections and their targets removed.
    pub segments: Vec<Vec<String>>,
    /// The control operators between segments, newline included.
    pub operators: Vec<String>,
    /// A redirection operator appeared.
    pub redirected: bool,
    /// An unquoted or double-quoted `$` or backquote appeared.
    pub expanded: bool,
    /// An unquoted `#` started a shell comment.
    pub commented: bool,
}

/// `shell_lexing._SHELL_REDIRECTION_RE`, whose `$` lets one trailing newline through.
fn is_redirection_token(token: &str) -> bool {
    let token = token.strip_suffix('\n').unwrap_or(token);
    (!token.is_empty() && token.chars().all(|c| c == '<' || c == '>'))
        || matches!(token, "<&" | ">&" | "&<" | "&>")
}

/// Tokenize a shell command while preserving its control operators.
///
/// Input the lexer refuses (an open quote or a trailing escape) yields no segments,
/// no operators and no flags, as in Python.
pub fn parse_shell_command(command: &str) -> ParsedShellCommand {
    let stripped = strip_heredoc_bodies(command);
    let Ok(tokens) = Lexer::new(&stripped, SHELL_WHITESPACE, SHELL_PUNCTUATION).tokens() else {
        return ParsedShellCommand::default();
    };
    let mut segments = Vec::new();
    let mut operators = Vec::new();
    let mut current: Vec<String> = Vec::new();
    let mut skip_redirection_target = false;
    let mut redirected = false;
    let commands = CommandWords::new(&tokens);
    for (index, Token { text, operator }) in tokens.into_iter().enumerate() {
        if std::mem::take(&mut skip_redirection_target) {
            let keeps_next_command = operator
                && text == "\n"
                && !current.is_empty()
                && commands.reads_word_from(index + 1);
            if !keeps_next_command {
                continue;
            }
        }
        if SEGMENT_SEPARATORS.contains(&text.as_str()) {
            end_segment(&mut segments, &mut current);
            operators.push(text);
            continue;
        }
        if is_redirection_token(&text) {
            if current.last().is_some_and(|word| pystr::is_digits(word)) {
                current.pop();
            }
            redirected = true;
            // Python skips the token after this newline, whatever it is.
            let keeps_next_command = operator
                && text.ends_with('\n')
                && (commands.holds_word(index + 1)
                    || (!current.is_empty() && commands.reads_word_from(index + 2)));
            if keeps_next_command {
                end_segment(&mut segments, &mut current);
                operators.push("\n".to_owned());
            } else {
                skip_redirection_target = true;
            }
            continue;
        }
        current.push(text);
    }
    end_segment(&mut segments, &mut current);
    ParsedShellCommand {
        segments,
        operators,
        redirected,
        expanded: has_shell_expansion(command),
        commented: has_shell_comment(command),
    }
}

/// Where Python's reading of a token list reaches the words of a command.
struct CommandWords {
    /// Per token, whether it is a word of a command: no operator, no redirection and no
    /// file-descriptor number before one.
    words: Vec<bool>,
    /// Per token, whether Python, reading from it, adds a word to the current segment before
    /// a separator ends it.
    reached: Vec<bool>,
}

impl CommandWords {
    fn new(tokens: &[Token]) -> Self {
        let mut words = vec![false; tokens.len()];
        // Two past the end, where a redirection without a target leads.
        let mut reached = vec![false; tokens.len() + 2];
        let mut before_redirection = false;
        for (index, Token { text, operator }) in tokens.iter().enumerate().rev() {
            let separator = SEGMENT_SEPARATORS.contains(&text.as_str());
            let redirection = is_redirection_token(text);
            let descriptor = before_redirection && pystr::is_digits(text);
            words[index] = !(*operator || separator || redirection || descriptor);
            reached[index] = if redirection {
                reached[index + 2]
            } else {
                words[index] || (!separator && reached[index + 1])
            };
            before_redirection = redirection;
        }
        Self { words, reached }
    }

    fn holds_word(&self, index: usize) -> bool {
        self.words.get(index).is_some_and(|word| *word)
    }

    fn reads_word_from(&self, index: usize) -> bool {
        self.reached.get(index).is_some_and(|reached| *reached)
    }
}

/// Move the words read so far into a segment of their own, when there are any.
fn end_segment(segments: &mut Vec<Vec<String>>, current: &mut Vec<String>) {
    if !current.is_empty() {
        segments.push(std::mem::take(current));
    }
}

/// Split a shell command into token segments separated by shell operators.
pub fn shell_command_segments(command: &str) -> Vec<Vec<String>> {
    parse_shell_command(command).segments
}

/// Whether `command` holds a parameter, arithmetic or command expansion outside single quotes.
///
/// Single-quoted and backslash-escaped expansion markers stay literal.
pub fn has_shell_expansion(command: &str) -> bool {
    let chars: Vec<char> = command.chars().collect();
    let mut quote: Option<char> = None;
    let mut cursor = 0;
    while let Some(&c) = chars.get(cursor) {
        if c == '\\' && quote != Some('\'') {
            cursor += 2;
            continue;
        }
        if Some(c) == quote {
            quote = None;
        } else if (c == '\'' || c == '"') && quote.is_none() {
            quote = Some(c);
        } else if (c == '$' || c == '`') && quote != Some('\'') {
            return true;
        }
        cursor += 1;
    }
    false
}

/// Whether an unquoted `#` at a word start begins a shell comment.
fn has_shell_comment(command: &str) -> bool {
    let chars: Vec<char> = command.chars().collect();
    let mut quote: Option<char> = None;
    let mut cursor = 0;
    while let Some(&c) = chars.get(cursor) {
        if c == '\\' && quote != Some('\'') {
            cursor += 2;
            continue;
        }
        if Some(c) == quote {
            quote = None;
        } else if (c == '\'' || c == '"') && quote.is_none() {
            quote = Some(c);
        } else if c == '#'
            && quote.is_none()
            && (cursor == 0 || " \t\r\n;&|()".contains(chars[cursor - 1]))
        {
            return true;
        }
        cursor += 1;
    }
    false
}

/// Drop here-document bodies so their lines never parse as commands.
fn strip_heredoc_bodies(command: &str) -> String {
    let lines: Vec<&str> = command.split('\n').collect();
    let mut kept: Vec<&str> = Vec::new();
    let mut quote: Option<char> = None;
    let mut index = 0;
    while let Some(&line) = lines.get(index) {
        kept.push(line);
        index += 1;
        let (openers, open_quote) = heredoc_openers(line, quote);
        quote = open_quote;
        for (dedent, delimiter) in openers {
            while let Some(&body) = lines.get(index) {
                index += 1;
                let terminator = body.trim_end_matches(is_py_space);
                let terminator = if dedent {
                    terminator.trim_start_matches('\t')
                } else {
                    terminator
                };
                if terminator == delimiter {
                    break;
                }
            }
        }
    }
    kept.join("\n")
}

/// Unquoted here-document operators on `line` and the quote still open at its end.
///
/// `quote` is the quote an earlier line left open; a `<<` inside it opens nothing.
fn heredoc_openers(line: &str, mut quote: Option<char>) -> (Vec<(bool, String)>, Option<char>) {
    let chars: Vec<char> = line.chars().collect();
    let rest = |at: usize| chars.get(at..).unwrap_or_default();
    let mut openers = Vec::new();
    let mut at_word_start = quote.is_none();
    let mut index = 0;
    while let Some(&c) = chars.get(index) {
        if let Some(open) = quote {
            if open == '"' && c == '\\' {
                index += 2;
                continue;
            }
            if c == open {
                quote = None;
            }
            index += 1;
            continue;
        }
        if c == '\\' {
            at_word_start = false;
            index += 2;
            continue;
        }
        if c == '\'' || c == '"' {
            quote = Some(c);
            at_word_start = false;
            index += 1;
            continue;
        }
        if c == '#' && at_word_start {
            break;
        }
        if rest(index).starts_with(&['<', '<', '<']) {
            index += 3;
            at_word_start = true;
            continue;
        }
        if rest(index).starts_with(&['<', '<']) {
            let operator_end = index + 2;
            let dedent = chars.get(operator_end) == Some(&'-');
            let operand_start = operator_end + usize::from(dedent);
            let operand: String = rest(operand_start).iter().collect();
            if let Some(delimiter) = parse_heredoc_delimiter(&operand) {
                openers.push((dedent, delimiter));
            }
            index = operand_start;
            at_word_start = true;
            continue;
        }
        at_word_start = " \t;&|<>()".contains(c);
        index += 1;
    }
    (openers, quote)
}

/// Parse one shell word and apply the quote removal used for delimiters.
fn parse_heredoc_delimiter(value: &str) -> Option<String> {
    let value = value.trim_start_matches([' ', '\t']);
    let first = value.chars().next()?;
    if first == '#' || SHELL_PUNCTUATION.contains(first) {
        return None;
    }
    Lexer::new(value, SPLIT_WHITESPACE, SHELL_PUNCTUATION)
        .next_token()
        .ok()
        .flatten()
        .map(|token| token.text)
}

/// Split `value` as [`split`] does, falling back to whitespace words when it refuses.
pub fn safe_split(value: &str) -> Vec<String> {
    split(value).unwrap_or_else(|_| {
        value
            .split(is_py_space)
            .filter(|word| !word.is_empty())
            .map(str::to_owned)
            .collect()
    })
}
