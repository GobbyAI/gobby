use std::borrow::Cow;
use std::sync::LazyLock;

use gobby_core::admission::is_py_space;
use regex::{Captures, Regex};
use serde_json::Value;

static PRIMITIVE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?:exec_command|write_stdin|exec|eval|Function|constructor|import|require|globalThis|Reflect|setTimeout|setInterval|setImmediate)\b")
        .expect("valid primitive pattern")
});
static TOOLS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\btools\b").expect("valid tools pattern"));
static STATIC_CALL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\btools(?:\.[$A-Za-z_][$\p{L}\p{N}_]*)+[\s\x1c-\x1f]*\(")
        .expect("valid static call pattern")
});
const LINE_TERMINATORS: [char; 4] = ['\n', '\r', '\u{2028}', '\u{2029}'];
static AMBIGUOUS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"[/\\"'`]"#).expect("valid ambiguous syntax pattern"));
static INERT_POLL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"\btools\.write_stdin[\s\x1c-\x1f]*\([\s\x1c-\x1f]*(\{(?:[^{}"]|"(?:\\.|[^"\\])*")*\})[\s\x1c-\x1f]*\)"#)
        .expect("valid write_stdin pattern")
});
static LITERAL_OBJECT: LazyLock<Regex> = LazyLock::new(|| {
    let pair = r#"(?:[A-Za-z_][\p{L}\p{N}_]*|\d+|"[^"\\]*")[\s\x1c-\x1f]*:[\s\x1c-\x1f]*(?:-?\d+(?:\.\d+)?|true|false|null|"(?:\\.|[^"\\])*")"#;
    Regex::new(&format!(
        r"\A\{{[\s\x1c-\x1f]*(?:{pair}(?:[\s\x1c-\x1f]*,[\s\x1c-\x1f]*{pair})*)?[\s\x1c-\x1f]*\}}\z"
    ))
    .expect("valid literal object pattern")
});
static CHARS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bchars\b").expect("valid chars pattern"));
static EMPTY_CHARS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?:\A|[{,])[\s\x1c-\x1f]*"?chars"?[\s\x1c-\x1f]*:[\s\x1c-\x1f]*""[\s\x1c-\x1f]*"#)
        .expect("valid empty chars pattern")
});
static SESSION_PAIR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?:\A|[{,])[\s\x1c-\x1f]*"?session_id"?[\s\x1c-\x1f]*:[\s\x1c-\x1f]*("[^"\\]*"|-?\d+)[\s\x1c-\x1f]*"#)
        .expect("valid session pair pattern")
});

pub fn may_reach_shell(arguments: &Value) -> bool {
    arguments
        .as_str()
        .is_none_or(|source| may_run(source, false, None))
}

pub(super) fn may_type_input(source: &str, owned_session: Option<&str>) -> bool {
    may_run(source, true, owned_session)
}

pub(super) fn sole_typed_session(source: &str, session: &str, owned_session: Option<&str>) -> bool {
    let Some(code) = static_code(source) else {
        return false;
    };
    let blanked = rewrite_code_writes(source, &code, |captures| {
        rewrite_poll(captures, Some(session), false).into_owned()
    });
    !may_type_input(&blanked, owned_session)
}

fn may_run(source: &str, allow_exec: bool, owned_session: Option<&str>) -> bool {
    let Some(original) = static_code(source) else {
        return true;
    };
    let blanked = rewrite_code_writes(source, &original, |captures| {
        rewrite_poll(captures, owned_session, true).into_owned()
    });
    let Some(code) = static_code(&blanked) else {
        return true;
    };
    PRIMITIVE
        .find_iter(&code)
        .any(|word| !allow_exec || word.as_str() != "exec_command")
        || TOOLS.find_iter(&code).count() != STATIC_CALL.find_iter(&code).count()
}

/// Rewrites only write_stdin calls that are code in `source`, never string or comment text.
/// `code` is `source` with inert text blanked. Text that only looks like a call can wrap a
/// live one, so a match that starts in blanked text is kept whole.
fn rewrite_code_writes<'a>(
    source: &'a str,
    code: &str,
    rewrite: impl Fn(&Captures<'_>) -> String,
) -> Cow<'a, str> {
    INERT_POLL.replace_all(source, |captures: &Captures<'_>| {
        let Some(matched) = captures.get(0) else {
            return String::new();
        };
        if code
            .as_bytes()
            .get(matched.start()..)
            .is_some_and(|rest| rest.starts_with(b"tools"))
        {
            rewrite(captures)
        } else {
            matched.as_str().to_owned()
        }
    })
}

fn rewrite_poll<'a>(
    captures: &Captures<'a>,
    session: Option<&str>,
    allow_poll: bool,
) -> Cow<'a, str> {
    let Some(body) = captures
        .get(1)
        .map(|body| body.as_str())
        .filter(|body| LITERAL_OBJECT.is_match(body))
    else {
        return Cow::Borrowed(captures.get(0).map_or("", |matched| matched.as_str()));
    };
    let chars = CHARS.find_iter(body).count();
    let empty = chars == 0
        || (chars == 1
            && EMPTY_CHARS
                .find_iter(body)
                .any(|matched| next_delimiter(body, matched.end())));
    let mut sessions = session_ids(body);
    let ours = session
        .is_some_and(|session| sessions.next() == Some(session) && sessions.next().is_none());
    if (allow_poll && empty) || ours {
        Cow::Borrowed("tools.idle_poll()")
    } else {
        Cow::Borrowed(captures.get(0).map_or("", |matched| matched.as_str()))
    }
}

fn session_ids(body: &str) -> impl Iterator<Item = &str> {
    SESSION_PAIR.captures_iter(body).filter_map(|captures| {
        let end = captures.get(0)?.end();
        next_delimiter(body, end)
            .then(|| captures.get(1).map(|id| id.as_str().trim_matches('"')))
            .flatten()
    })
}

fn next_delimiter(body: &str, end: usize) -> bool {
    matches!(body.as_bytes().get(end), Some(b',' | b'}'))
}

pub(super) fn static_code(source: &str) -> Option<String> {
    let mut masked = source.as_bytes().to_vec();
    let mut index = 0;
    let mut last = None;
    while index < source.len() {
        let rest = &source[index..];
        let character = rest.chars().next()?;
        let end = if rest.starts_with("//") {
            // JavaScript ends a line comment at any line terminator, not only LF.
            Some(index + rest.find(LINE_TERMINATORS).unwrap_or(rest.len()))
        } else if let Some(comment) = rest.strip_prefix("/*") {
            Some(index + 4 + comment.find("*/")?)
        } else if matches!(character, '\'' | '"' | '`') {
            let end = index + quoted_end(rest, character)?;
            if character == '`' && source[index..end].contains("${") {
                return None;
            }
            last = Some(character);
            Some(end)
        } else if character == '/' && last.is_some_and(|last| "(,=:[!&|?{;>".contains(last)) {
            last = Some(')');
            Some(index + regex_end(rest)?)
        } else {
            if !is_py_space(character) {
                last = Some(character);
            }
            None
        };
        if let Some(end) = end {
            for byte in &mut masked[index..end] {
                if *byte != b'\n' {
                    *byte = b' ';
                }
            }
            index = end;
        } else {
            index += character.len_utf8();
        }
    }
    let code = String::from_utf8(masked).ok()?;
    (!AMBIGUOUS.is_match(&code)).then_some(code)
}

fn quoted_end(source: &str, quote: char) -> Option<usize> {
    let mut chars = source.char_indices();
    chars.next();
    while let Some((offset, character)) = chars.next() {
        match character {
            '\\' => {
                chars.next()?;
            }
            '\n' if quote != '`' => return None,
            character if character == quote => return Some(offset + 1),
            _ => {}
        }
    }
    None
}

fn regex_end(source: &str) -> Option<usize> {
    let mut chars = source.char_indices();
    chars.next();
    let mut in_class = false;
    while let Some((offset, character)) = chars.next() {
        match character {
            '\n' => return None,
            '\\' => {
                if chars.next()?.1 == '\n' {
                    return None;
                }
            }
            '[' => in_class = true,
            ']' => in_class = false,
            '/' if !in_class => {
                return Some(
                    chars
                        .find(|(_, flag)| !flag.is_alphabetic())
                        .map_or(source.len(), |(end, _)| end.max(offset + 1)),
                );
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn primitive_word_boundary() {
        assert!(PRIMITIVE.is_match("eval\n"));
        assert!(!PRIMITIVE.is_match("λeval"));
    }

    #[test]
    fn tools_word_boundary() {
        assert!(TOOLS.is_match("tools\n"));
        assert!(!TOOLS.is_match("toolset"));
    }

    #[test]
    fn static_member_calls() {
        assert!(STATIC_CALL.is_match("tools.$nested.aλ\u{85}("));
        assert!(!STATIC_CALL.is_match("tools[x]("));
    }

    #[test]
    fn ambiguous_syntax() {
        assert!(AMBIGUOUS.is_match("number / other\n"));
        assert!(!AMBIGUOUS.is_match("number + λ"));
    }

    #[test]
    fn inert_poll_shape() {
        assert!(INERT_POLL.is_match(r#"tools.write_stdin({chars:"}", session_id:٣})"#));
        assert!(!INERT_POLL.is_match(r#"tools.write_stdin({args:{}})"#));
    }

    #[test]
    fn literal_poll_object() {
        assert!(LITERAL_OBJECT.is_match(r#"{"λ":"x",count:٣}"#));
        assert!(!LITERAL_OBJECT.is_match("{wait:f()}"));
    }

    #[test]
    fn chars_word_boundary() {
        assert!(CHARS.is_match("chars\n"));
        assert!(!CHARS.is_match("λchars"));
    }

    #[test]
    fn empty_chars_requires_following_delimiter() {
        let has_empty = |input| {
            EMPTY_CHARS
                .find_iter(input)
                .any(|matched| next_delimiter(input, matched.end()))
        };
        assert!(has_empty("{chars:\"\"\u{85}}"));
        assert!(!has_empty("{chars:\"\"\n"));
    }

    #[test]
    fn session_pair_requires_following_delimiter() {
        assert_eq!(
            session_ids("{session_id:٣\u{85}}").collect::<Vec<_>>(),
            ["٣"]
        );
        assert!(session_ids("{session_id:3x}").next().is_none());
    }
}
