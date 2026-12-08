use super::{ShellDialect, ShellParseError};

const OCTAL: &str = "01234567";
const HEX: &str = "0123456789abcdefABCDEF";

pub(super) fn digits(text: &[char], start: usize, alphabet: &str, width: usize) -> usize {
    start
        + text
            .iter()
            .skip(start)
            .take(width)
            .take_while(|&&ch| alphabet.contains(ch))
            .count()
}

fn scalar(code: u32) -> Result<char, ShellParseError> {
    if (0xd800..=0xdfff).contains(&code) {
        return Err(ShellParseError::UnrepresentableAnsiScalar);
    }
    char::from_u32(code).ok_or(ShellParseError::InvalidAnsiEscape)
}

pub(super) fn zsh_modified(
    text: &[char],
    index: usize,
) -> Result<(String, usize), ShellParseError> {
    let mut modifiers = Vec::new();
    let mut position = index;
    let (mut value, end) = loop {
        let kind = text[position + 1];
        modifiers.push(kind);
        let target = position + 2 + usize::from(text.get(position + 2) == Some(&'-'));
        match text.get(target) {
            None | Some('\'') => break (String::new(), target),
            Some('\\') if target + 1 < text.len() => {
                if matches!(text[target + 1], 'C' | 'M') {
                    position = target;
                } else {
                    break decode_ansi_c_escape(text, target, ShellDialect::Zsh)?;
                }
            }
            Some(ch) => break (ch.to_string(), target + 1),
        }
    };
    if let Some(first) = value.chars().next() {
        let mut ch = first;
        for kind in modifiers.into_iter().rev() {
            let code = match (kind, ch) {
                ('M', ch) => u32::from(ch) | 0x80,
                (_, '?') => 0x7f,
                (_, ch) => u32::from(ch) & 0x9f,
            };
            ch = scalar(code)?;
        }
        value.replace_range(..first.len_utf8(), &ch.to_string());
    }
    Ok((value, end))
}

pub(super) fn decode_ansi_c_escape(
    text: &[char],
    index: usize,
    dialect: ShellDialect,
) -> Result<(String, usize), ShellParseError> {
    let kind = text.get(index + 1).copied();
    let simple = match kind {
        Some('a') => Some('\u{7}'),
        Some('b') => Some('\u{8}'),
        Some('e' | 'E') => Some('\u{1b}'),
        Some('f') => Some('\u{c}'),
        Some('n') => Some('\n'),
        Some('r') => Some('\r'),
        Some('t') => Some('\t'),
        Some('v') => Some('\u{b}'),
        Some(ch @ ('\\' | '\'' | '"' | '?')) => Some(ch),
        _ => None,
    };
    if let Some(ch) = simple {
        return Ok((ch.to_string(), index + 2));
    }
    if kind.is_some_and(|ch| OCTAL.contains(ch)) {
        let start = index + 1;
        let end = digits(text, start, OCTAL, 3);
        let code = text[start..end]
            .iter()
            .fold(0, |n, ch| n * 8 + u32::from(*ch) - 48);
        return Ok((scalar(code & 0xff)?.to_string(), end));
    }
    let width = match kind {
        Some('x') => 2,
        Some('u') => 4,
        Some('U') => 8,
        _ => 0,
    };
    if width > 0 {
        let start = index + 2;
        let end = digits(text, start, HEX, width);
        if end > start {
            let code = text[start..end]
                .iter()
                .fold(0, |n, ch| n * 16 + ch.to_digit(16).unwrap_or(0));
            if code <= 0x10ffff {
                return Ok((scalar(code)?.to_string(), end));
            }
        } else if dialect == ShellDialect::Zsh {
            return Ok(("\0".into(), end));
        }
    }
    if dialect == ShellDialect::Zsh {
        if matches!(kind, Some('C' | 'M')) {
            return zsh_modified(text, index);
        }
        return Ok((kind.into_iter().collect(), index + 2));
    }
    if kind == Some('c') {
        return match text.get(index + 2) {
            None | Some('\'') => Ok(("\\".into(), index + 2)),
            Some('\\') => Ok((
                std::iter::once('\u{1c}')
                    .chain(text.get(index + 3).copied())
                    .collect(),
                index + 4,
            )),
            Some('?') => Ok(("\u{7f}".into(), index + 3)),
            Some(ch) => Ok((scalar(u32::from(*ch) & 0x1f)?.to_string(), index + 3)),
        };
    }
    Ok((text.iter().skip(index).take(2).collect(), index + 2))
}

pub(super) fn opens_ansi_c_quote(text: &[char], index: usize) -> Result<bool, ShellParseError> {
    if !text
        .get(index..)
        .is_some_and(|rest| rest.starts_with(&['$', '\'']))
    {
        return Ok(false);
    }
    let start = index
        - text[..index]
            .iter()
            .rev()
            .take_while(|&&ch| ch == '$')
            .count();
    let escaped = text[..start]
        .iter()
        .rev()
        .take_while(|&&ch| ch == '\\')
        .count()
        % 2;
    let dollars = index - start + 1 - escaped;
    if dollars % 2 == 1 {
        return Ok(true);
    }
    if dollars != 0
        && text[index + 2..]
            .iter()
            .take_while(|&&ch| ch != '\'')
            .any(|&ch| ch == '\\')
    {
        return Err(ShellParseError::UnclosedQuoteOrEscape);
    }
    Ok(false)
}
