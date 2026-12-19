//! Telegram-safe Markdown rendering and visible-length chunking.
//!
//! A port of `src/gobby/communications/adapters/telegram_formatting.py` and the
//! adapter's `_labeled_chunks`. Lengths count Unicode scalar values, as Python's
//! `len` counts code points, and the character classes follow Python's `str`
//! methods rather than Rust's.

use std::net::Ipv6Addr;

use unicode_normalization::UnicodeNormalization;
use unicode_properties::{GeneralCategoryGroup, UnicodeGeneralCategory};

/// Telegram's message length limit, in visible characters.
pub const TELEGRAM_MAX_MESSAGE_LENGTH: usize = 4096;

const SAFE_LINK_SCHEMES: [&str; 4] = ["http", "https", "mailto", "tg"];
const MAX_INLINE_NESTING: usize = 16;

/// Why Telegram formatting refused its input; each mirrors a Python `ValueError`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum FormattingError {
    /// The chunk length left for content was zero or less.
    #[error("max_length must be positive")]
    MaxLengthNotPositive,
    /// A link URL that Python's `urllib.parse.urlsplit` rejects.
    #[error("invalid link URL")]
    InvalidLinkUrl,
    /// More than one chunk without a sender label to mark them.
    #[error("Chunked Telegram messages require a managed sender label")]
    UnlabeledChunks,
}

#[derive(Debug, Clone)]
struct OpenTag {
    name: &'static str,
    opening: String,
    closing: &'static str,
}

impl OpenTag {
    fn new(name: &'static str, closing: &'static str) -> Self {
        Self {
            name,
            opening: format!("<{name}>"),
            closing,
        }
    }

    fn is_verbatim(&self) -> bool {
        matches!(self.name, "code" | "pre")
    }
}

#[derive(Debug)]
enum Token {
    Text(Vec<char>),
    Open(OpenTag),
    Close,
}

/// Renders supported Markdown to safe Telegram HTML and splits it by visible length.
pub fn markdown_to_telegram_html_chunks(
    content: &str,
    max_length: usize,
) -> Result<Vec<String>, FormattingError> {
    if max_length < 1 {
        return Err(FormattingError::MaxLengthNotPositive);
    }
    if content.is_empty() {
        return Ok(vec![String::new()]);
    }
    let source: Vec<char> = content.chars().collect();
    Ok(chunk_tokens(parse_inline(&source, 0)?, max_length))
}

/// Renders Markdown, then prefixes every chunk with the escaped sender label.
///
/// Without a non-blank label the content must fit one chunk.
pub fn labeled_chunks(
    content: &str,
    limit: usize,
    sender_label: Option<&str>,
) -> Result<Vec<String>, FormattingError> {
    let Some(label) = sender_label.filter(|label| !py_strip(label).is_empty()) else {
        let chunks = markdown_to_telegram_html_chunks(content, limit)?;
        if chunks.len() > 1 {
            return Err(FormattingError::UnlabeledChunks);
        }
        return Ok(chunks);
    };
    let room = limit
        .checked_sub(label.chars().count() + 2)
        .ok_or(FormattingError::MaxLengthNotPositive)?;
    let prefix = format!("<b>{}:</b>\n", escape_html(label, true));
    Ok(markdown_to_telegram_html_chunks(content, room)?
        .into_iter()
        .map(|chunk| format!("{prefix}{chunk}"))
        .collect())
}

fn parse_inline(source: &[char], depth: usize) -> Result<Vec<Token>, FormattingError> {
    if depth >= MAX_INLINE_NESTING {
        return Ok(vec![Token::Text(source.to_vec())]);
    }
    let mut tokens = Vec::new();
    let mut plain = Vec::new();
    let mut index = 0;
    while index < source.len() {
        if source[index] == '\\' && index + 1 < source.len() {
            plain.push(source[index + 1]);
            index += 2;
            continue;
        }

        if starts_with(source, index, "```")
            && let Some(end) = find_unescaped(source, "```", index + 3)
        {
            flush_plain(&mut tokens, &mut plain);
            let code = &source[index + 3..end];
            let code = match code.iter().position(|&ch| ch == '\n') {
                Some(newline) => {
                    let language = py_strip_chars(&code[..newline]);
                    if !language.is_empty() && !language.contains(&' ') {
                        &code[newline + 1..]
                    } else {
                        code
                    }
                }
                None => code,
            };
            tokens.push(Token::Open(OpenTag::new("pre", "</pre>")));
            tokens.push(Token::Open(OpenTag::new("code", "</code>")));
            tokens.push(Token::Text(code.to_vec()));
            tokens.push(Token::Close);
            tokens.push(Token::Close);
            index = end + 3;
            continue;
        }

        if source[index] == '`'
            && let Some(end) = find_unescaped(source, "`", index + 1)
            && end > index + 1
        {
            flush_plain(&mut tokens, &mut plain);
            tokens.push(Token::Open(OpenTag::new("code", "</code>")));
            tokens.push(Token::Text(source[index + 1..end].to_vec()));
            tokens.push(Token::Close);
            index = end + 1;
            continue;
        }

        if source[index] == '['
            && let Some(label_end) = find_unescaped(source, "](", index + 1)
            && let Some(url_end) = find_unescaped(source, ")", label_end + 2)
            && let Some(href) = safe_href(&source[label_end + 2..url_end])?
        {
            flush_plain(&mut tokens, &mut plain);
            tokens.push(Token::Open(OpenTag {
                name: "a",
                opening: format!("<a href=\"{}\">", escape_html(&href, true)),
                closing: "</a>",
            }));
            tokens.extend(parse_inline(&source[index + 1..label_end], depth + 1)?);
            tokens.push(Token::Close);
            index = url_end + 1;
            continue;
        }

        let mut matched = false;
        for (delimiter, tag, closing) in [
            ("**", "b", "</b>"),
            ("__", "b", "</b>"),
            ("*", "i", "</i>"),
            ("_", "i", "</i>"),
        ] {
            let width = delimiter.chars().count();
            if !starts_with(source, index, delimiter)
                || !can_open_delimiter(source, index, delimiter)
            {
                continue;
            }
            let Some(end) = find_unescaped(source, delimiter, index + width) else {
                continue;
            };
            if !can_close_delimiter(source, end) {
                continue;
            }
            flush_plain(&mut tokens, &mut plain);
            tokens.push(Token::Open(OpenTag::new(tag, closing)));
            tokens.extend(parse_inline(&source[index + width..end], depth + 1)?);
            tokens.push(Token::Close);
            index = end + width;
            matched = true;
            break;
        }
        if matched {
            continue;
        }

        plain.push(source[index]);
        index += 1;
    }
    flush_plain(&mut tokens, &mut plain);
    Ok(tokens)
}

fn flush_plain(tokens: &mut Vec<Token>, plain: &mut Vec<char>) {
    if !plain.is_empty() {
        tokens.push(Token::Text(std::mem::take(plain)));
    }
}

fn starts_with(source: &[char], index: usize, needle: &str) -> bool {
    let mut tail = source.get(index..).unwrap_or_default().iter();
    needle
        .chars()
        .all(|expected| tail.next() == Some(&expected))
}

/// Python's `str.find(needle, start)` over code points.
fn find(source: &[char], needle: &str, start: usize) -> Option<usize> {
    (start..source.len()).find(|&position| starts_with(source, position, needle))
}

fn find_unescaped(source: &[char], needle: &str, start: usize) -> Option<usize> {
    let width = needle.chars().count();
    let mut position = find(source, needle, start)?;
    loop {
        let backslashes = source[..position]
            .iter()
            .rev()
            .take_while(|&&ch| ch == '\\')
            .count();
        if backslashes % 2 == 0 {
            return Some(position);
        }
        position = find(source, needle, position + width)?;
    }
}

fn can_open_delimiter(source: &[char], index: usize, delimiter: &str) -> bool {
    let content_index = index + delimiter.chars().count();
    if content_index >= source.len() || py_isspace(source[content_index]) {
        return false;
    }
    !(delimiter == "_" && index > 0 && py_isalnum(source[index - 1]))
}

fn can_close_delimiter(source: &[char], index: usize) -> bool {
    index > 0 && !py_isspace(source[index - 1])
}

/// The link target when its scheme is safe; an error where Python's `urlsplit` raises.
fn safe_href(value: &[char]) -> Result<Option<String>, FormattingError> {
    let href: String = py_strip_chars(value).iter().collect();
    if href.is_empty() || href.chars().any(|ch| py_isspace(ch) || u32::from(ch) < 32) {
        return Ok(None);
    }
    let (scheme, _) = urlsplit(&href)?;
    Ok(SAFE_LINK_SCHEMES.contains(&scheme.as_str()).then_some(href))
}

/// The lowercased scheme and the netloc `urllib.parse.urlsplit` finds, and its `ValueError`
/// cases.
///
/// The caller has already refused or removed whitespace and C0 controls, so Python's leading
/// strip and tab/newline removal are not done here.
pub(crate) fn urlsplit(url: &str) -> Result<(String, &str), FormattingError> {
    let mut scheme = String::new();
    let mut netloc = "";
    let mut rest = url;
    if let Some(colon) = url.find(':')
        && colon > 0
        && url.starts_with(|ch: char| ch.is_ascii_alphabetic())
        && url[..colon]
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.'))
    {
        scheme = url[..colon].to_ascii_lowercase();
        rest = &url[colon + 1..];
    }
    if let Some(after) = rest.strip_prefix("//") {
        netloc = &after[..after.find(['/', '?', '#']).unwrap_or(after.len())];
        let (opens, closes) = (netloc.contains('['), netloc.contains(']'));
        if opens != closes {
            return Err(FormattingError::InvalidLinkUrl);
        }
        if opens {
            check_bracketed_netloc(netloc)?;
        }
        check_netloc_normalization(netloc)?;
    }
    Ok((scheme, netloc))
}

fn check_bracketed_netloc(netloc: &str) -> Result<(), FormattingError> {
    let host_and_port = netloc.rsplit_once('@').map_or(netloc, |(_, host)| host);
    let hostname = match host_and_port.split_once('[') {
        Some((before, bracketed)) => {
            if !before.is_empty() {
                return Err(FormattingError::InvalidLinkUrl);
            }
            let (hostname, port) = bracketed.split_once(']').unwrap_or((bracketed, ""));
            if !port.is_empty() && !port.starts_with(':') {
                return Err(FormattingError::InvalidLinkUrl);
            }
            hostname
        }
        None => host_and_port
            .split_once(':')
            .map_or(host_and_port, |(hostname, _)| hostname),
    };
    if bracketed_host_is_valid(hostname) {
        Ok(())
    } else {
        Err(FormattingError::InvalidLinkUrl)
    }
}

/// Python accepts an IPvFuture literal or an IPv6 address with an optional zone;
/// IPv4 and everything else raise.
fn bracketed_host_is_valid(hostname: &str) -> bool {
    if let Some(future) = hostname.strip_prefix('v') {
        let digits = future.chars().take_while(char::is_ascii_hexdigit).count();
        return digits > 0
            && future[digits..]
                .strip_prefix('.')
                .is_some_and(|tail| !tail.is_empty() && !tail.contains('\n'));
    }
    let address = match hostname.split_once('%') {
        Some((address, zone)) if !zone.is_empty() && !zone.contains('%') => address,
        Some(_) => return false,
        None => hostname,
    };
    address.parse::<Ipv6Addr>().is_ok()
}

/// Python refuses a non-ASCII netloc whose NFKC form introduces a delimiter.
fn check_netloc_normalization(netloc: &str) -> Result<(), FormattingError> {
    if netloc.is_ascii() {
        return Ok(());
    }
    let stripped: String = netloc
        .chars()
        .filter(|ch| !matches!(ch, '@' | ':' | '#' | '?'))
        .collect();
    let normalized: String = stripped.nfkc().collect();
    if normalized != stripped && normalized.contains(['/', '?', '#', '@', ':']) {
        return Err(FormattingError::InvalidLinkUrl);
    }
    Ok(())
}

#[derive(Default)]
struct Chunker {
    chunks: Vec<String>,
    parts: String,
    active: Vec<OpenTag>,
    visible_length: usize,
}

impl Chunker {
    fn reopen(&mut self) {
        self.parts = self.active.iter().map(|tag| tag.opening.as_str()).collect();
    }

    fn close_active(&mut self) {
        for tag in self.active.iter().rev() {
            self.parts.push_str(tag.closing);
        }
    }

    fn finish_chunk(&mut self) {
        if self.visible_length > 0 {
            self.close_active();
            self.chunks.push(std::mem::take(&mut self.parts));
            self.visible_length = 0;
        }
        self.reopen();
    }

    fn push_text(&mut self, text: &[char]) {
        self.parts
            .push_str(&escape_html(&text.iter().collect::<String>(), false));
        self.visible_length += text.len();
    }

    fn verbatim(&self) -> bool {
        self.active.iter().any(OpenTag::is_verbatim)
    }
}

fn chunk_tokens(tokens: Vec<Token>, max_length: usize) -> Vec<String> {
    let mut chunker = Chunker::default();
    for token in tokens {
        let text = match token {
            Token::Open(tag) => {
                chunker.parts.push_str(&tag.opening);
                chunker.active.push(tag);
                continue;
            }
            Token::Close => {
                if let Some(tag) = chunker.active.pop() {
                    chunker.parts.push_str(tag.closing);
                }
                continue;
            }
            Token::Text(text) => text,
        };
        let mut remaining: &[char] = &text;
        while !remaining.is_empty() {
            let mut available = max_length - chunker.visible_length;
            if available == 0 {
                chunker.finish_chunk();
                available = max_length;
            }
            if remaining.len() <= available {
                chunker.push_text(remaining);
                break;
            }
            let split_at = preferred_split(remaining, available, chunker.verbatim());
            let (mut piece, mut remainder) = remaining.split_at(split_at);
            if !chunker.verbatim() {
                piece = py_rstrip_chars(piece);
                remainder = py_lstrip_chars(remainder);
            }
            if piece.is_empty() {
                (piece, remainder) = remaining.split_at(available);
            }
            chunker.push_text(piece);
            remaining = remainder;
            chunker.finish_chunk();
        }
    }
    if chunker.visible_length > 0 || chunker.chunks.is_empty() {
        chunker.close_active();
        chunker.chunks.push(std::mem::take(&mut chunker.parts));
    }
    chunker.chunks
}

fn preferred_split(remaining: &[char], available: usize, verbatim: bool) -> usize {
    if verbatim {
        return available;
    }
    (1..=available)
        .rev()
        .find(|&index| py_isspace(remaining[index - 1]))
        .map_or(available, |index| index - 1)
}

/// Python's `html.escape`.
fn escape_html(value: &str, quote: bool) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' if quote => escaped.push_str("&quot;"),
            '\'' if quote => escaped.push_str("&#x27;"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

/// Python's `str.isspace`, which also counts the four C0 separators U+001C..U+001F.
pub(crate) fn py_isspace(ch: char) -> bool {
    matches!(
        ch,
        '\t'..='\r'
            | '\u{1c}'..='\u{20}'
            | '\u{85}'
            | '\u{a0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200a}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202f}'
            | '\u{205f}'
            | '\u{3000}'
    )
}

/// Python's `str.isalnum`: general category L or N.
fn py_isalnum(ch: char) -> bool {
    matches!(
        ch.general_category_group(),
        GeneralCategoryGroup::Letter | GeneralCategoryGroup::Number
    )
}

pub(crate) fn py_strip(value: &str) -> &str {
    value.trim_matches(py_isspace)
}

pub(crate) fn py_lstrip_chars(value: &[char]) -> &[char] {
    let start = value
        .iter()
        .position(|&ch| !py_isspace(ch))
        .unwrap_or(value.len());
    &value[start..]
}

pub(crate) fn py_rstrip_chars(value: &[char]) -> &[char] {
    let end = value
        .iter()
        .rposition(|&ch| !py_isspace(ch))
        .map_or(0, |last| last + 1);
    &value[..end]
}

fn py_strip_chars(value: &[char]) -> &[char] {
    py_rstrip_chars(py_lstrip_chars(value))
}
