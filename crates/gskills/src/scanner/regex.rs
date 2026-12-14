use fancy_regex::{Regex, RegexBuilder};

use super::ScanError;

const WORD: &str = r"\p{L}\p{Nd}\p{Nl}\p{No}_";
const SPACE: &str = r"\s\x1c-\x1f";
const BACKTRACK_LIMIT: usize = 100_000;

#[derive(Default)]
struct Flags {
    ignore_case: bool,
    multiline: bool,
    dot_all: bool,
}

pub(super) fn compile(mut pattern: &str, flags: &str) -> Result<Regex, ScanError> {
    let mut parsed = Flags::default();
    for flag in flags
        .split('|')
        .map(str::trim)
        .filter(|flag| !flag.is_empty())
    {
        match flag {
            "IGNORECASE" => parsed.ignore_case = true,
            "MULTILINE" => parsed.multiline = true,
            "DOTALL" => parsed.dot_all = true,
            _ => return Err(ScanError::Unavailable),
        }
    }
    // Python's unscoped inline flags may only appear at the start.
    while let Some(rest) = pattern.strip_prefix("(?") {
        let Some((inline, suffix)) = rest.split_once(')') else {
            break;
        };
        if inline.is_empty()
            || !inline
                .bytes()
                .all(|flag| matches!(flag, b'i' | b'm' | b's'))
        {
            break;
        }
        parsed.ignore_case |= inline.contains('i');
        parsed.multiline |= inline.contains('m');
        parsed.dot_all |= inline.contains('s');
        pattern = suffix;
    }

    let mut translated = String::with_capacity(pattern.len());
    for (enabled, flag) in [
        (parsed.ignore_case, "(?i)"),
        (parsed.multiline, "(?m)"),
        (parsed.dot_all, "(?s)"),
    ] {
        if enabled {
            translated.push_str(flag);
        }
    }
    let mut chars = pattern.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => escape(chars.next(), false, &mut translated)?,
            '[' => translate_class(&mut chars, parsed.ignore_case, &mut translated)?,
            '$' if !parsed.multiline => translated.push_str(r"(?=\n?\z)"),
            '(' if chars.peek() == Some(&'?') => {
                chars.next();
                // Scoped flags or extensions would need their own translation semantics.
                if !matches!(chars.peek(), Some(':' | '=' | '!' | '<')) {
                    return Err(ScanError::Unavailable);
                }
                translated.push_str("(?");
            }
            ch if parsed.ignore_case && !case_equivalents(ch).is_empty() => {
                translated.push('[');
                translated.push_str(case_equivalents(ch));
                translated.push(']');
            }
            ch => translated.push(ch),
        }
    }

    RegexBuilder::new(&translated)
        .backtrack_limit(BACKTRACK_LIMIT)
        .build()
        .map_err(|_| ScanError::Unavailable)
}

fn case_equivalents(ch: char) -> &'static str {
    match ch {
        'i' | 'I' | 'İ' | 'ı' => "iIİı",
        's' | 'S' | 'ſ' => "sSſ",
        'k' | 'K' | 'K' => "kKK",
        _ => "",
    }
}

fn escape(ch: Option<char>, in_class: bool, output: &mut String) -> Result<(), ScanError> {
    let ch = ch.ok_or(ScanError::Unavailable)?;
    match ch {
        's' | 'w' if in_class => output.push_str(if ch == 's' { SPACE } else { WORD }),
        's' | 'S' | 'w' | 'W' => {
            output.push('[');
            if ch.is_ascii_uppercase() {
                output.push('^');
            }
            output.push_str(if matches!(ch, 's' | 'S') { SPACE } else { WORD });
            output.push(']');
        }
        'b' if in_class => output.push_str(r"\x08"),
        'b' | 'B' if !in_class => {
            use std::fmt::Write;
            let (after, before) = if ch == 'b' { ("!", "=") } else { ("=", "!") };
            // Use the same character set as Python's \w on both sides.
            write!(
                output,
                "(?:(?<=[{WORD}])(?{after}[{WORD}])|(?<![{WORD}])(?{before}[{WORD}]))"
            )
            .map_err(|_| ScanError::Unavailable)?;
        }
        'Z' if !in_class => output.push_str(r"\z"),
        // Escaped ASCII letters are reserved in Python. Accept only escapes
        // with matching semantics in both engines.
        ch if ch.is_ascii_alphabetic()
            && !matches!(ch, 'A' | 'd' | 'D' | 'a' | 'f' | 'n' | 'r' | 't' | 'v') =>
        {
            return Err(ScanError::Unavailable);
        }
        ch if ch.is_ascii_digit() => return Err(ScanError::Unavailable),
        ch => {
            output.push('\\');
            output.push(ch);
        }
    }
    Ok(())
}

fn translate_class(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    ignore_case: bool,
    output: &mut String,
) -> Result<(), ScanError> {
    output.push('[');
    if chars.next_if_eq(&'^').is_some() {
        output.push('^');
    }
    if chars.next_if_eq(&']').is_some() {
        output.push_str(r"\]");
    }
    let mut extras = String::new();
    let mut previous = None;
    while let Some(ch) = chars.next() {
        match ch {
            ']' => {
                output.push_str(&extras);
                output.push(']');
                return Ok(());
            }
            '\\' => {
                escape(chars.next(), true, output)?;
                previous = None;
            }
            '-' if ignore_case => {
                output.push('-');
                if let (Some(start), Some(&end)) = (previous, chars.peek()) {
                    for (lower, upper) in [('i', 'I'), ('s', 'S'), ('k', 'K')] {
                        if (start..=end).contains(&lower) || (start..=end).contains(&upper) {
                            extras.push_str(case_equivalents(lower));
                        }
                    }
                }
                previous = None;
            }
            ch => {
                if ignore_case {
                    extras.push_str(case_equivalents(ch));
                }
                // Python classes treat these as literal characters. Avoid
                // Rust's nested and set-operation class syntax.
                if matches!(ch, '[' | '&' | '~' | '|') {
                    output.push('\\');
                }
                output.push(ch);
                previous = Some(ch);
            }
        }
    }
    Err(ScanError::Unavailable)
}
