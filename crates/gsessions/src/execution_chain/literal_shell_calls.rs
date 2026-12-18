use std::ops::Range;
use std::path::Path;
use std::sync::LazyLock;

use gobby_core::admission::is_py_space;
use regex::{Match, Regex};
use serde_json::{Map, Value};

use super::cell_shell_reach::{may_reach_shell, static_code};

static CALL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\btools\.exec_command[\s\x1c-\x1f]*\(").expect("valid literal call pattern")
});
static REPEATED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?:do|for|while|function)\b|=>|\.(?:forEach|map|reduce)[\s\x1c-\x1f]*\(")
        .expect("valid repeated call pattern")
});
static KEY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"\A("(?:\\.|[^"\\])*"|[$A-Za-z_][$\p{L}\p{N}_]*)[\s\x1c-\x1f]*:"#)
        .expect("valid literal key pattern")
});

pub fn literal_shell_calls(arguments: &Value) -> Option<Vec<Map<String, Value>>> {
    let calls = literal_exec_calls(arguments.as_str()?)?;
    if calls.len() > 1
        && calls.iter().any(|call| {
            !call
                .get("workdir")
                .and_then(Value::as_str)
                .is_some_and(|path| Path::new(path).is_absolute())
        })
    {
        return None;
    }
    Some(calls)
}

pub fn literal_exec_calls(source: &str) -> Option<Vec<Map<String, Value>>> {
    if may_reach_shell(&Value::from(
        CALL.replace_all(source, "tools.literal_shell(").as_ref(),
    )) {
        return None;
    }
    let code = static_code(source)?;
    let repeats = repeated_spans(&code)?;
    let mut calls = Vec::new();
    for call in CALL.find_iter(&code) {
        if repeats.iter().any(|range| range.contains(&call.start())) {
            return None;
        }
        let fields = literal_arguments(source[call.end()..].trim_start_matches(is_py_space))?;
        if fields.get("cmd")?.as_str()?.is_empty()
            || fields
                .get("workdir")
                .is_some_and(|value| value.as_str().is_none_or(str::is_empty))
        {
            return None;
        }
        calls.push(fields);
    }
    (!calls.is_empty()).then_some(calls)
}

fn literal_arguments(source: &str) -> Option<Map<String, Value>> {
    let mut source = source.strip_prefix('{')?.trim_start_matches(is_py_space);
    let mut fields = Map::new();
    while !source.starts_with('}') {
        let key_match = KEY.captures(source)?;
        let raw_key = key_match.get(1)?.as_str();
        let key = if raw_key.starts_with('"') {
            serde_json::from_str::<String>(raw_key).ok()?
        } else {
            raw_key.to_owned()
        };
        if fields.contains_key(&key) {
            return None;
        }
        source = source[key_match.get(0)?.end()..].trim_start_matches(is_py_space);
        let mut decoder = serde_json::Deserializer::from_str(source).into_iter::<Value>();
        fields.insert(key, decoder.next()?.ok()?);
        source = source[decoder.byte_offset()..].trim_start_matches(is_py_space);
        if let Some(remainder) = source.strip_prefix(',') {
            source = remainder.trim_start_matches(is_py_space);
        } else if !source.starts_with('}') {
            return None;
        }
    }
    source[1..]
        .trim_start_matches(is_py_space)
        .starts_with(')')
        .then_some(fields)
}

/// Spans that may run zero or many times: loop, callback and function bodies. A for-of
/// iterable runs once, so it is left out. None means a span could not be bounded.
pub(super) fn repeated_spans(code: &str) -> Option<Vec<Range<usize>>> {
    let mut spans = Vec::new();
    for matched in REPEATED.find_iter(code) {
        spans.extend(scope_spans(code, matched)?);
    }
    Some(spans)
}

fn scope_spans(code: &str, matched: Match<'_>) -> Option<Vec<Range<usize>>> {
    let start = matched.start();
    let end = match matched.as_str() {
        "=>" | "do" => body_end(code, matched.end())?,
        "function" => {
            let params = matched.end() + code[matched.end()..].find('(')?;
            let brace = skip_space(code, close(code, params)?);
            (code.as_bytes().get(brace) == Some(&b'{'))
                .then(|| close(code, brace))
                .flatten()?
        }
        caller if caller.starts_with('.') => close(code, matched.end() - 1)?,
        keyword => {
            let mut header = skip_space(code, matched.end());
            if code[header..].starts_with("await") {
                header = skip_space(code, header + "await".len());
            }
            if code.as_bytes().get(header) != Some(&b'(') {
                return None;
            }
            let header_end = close(code, header)?;
            let end = body_end(code, header_end)?;
            if keyword == "for"
                && let Some(separator) = for_of_separator(&code[header + 1..header_end - 1])
            {
                return Some(vec![start..header + 1 + separator, header_end..end]);
            }
            end
        }
    };
    let span = start..end;
    Some(vec![span])
}

/// The offset of a for-of header's last top-level `of`, or None to keep the header whole.
/// A top-level `;` (a classic for) or `in` keeps it whole. The real separator is at or
/// before the last top-level `of`, so the run-once iterable after it can only shrink.
fn for_of_separator(header: &str) -> Option<usize> {
    let mut depth = 0_usize;
    let mut separator = None;
    let mut word = None;
    for (index, character) in header.char_indices().chain([(header.len(), ' ')]) {
        if character == '$' || py_word(character) {
            word.get_or_insert(index);
            continue;
        }
        if let Some(begin) = word.take()
            && depth == 0
        {
            match &header[begin..index] {
                "in" => return None,
                "of" => separator = Some(begin),
                _ => {}
            }
        }
        match character {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth = depth.checked_sub(1)?,
            ';' if depth == 0 => return None,
            _ => {}
        }
    }
    separator
}

fn skip_space(code: &str, start: usize) -> usize {
    code.len() - code[start..].trim_start_matches(is_py_space).len()
}

fn body_end(code: &str, start: usize) -> Option<usize> {
    let body = skip_space(code, start);
    if code.as_bytes().get(body) == Some(&b'{') {
        close(code, body)
    } else {
        statement_end(code, body)
    }
}

fn matching_closer(byte: u8) -> Option<u8> {
    match byte {
        b'(' => Some(b')'),
        b'[' => Some(b']'),
        b'{' => Some(b'}'),
        _ => None,
    }
}

fn close(code: &str, start: usize) -> Option<usize> {
    let mut stack = Vec::new();
    for (offset, &byte) in code.as_bytes()[start..].iter().enumerate() {
        if let Some(expected) = matching_closer(byte) {
            stack.push(expected);
        } else if matches!(byte, b')' | b']' | b'}') {
            if stack.pop()? != byte {
                return None;
            }
            if stack.is_empty() {
                return Some(start + offset + 1);
            }
        }
    }
    None
}

fn statement_end(code: &str, start: usize) -> Option<usize> {
    let mut stack = Vec::new();
    for (offset, &byte) in code.as_bytes()[start..].iter().enumerate() {
        if let Some(expected) = matching_closer(byte) {
            stack.push(expected);
        } else if matches!(byte, b')' | b']' | b'}') {
            let Some(expected) = stack.pop() else {
                return Some(start + offset);
            };
            if expected != byte {
                return None;
            }
        } else if byte == b';' && stack.is_empty() {
            let end = start + offset + 1;
            if !starts_else(&code[skip_space(code, end)..]) {
                return Some(end);
            }
        }
    }
    Some(code.len())
}

pub(super) fn py_word(character: char) -> bool {
    character == '_'
        || character.is_numeric()
        || matches!(
            character.general_category_group(),
            unicode_properties::GeneralCategoryGroup::Letter
        )
}

fn starts_else(code: &str) -> bool {
    code.strip_prefix("else").is_some_and(|rest| {
        rest.chars()
            .next()
            .is_none_or(|character| character != '$' && !py_word(character))
    })
}

use unicode_properties::UnicodeGeneralCategory;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_call_pattern() {
        assert!(CALL.is_match("await tools.exec_command\u{85}("));
        assert!(!CALL.is_match("λtools.exec_command("));
    }

    #[test]
    fn repeated_pattern() {
        assert!(REPEATED.is_match("commands.map\n("));
        assert!(!REPEATED.is_match("elsewhere"));
    }

    #[test]
    fn key_pattern() {
        assert_eq!(
            literal_arguments("{aλ:42})").and_then(|fields| fields.get("aλ").cloned()),
            Some(Value::from(42))
        );
        assert!(literal_arguments("{[name]: 42})").is_none());
    }

    #[test]
    fn else_lookahead() {
        assert!(starts_else("else\n"));
        assert!(starts_else("else{"));
        assert!(!starts_else("elseλ"));
        assert!(!starts_else("else$"));
    }
}
