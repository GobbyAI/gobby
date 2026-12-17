//! Literal text the native reading sees a shell execute from its stdin or a process
//! substitution, beyond `_shell_input_scripts`.
//!
//! The command is prepared first, so a consumer is judged with the groups and process
//! substitutions it runs: `| tee >(sh)`, `> >(sh)`, `| (sh)`, `| if …; then sh; fi`,
//! `|& sh`, `sh < <(echo …)`, `source <(echo …)` and `bash -c sh <<< …`. A producer's
//! printf or `echo -e` output is decoded as well. A command this cannot read adds nothing;
//! the Python reading still stands for it. [`flow`] adds the text that reaches a shell
//! through a data flow.

mod flow;

use crate::normalize::commands::shell_command_name;
use crate::normalize::launch::{
    PROCESS_INPUT_MARKER, Reading, basename, indexed, native_piped_to_shell,
    process_output_to_shell, reads_stdin, segment_consumes, separator, shell_script,
    stream_consumes, unwrapped_words,
};
use crate::normalize::shell::{ShellDialect, ShellParseError, ShellToken, scan_shell_command};
use crate::normalize::syntax::providers::prepare;

use super::ECHO_FLAGS;

/// The scripts a shell runs from literal producers in `command`, as the native reading
/// sees them. A data flow this cannot follow to its end is an error, so callers fail closed.
pub(super) fn native_scripts(command: &str) -> Result<Vec<String>, ShellParseError> {
    let mut scripts = read_scripts(command).unwrap_or_default();
    for script in flow::flow_scripts(command)? {
        if !scripts.contains(&script) {
            scripts.push(script);
        }
    }
    Ok(scripts)
}

fn read_scripts(command: &str) -> Result<Vec<String>, ShellParseError> {
    let (prepared, expansions) = prepare(command, 0, false)?;
    let tokens = scan_shell_command(&prepared, ShellDialect::Bash)?.tokens;
    let mut scripts = Vec::new();
    let mut start = 0;
    for end in 0..=tokens.len() {
        if end < tokens.len() && !separator(&tokens[end]) {
            continue;
        }
        let segment = &tokens[start..end];
        start = end + 1;
        let words = unwrapped_words(segment);
        let Some(first) = words.first() else {
            continue;
        };
        if matches!(shell_command_name(first), "echo" | "printf")
            && !words.iter().any(|word| word.contains("__gobby_"))
            && (native_piped_to_shell(&tokens, end, &expansions)?
                || process_output_to_shell(segment, &words, &expansions, 0, Reading::Native)?)
        {
            scripts.extend(producer_scripts(&words));
        }
        let script = shell_script(&words, Reading::Native);
        let fed = reads_stdin(&words, Reading::Native)
            || match script {
                Some(script) => stream_consumes(&script, 1, Reading::Native)?,
                None => false,
            };
        if fed {
            scripts.extend(here_strings(segment));
        }
        for (index, token) in segment.iter().enumerate() {
            let Some(body) = indexed(&PROCESS_INPUT_MARKER, &token.value, &expansions) else {
                continue;
            };
            if input_fed(segment, &words, index, &expansions)? {
                scripts.extend(literal_producer_scripts(body)?);
            }
        }
    }
    Ok(scripts)
}

/// The here-string operands of a segment.
pub(super) fn here_strings(segment: &[ShellToken]) -> impl Iterator<Item = String> + '_ {
    segment
        .windows(2)
        .filter(|pair| {
            !pair[0].quoted
                && pair[0]
                    .value
                    .trim_start_matches(|ch: char| ch.is_ascii_digit())
                    == "<<<"
        })
        .map(|pair| pair[1].value.clone())
}

/// Whether the `<(…)` at `index` feeds a shell: as stdin through `<` or `0<`, or as the
/// first script operand of a shell, `source` or `.` (the shell half of
/// `_process_input_consumer`).
fn input_fed(
    segment: &[ShellToken],
    words: &[String],
    index: usize,
    expansions: &[String],
) -> Result<bool, ShellParseError> {
    let marker = &segment[index].value;
    if let Some(position) = words.iter().position(|word| word == marker) {
        let prefix = &words[..position];
        if (prefix.len() == 1 && matches!(basename(&prefix[0]), "source" | "."))
            || (reads_stdin(prefix, Reading::Native)
                && !reads_stdin(&words[..=position], Reading::Native))
        {
            return Ok(true);
        }
    }
    let redirect = index.checked_sub(1).map(|before| &segment[before]);
    if redirect.is_some_and(|token| !token.quoted && matches!(token.value.as_str(), "<" | "0<")) {
        return segment_consumes(segment, expansions, 0, Reading::Native);
    }
    Ok(false)
}

/// The scripts of a process substitution body that is one literal echo or printf
/// (`_literal_producer`), or none.
fn literal_producer_scripts(body: &str) -> Result<Vec<String>, ShellParseError> {
    let (prepared, _) = prepare(body, 1, false)?;
    let tokens = scan_shell_command(&prepared, ShellDialect::Bash)?.tokens;
    let words = unwrapped_words(&tokens);
    let literal = words
        .first()
        .is_some_and(|first| matches!(basename(first), "echo" | "printf"))
        && !tokens.iter().any(separator)
        && words
            .iter()
            .all(|word| !word.contains('$') && !word.contains("__gobby_"));
    Ok(if literal {
        producer_scripts(&words)
    } else {
        Vec::new()
    })
}

/// What an echo or printf producer writes: the raw text as `_shell_input_scripts` takes
/// it, then its decoded output when that differs.
fn producer_scripts(words: &[String]) -> Vec<String> {
    if shell_command_name(&words[0]) == "echo" {
        let mut cursor = 1;
        let mut escapes = false;
        while cursor < words.len() && ECHO_FLAGS.is_match(&words[cursor]) {
            for flag in words[cursor][1..].chars() {
                if matches!(flag, 'e' | 'E') {
                    escapes = flag == 'e';
                }
            }
            cursor += 1;
        }
        let text = words[cursor..].join(" ");
        let mut scripts = vec![text.clone()];
        if escapes {
            let (decoded, _) = decode(&text, true);
            if decoded != text {
                scripts.push(decoded);
            }
        }
        return scripts;
    }
    let mut scripts = words[1..].to_vec();
    if let Some(format) = words.get(1).filter(|format| !format.starts_with('-'))
        && let Some(formatted) = printf_text(format, &words[2..])
        && !scripts.contains(&formatted)
    {
        scripts.push(formatted);
    }
    scripts
}

/// Decode backslash escapes as `echo -e` (`echo`: `\0nnn` octal, `\c` stops output) or a
/// printf format (`\nnn` octal) does. The flag is whether `\c` stopped the output.
fn decode(text: &str, echo: bool) -> (String, bool) {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::new();
    let mut index = 0;
    while index < chars.len() {
        let ch = chars[index];
        if ch != '\\' || index + 1 >= chars.len() {
            out.push(ch);
            index += 1;
            continue;
        }
        let next = chars[index + 1];
        if let Some(control) = control_escape(next) {
            out.push(control);
            index += 2;
        } else if !echo && matches!(next, '"' | '\'' | '?') {
            out.push(next);
            index += 2;
        } else if echo && next == 'c' {
            return (out, true);
        } else if next == 'x' && chars.get(index + 2).is_some_and(char::is_ascii_hexdigit) {
            let digits = index + 2;
            let mut end = digits;
            while end < chars.len() && end < index + 4 && chars[end].is_ascii_hexdigit() {
                end += 1;
            }
            out.push(byte_char(&chars[digits..end], 16));
            index = end;
        } else if (echo && next == '0') || (!echo && next.is_digit(8)) {
            let digits = if echo { index + 2 } else { index + 1 };
            let mut end = digits;
            while end < chars.len() && end < digits + 3 && chars[end].is_digit(8) {
                end += 1;
            }
            out.push(byte_char(&chars[digits..end], 8));
            index = end;
        } else {
            out.push(ch);
            index += 1;
        }
    }
    (out, false)
}

fn control_escape(ch: char) -> Option<char> {
    Some(match ch {
        '\\' => '\\',
        'a' => '\u{7}',
        'b' => '\u{8}',
        'e' | 'E' => '\u{1b}',
        'f' => '\u{c}',
        'n' => '\n',
        'r' => '\r',
        't' => '\t',
        'v' => '\u{b}',
        _ => return None,
    })
}

/// The byte `digits` spell in `radix` (none is zero), as the character of that code point.
fn byte_char(digits: &[char], radix: u32) -> char {
    let value = digits.iter().fold(0u32, |value, digit| {
        value * radix + digit.to_digit(radix).unwrap_or(0)
    });
    char::from((value & 0xFF) as u8)
}

/// What `printf format args…` writes, reusing the format while arguments remain, or `None`
/// for a conversion other than `%s`, `%b` and `%%`.
fn printf_text(format: &str, args: &[String]) -> Option<String> {
    let chars: Vec<char> = format.chars().collect();
    let mut out = String::new();
    let mut args = args.iter();
    for _ in 0..=args.len() {
        let mut directives = 0;
        let mut index = 0;
        while index < chars.len() {
            let ch = chars[index];
            if ch == '\\' {
                let escape = index + 1;
                let mut end = escape + 1;
                let digit: fn(&char) -> bool = match chars.get(escape) {
                    Some('x') => char::is_ascii_hexdigit,
                    Some(next) if next.is_digit(8) => |ch| ch.is_digit(8),
                    _ => |_| false,
                };
                while end < chars.len() && end < escape + 3 && digit(&chars[end]) {
                    end += 1;
                }
                let span: String = chars[index..end.min(chars.len())].iter().collect();
                out.push_str(&decode(&span, false).0);
                index = end;
            } else if ch == '%' {
                match chars.get(index + 1) {
                    Some('%') => out.push('%'),
                    Some(spec @ ('s' | 'b')) => {
                        directives += 1;
                        let arg = args.next().map_or("", String::as_str);
                        if *spec == 'b' {
                            let (text, stop) = decode(arg, true);
                            out.push_str(&text);
                            if stop {
                                return Some(out);
                            }
                        } else {
                            out.push_str(arg);
                        }
                    }
                    _ => return None,
                }
                index += 2;
            } else {
                out.push(ch);
                index += 1;
            }
        }
        if args.as_slice().is_empty() || directives == 0 {
            break;
        }
    }
    Some(out)
}
