//! Python `re` syntax spelled for the native engines. `compile()` rewrites a user pattern
//! wherever Python reads it differently from the regex crates:
//!
//! - End anchors. Outside multiline mode, Python's `$` matches at the end of the subject or
//!   before a final newline, and `\Z` only at the very end; both native engines read `$` as the
//!   very end and lack `\Z`. When every top-level branch ends in a top-level `$` and the pattern
//!   has no other `$`, those anchors become one trailing `(\n)?\z` group around the whole
//!   pattern, which the compiled pattern hides, so the linear engine still serves it. Any other
//!   `$` becomes the lookahead `(?=\n?\z)`, which only the fallback engine accepts.
//! - Whitespace. Python's `\s` also matches the separators `\x1c` to `\x1f`.
//! - ASCII scope. The regex crates have no `a` flag. Under it, `\w`, `\d`, `\s` and their
//!   complements become explicit ASCII classes, and `\b` and `\B` the ASCII boundaries.
//! - Case. Under IGNORECASE, Python treats `I`, `i`, `İ` and `ı` as one letter, while the regex
//!   crates pair only `I` with `i`. This is the only difference between the two case tables.
//!   Under IGNORECASE and the ASCII flag together, Python folds ASCII letters only, so there the
//!   regex crates' case folding is turned off and each ASCII letter is spelled with its pair.
//! - Class syntax. Inside a class Python reads `[`, `&&`, `~~` and `--` as literal characters,
//!   and a `-` as a range only between two items; the regex crates read nested classes, set
//!   operations and ranges there. Each class is rebuilt from Python's items with those
//!   characters escaped.
//! - Verbose whitespace. Python's verbose flag skips only ASCII whitespace, and never inside a
//!   class. The regex crates skip all Unicode whitespace, inside classes too.
//! - Word characters. Python's Unicode word set differs from the crates' (see `word`). `\w` and
//!   `\W` become Python's classes with case folding off. `\b`, `\B`, and a class holding `\w`
//!   or `\W` where IGNORECASE applies (the crates fold a class as a whole) have no exact
//!   linear spelling, so the pattern gets a second, exact form; the compiled pattern runs it
//!   only on a subject holding a code point the two word sets disagree on.
//!
//! A `$` or escape inside a comment, and the text of a group name, are left as Python reads them.

use std::borrow::Cow;

use super::after_unescaped;
use super::word::{BOUNDARY, NOT_BOUNDARY, NOT_WORD, NOT_WORD_CLASS, WORD, WORD_CLASS};

const LOOKAHEAD_END: &str = r"(?=\n?\z)";
const HIDDEN_FINAL_NEWLINE: &str = r")(\n)?\z";
/// Python's `\s` in Unicode mode, as one class body.
const UNICODE_SPACE: &str = r"\s\x1C-\x1F";
/// Python's `\s` under the ASCII flag, as one class body.
const ASCII_SPACE: &str = r"\t\n\x0B\x0C\r\x20";
const ASCII_WORD: &str = "0-9A-Za-z_";
const ASCII_DIGIT: &str = "0-9";
/// The letters Python's IGNORECASE folds together, beyond the regex crates' `I` and `i`.
const DOTTED_I: [char; 4] = ['I', 'i', '\u{130}', '\u{131}'];
const ANY_DOTTED_I: &str = "[Ii\u{130}\u{131}]";
/// Characters Python reads literally inside a class, where the regex crates read nested
/// classes, set operations, ranges or negation.
const CLASS_SYNTAX: [char; 6] = ['[', ']', '-', '&', '~', '^'];
/// The whitespace Python's verbose flag skips outside a class.
const VERBOSE_SKIPPED: [char; 6] = [' ', '\t', '\n', '\r', '\x0B', '\x0C'];

/// A pattern spelled for the native engines.
pub(super) struct Translated<'a> {
    pub(super) pattern: Cow<'a, str>,
    /// The form that reads every word test as Python does, when `pattern` reads one natively.
    pub(super) exact: Option<Cow<'a, str>>,
    /// The pattern's last group is the hidden final newline of a trailing `$`.
    pub(super) final_newline: bool,
    /// A backreference sits where IGNORECASE applies, which the native engines cannot read
    /// as Python does.
    pub(super) case_insensitive_backreference: bool,
}

#[derive(Clone, Copy, Default)]
struct Flags {
    multiline: bool,
    verbose: bool,
    ignore_case: bool,
    ascii: bool,
}

enum Edit {
    /// A `$` end anchor at this byte, and whether it sits at top level.
    End { at: usize, top_level: bool },
    /// Native text for the `len` bytes of Python syntax at `at`.
    Replace {
        at: usize,
        len: usize,
        text: Cow<'static, str>,
    },
}

impl Edit {
    fn at(&self) -> usize {
        match self {
            Self::End { at, .. } | Self::Replace { at, .. } => *at,
        }
    }
}

pub(super) fn translate(pattern: &str) -> Translated<'_> {
    let native = scan(pattern, false);
    let case_insensitive_backreference = native.case_insensitive_backreference;
    let exact = native.dual.then(|| rewrite(pattern, scan(pattern, true)).0);
    let (pattern, final_newline) = rewrite(pattern, native);
    Translated {
        pattern,
        exact,
        final_newline,
        case_insensitive_backreference,
    }
}

/// `pattern` with the edits of `scan` applied, and whether it ends in a hidden final newline
/// group.
fn rewrite(pattern: &str, scan: Scan) -> (Cow<'_, str>, bool) {
    let Scan {
        edits, branch_ends, ..
    } = scan;
    if edits.is_empty() {
        return (Cow::Borrowed(pattern), false);
    }
    let mut ends = edits.iter().filter_map(|edit| match *edit {
        Edit::End { at, top_level } => Some((at, top_level)),
        Edit::Replace { .. } => None,
    });
    // Each top-level branch, in order, ends in its own top-level `$`, and no other `$` exists.
    let final_newline = branch_ends.iter().all(|&branch_end| {
        ends.next()
            .is_some_and(|(at, top_level)| top_level && at + 1 == branch_end)
    }) && ends.next().is_none();
    let mut rewritten = String::with_capacity(pattern.len() + 16);
    if final_newline {
        rewritten.push_str("(?:");
    }
    let mut copied = 0;
    for edit in &edits {
        rewritten.push_str(&pattern[copied..edit.at()]);
        copied = edit.at()
            + match edit {
                Edit::End { .. } => {
                    if !final_newline {
                        rewritten.push_str(LOOKAHEAD_END);
                    }
                    1
                }
                Edit::Replace { len, text, .. } => {
                    rewritten.push_str(text);
                    *len
                }
            };
    }
    rewritten.push_str(&pattern[copied..]);
    if final_newline {
        rewritten.push_str(HIDDEN_FINAL_NEWLINE);
    }
    (Cow::Owned(rewritten), final_newline)
}

struct Scan {
    edits: Vec<Edit>,
    /// Where each top-level branch ends: at each top-level `|`, then at the end of the pattern.
    branch_ends: Vec<usize>,
    case_insensitive_backreference: bool,
    /// A word test reads natively here and exactly only in the other form (see `word`).
    dual: bool,
}

/// The edits of `pattern` in order, its top-level branch ends, whether a backreference sits
/// where IGNORECASE applies, and whether a word test has a separate exact form. `exact` spells
/// those word tests exactly, for the fallback engine.
fn scan(pattern: &str, exact: bool) -> Scan {
    let bytes = pattern.as_bytes();
    let after = |tail: &[u8]| bytes.len() - tail.len();
    let mut edits = Vec::new();
    let mut branch_ends = Vec::new();
    let mut case_insensitive_backreference = false;
    let mut dual = false;
    let mut scopes = vec![Flags::default()];
    let mut at = 0;
    while let Some(c) = pattern[at..].chars().next() {
        let flags = *scopes.last().unwrap_or(&Flags::default());
        let next = at + c.len_utf8();
        at = match (c, &bytes[next..]) {
            ('\\', tail) => {
                case_insensitive_backreference |= flags.ignore_case && backreference(tail);
                dual |= !flags.ascii && matches!(tail.first(), Some(b'b' | b'B'));
                let (len, text) = escape(&pattern[at..], flags, exact);
                if let Some(text) = text {
                    edits.push(Edit::Replace { at, len, text });
                }
                at + len
            }
            ('[', _) => {
                let (len, text, word_dual) = class(&pattern[at..], flags, exact);
                dual |= word_dual;
                if let Some(text) = text {
                    edits.push(Edit::Replace {
                        at,
                        len,
                        text: Cow::Owned(text),
                    });
                }
                at + len
            }
            ('(', [b'?', b'#', comment @ ..]) => after(after_unescaped(comment, b')')),
            ('(', [b'?', b'P', b'=', name @ ..]) => {
                case_insensitive_backreference |= flags.ignore_case;
                after(after_unescaped(name, b')'))
            }
            ('(', [b'?', b'P', b'<', name @ ..]) => {
                scopes.push(flags);
                after(after_unescaped(name, b'>'))
            }
            ('(', [b'?', group @ ..]) => match flag_group(group, flags) {
                Some(found) => {
                    if found.ascii || (found.names_case && found.flags.ascii) {
                        let head = &pattern[next + 1..next + 1 + found.len];
                        edits.push(Edit::Replace {
                            at,
                            len: 2 + found.len,
                            text: Cow::Owned(native_flags(head, &found)),
                        });
                    }
                    if found.scoped {
                        scopes.push(found.flags);
                    } else if let Some(scope) = scopes.last_mut() {
                        *scope = found.flags;
                    }
                    next + 1 + found.len
                }
                None => {
                    scopes.push(flags);
                    next
                }
            },
            ('(', _) => {
                scopes.push(flags);
                next
            }
            (')', _) => {
                if scopes.len() > 1 {
                    scopes.pop();
                }
                next
            }
            ('|', _) => {
                if scopes.len() == 1 {
                    branch_ends.push(at);
                }
                next
            }
            ('#', tail) if flags.verbose => tail
                .iter()
                .position(|&byte| byte == b'\n')
                .map_or(bytes.len(), |end| next + end + 1),
            ('$', _) if !flags.multiline => {
                edits.push(Edit::End {
                    at,
                    top_level: scopes.len() == 1,
                });
                next
            }
            (c, _) => {
                if let Some(text) = literal(c, flags, false) {
                    edits.push(Edit::Replace {
                        at,
                        len: c.len_utf8(),
                        text: Cow::Owned(text),
                    });
                }
                next
            }
        };
    }
    branch_ends.push(pattern.len());
    Scan {
        edits,
        branch_ends,
        case_insensitive_backreference,
        dual,
    }
}

/// Whether the escape whose text follows the `\` is a numbered backreference: Python reads
/// `\1`..`\99`, except three octal digits, which are a character (`sre_parse._escape`).
fn backreference(escaped: &[u8]) -> bool {
    match escaped {
        [b'0'..=b'7', b'0'..=b'7', b'0'..=b'7', ..] => false,
        [b'1'..=b'9', ..] => true,
        _ => false,
    }
}

/// Native text for a literal character outside an escape, if Python reads it differently.
fn literal(c: char, flags: Flags, in_class: bool) -> Option<String> {
    if flags.verbose && c.is_whitespace() && (in_class || !VERBOSE_SKIPPED.contains(&c)) {
        return Some(format!(r"\x{{{:X}}}", u32::from(c)));
    }
    if flags.verbose && in_class && c == '#' {
        return Some(r"\#".to_owned());
    }
    if in_class {
        return CLASS_SYNTAX.contains(&c).then(|| format!(r"\{c}"));
    }
    if folds_ascii_only(flags) && c.is_ascii_alphabetic() {
        return Some(ascii_pair(c));
    }
    (folds_dotted_i(flags) && DOTTED_I.contains(&c)).then(|| ANY_DOTTED_I.to_owned())
}

fn folds_dotted_i(flags: Flags) -> bool {
    flags.ignore_case && !flags.ascii
}

/// Python folds only ASCII letters here, so the native text turns the crates' folding off.
fn folds_ascii_only(flags: Flags) -> bool {
    flags.ignore_case && flags.ascii
}

/// An ASCII letter and its other case, as one class.
fn ascii_pair(c: char) -> String {
    format!("[{}{}]", c.to_ascii_lowercase(), c.to_ascii_uppercase())
}

/// The native text of a flag group that names the ASCII flag, or names IGNORECASE under it:
/// without `a`, and with the crates' `i` on only where Python folds beyond ASCII.
fn native_flags(head: &str, found: &FlagGroup) -> String {
    let (body, terminator) = head.split_at(head.len() - 1);
    let (mut on, mut off) = (String::new(), String::new());
    let mut enable = true;
    for flag in body.chars() {
        match flag {
            '-' => enable = false,
            'a' | 'i' => {}
            flag if enable => on.push(flag),
            flag => off.push(flag),
        }
    }
    if found.names_case || found.flags.ignore_case {
        if folds_dotted_i(found.flags) {
            on.push('i');
        } else {
            off.push('i');
        }
    }
    match (on.is_empty(), off.is_empty(), terminator) {
        (true, true, ")") => String::new(),
        (_, true, _) => format!("(?{on}{terminator}"),
        _ => format!("(?{on}-{off}{terminator}"),
    }
}

/// The byte length of the escape at the start of `text`, and its native text outside a class
/// if Python reads it differently. `exact` spells a Unicode word boundary as Python reads it.
fn escape(text: &str, flags: Flags, exact: bool) -> (usize, Option<Cow<'static, str>>) {
    let Some(c) = text[1..].chars().next() else {
        return (1, None);
    };
    let len = 1 + c.len_utf8();
    let replacement = match (c, flags.ascii) {
        ('Z', _) => r"\z",
        ('s', false) => r"[\s\x1C-\x1F]",
        ('S', false) => r"[^\s\x1C-\x1F]",
        ('s', true) => r"(?-i:[\t\n\x0B\x0C\r\x20])",
        ('S', true) => r"(?-i:[^\t\n\x0B\x0C\r\x20])",
        ('w', true) => "(?-i:[0-9A-Za-z_])",
        ('W', true) => "(?-i:[^0-9A-Za-z_])",
        ('d', true) => "(?-i:[0-9])",
        ('D', true) => "(?-i:[^0-9])",
        ('b', true) => r"(?-u:\b)",
        ('B', true) => r"(?-u:\B)",
        ('w', false) => WORD,
        ('W', false) => NOT_WORD,
        ('b', false) if exact => BOUNDARY,
        ('B', false) if exact => NOT_BOUNDARY,
        ('N', _) if text[len..].starts_with('{') => {
            return (len + after_brace(&text[len..]), None);
        }
        ('x' | 'u' | 'U', _) => {
            let digits = match c {
                'x' => 2,
                'u' => 4,
                _ => 8,
            };
            let hex = text.get(len..len + digits);
            let value = hex
                .filter(|hex| hex.bytes().all(|byte| byte.is_ascii_hexdigit()))
                .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                .and_then(char::from_u32);
            return match value {
                Some(value) if folds_dotted_i(flags) && DOTTED_I.contains(&value) => {
                    (len + digits, Some(Cow::Borrowed(ANY_DOTTED_I)))
                }
                Some(value) if folds_ascii_only(flags) && value.is_ascii_alphabetic() => {
                    (len + digits, Some(Cow::Owned(ascii_pair(value))))
                }
                Some(_) => (len + digits, None),
                None => (len, None),
            };
        }
        (c, _) if !c.is_ascii() && folds_dotted_i(flags) && DOTTED_I.contains(&c) => ANY_DOTTED_I,
        _ => return (len, None),
    };
    (len, Some(Cow::Borrowed(replacement)))
}

/// The byte length up to and including the `}` that closes the `{` at the start of `text`.
fn after_brace(text: &str) -> usize {
    text.find('}').map_or(text.len(), |end| end + 1)
}

/// Native text inside a class for the escape at the start of `text`, and its byte length.
fn class_escape(text: &str, flags: Flags) -> (usize, Cow<'_, str>) {
    let Some(c) = text[1..].chars().next() else {
        return (1, Cow::Borrowed(text));
    };
    let len = 1 + c.len_utf8();
    let replacement = match (c, flags.ascii) {
        ('s', false) => UNICODE_SPACE,
        ('S', false) => r"[^\s\x1C-\x1F]",
        ('s', true) => ASCII_SPACE,
        ('S', true) => r"[^\t\n\x0B\x0C\r\x20]",
        ('w', true) => ASCII_WORD,
        ('W', true) => "[^0-9A-Za-z_]",
        ('w', false) => WORD_CLASS,
        ('W', false) => NOT_WORD_CLASS,
        ('d', true) => ASCII_DIGIT,
        ('D', true) => "[^0-9]",
        _ => return (len, Cow::Borrowed(&text[..len])),
    };
    (len, Cow::Borrowed(replacement))
}

/// The byte length of the class at the start of `text`, its native text if Python reads it
/// differently, and whether it has a separate exact form, which `exact` spells. An unclosed
/// class runs to the end and is left for the engines to refuse.
///
/// Where IGNORECASE applies, the crates fold a class as a whole, so a `\w` or `\W` item would
/// gain or lose a character whose case partner is a word character (U+0345). The native form
/// keeps those items in the class; the exact form tests them apart, with folding off.
fn class(text: &str, flags: Flags, exact: bool) -> (usize, Option<String>, bool) {
    let mut head = 1;
    if text[head..].starts_with('^') {
        head += 1;
    }
    // Python's items in order: a `-` is a range only between two items, and every other
    // character is literal, so each is spelled for the crates' class syntax.
    let mut body = String::new();
    let mut words = String::new();
    let mut at = head;
    loop {
        if at > head && text[at..].starts_with(']') {
            break;
        }
        let Some((len, item)) = class_item(&text[at..], flags) else {
            return (text.len(), None, false);
        };
        let word =
            folds_dotted_i(flags) && matches!(&text.as_bytes()[at..], [b'\\', b'w' | b'W', ..]);
        at += len;
        let rest = &text[at..];
        let range = rest.starts_with('-') && !rest[1..].starts_with(']');
        if word && !range {
            words.push_str(&item);
            continue;
        }
        body.push_str(&item);
        if range {
            let Some((len, end)) = class_item(&rest[1..], flags) else {
                return (text.len(), None, false);
            };
            body.push('-');
            body.push_str(&end);
            at += 1 + len;
        }
    }
    let head_text = &text[..head];
    if words.is_empty() {
        return (
            at + 1,
            spelled(head_text, &body, &text[head..at], flags),
            false,
        );
    }
    let spell = |body: &str| {
        spelled(head_text, body, "", flags).unwrap_or_else(|| format!("{head_text}{body}]"))
    };
    let native = if !exact {
        spell(&format!("{body}{words}"))
    } else {
        let words = format!("(?-i:[{words}])");
        let rest = (!body.is_empty()).then(|| spell(&body));
        match (head, rest) {
            (1, Some(rest)) => format!("(?:{words}|{rest})"),
            (1, None) => words,
            (_, rest) => format!("(?:(?!{words}){})", rest.as_deref().unwrap_or("(?s:.)")),
        }
    };
    (at + 1, Some(native), true)
}

/// The native text of a class with this head and spelled body, if it differs from the
/// `original` body Python read.
fn spelled(head_text: &str, body: &str, original: &str, flags: Flags) -> Option<String> {
    let changed = body != original;
    let nested = format!("[{body}]");
    let folded = if folds_dotted_i(flags) {
        let holds = members(&format!("(?i:{nested})"), &DOTTED_I)
            .next()
            .is_some();
        holds.then(|| "\u{130}\u{131}".to_owned())
    } else if folds_ascii_only(flags) {
        let letters: Vec<char> = ('A'..='Z').chain('a'..='z').collect();
        let pairs: String = members(&nested, &letters)
            .map(|c| {
                if c.is_ascii_uppercase() {
                    c.to_ascii_lowercase()
                } else {
                    c.to_ascii_uppercase()
                }
            })
            .collect();
        (!pairs.is_empty()).then_some(pairs)
    } else {
        None
    };
    match folded {
        // The body nests as its own class, so the added letters never join one of its ranges.
        Some(added) => Some(format!("{head_text}{nested}{added}]")),
        None => changed.then(|| format!("{head_text}{body}]")),
    }
}

/// One Python class item at the start of `text`: its byte length and native text, or `None`
/// at the end of the pattern.
fn class_item(text: &str, flags: Flags) -> Option<(usize, Cow<'_, str>)> {
    let c = text.chars().next()?;
    if c == '\\' {
        return Some(class_escape(text, flags));
    }
    let native = literal(c, flags, true).map_or(Cow::Borrowed(&text[..c.len_utf8()]), Cow::Owned);
    Some((c.len_utf8(), native))
}

/// The characters of `candidates` that the class `class`, read by the linear engine, holds.
/// A class the engine refuses holds none; the whole pattern is then refused anyway.
fn members<'a>(class: &str, candidates: &'a [char]) -> impl Iterator<Item = char> + 'a {
    let class = regex::Regex::new(class).ok();
    candidates.iter().copied().filter(move |&c| {
        class
            .as_ref()
            .is_some_and(|class| class.is_match(c.encode_utf8(&mut [0; 4])))
    })
}

/// An inline flag group after `(?`.
struct FlagGroup {
    flags: Flags,
    /// The flags scope a group (`(?i:`) rather than the enclosing one (`(?i)`).
    scoped: bool,
    /// Whether the group names the ASCII flag, which the native engines lack.
    ascii: bool,
    /// Whether the group names IGNORECASE, on or off.
    names_case: bool,
    /// The byte length after `(?`, terminator included.
    len: usize,
}

fn flag_group(group: &[u8], flags: Flags) -> Option<FlagGroup> {
    let mut next = flags;
    let mut enable = true;
    let mut ascii = false;
    let mut names_case = false;
    for (index, &byte) in group.iter().enumerate() {
        match byte {
            b'-' if enable => enable = false,
            b'm' => next.multiline = enable,
            b'x' => next.verbose = enable,
            b'i' => {
                names_case = true;
                next.ignore_case = enable;
            }
            b'a' => {
                ascii = true;
                next.ascii = enable;
            }
            b'L' | b's' | b'u' => {}
            b':' | b')' => {
                return Some(FlagGroup {
                    flags: next,
                    scoped: byte == b':',
                    ascii,
                    names_case,
                    len: index + 1,
                });
            }
            _ => return None,
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use super::translate;
    use crate::matching::patterns::word::{
        BOUNDARY, NOT_BOUNDARY, NOT_WORD, NOT_WORD_CLASS, WORD, WORD_CLASS,
    };

    fn translated(pattern: &str) -> (String, bool) {
        let translated = translate(pattern);
        (translated.pattern.into_owned(), translated.final_newline)
    }

    #[test]
    fn trailing_top_level_end_hides_a_final_newline_group() {
        assert_eq!(
            translated("^git push$"),
            (r"(?:^git push)(\n)?\z".into(), true)
        );
        assert_eq!(translated("a|b$"), (r"a|b(?=\n?\z)".into(), false));
        assert_eq!(translated("^a$|^b$"), (r"(?:^a|^b)(\n)?\z".into(), true));
        assert_eq!(
            translated("a$b|c$"),
            (r"a(?=\n?\z)b|c(?=\n?\z)".into(), false)
        );
        assert_eq!(translated("(a$)"), (r"(a(?=\n?\z))".into(), false));
    }

    #[test]
    fn literal_and_multiline_dollars_stay() {
        for pattern in [r"a\$", "[$]", "(?m)a$", "(?m:a$)", "(?#$)a", "(?x)a # $\n"] {
            assert_eq!(translated(pattern), (pattern.into(), false), "{pattern}");
        }
        assert_eq!(translated("[]$]"), (r"[\]$]".into(), false));
        assert_eq!(
            translated("(?m:a$)b$"),
            (r"(?:(?m:a$)b)(\n)?\z".into(), true)
        );
        assert_eq!(
            translated("(?m)(?-m:a$)"),
            (r"(?m)(?-m:a(?=\n?\z))".into(), false)
        );
    }

    #[test]
    fn python_strict_end_is_the_native_strict_end() {
        assert_eq!(translated(r"a\Z"), (r"a\z".into(), false));
        assert_eq!(translated(r"a\\Z"), (r"a\\Z".into(), false));
        assert_eq!(translated(r"[\Z]"), (r"[\Z]".into(), false));
    }

    #[test]
    fn python_space_includes_the_separators() {
        assert_eq!(translated(r"a\sb").0, r"a[\s\x1C-\x1F]b");
        assert_eq!(translated(r"\S").0, r"[^\s\x1C-\x1F]");
        assert_eq!(translated(r"[\s,]").0, r"[\s\x1C-\x1F,]");
        assert_eq!(translated(r"[^\S]").0, r"[^[^\s\x1C-\x1F]]");
    }

    #[test]
    fn ascii_scope_spells_ascii_classes() {
        assert_eq!(
            translated(r"(?a:^\w+)$").0,
            r"(?:(?:^(?-i:[0-9A-Za-z_])+))(\n)?\z"
        );
        assert_eq!(translated(r"(?a)\d\b").0, r"(?-i:[0-9])(?-u:\b)");
        assert_eq!(translated(r"(?ai)[\s]").0, r"(?-i)[\t\n\x0B\x0C\r\x20]");
    }

    #[test]
    fn ascii_ignore_case_folds_ascii_letters_only() {
        assert_eq!(translated("(?ai)k\u{e9}").0, "(?-i)[kK]\u{e9}");
        assert_eq!(translated("(?i)(?a:k)s").0, "(?i)(?-i:[kK])s");
        assert_eq!(translated("(?a)(?i:s)").0, "(?-i:[sS])");
        assert_eq!(translated("(?ai)(?-i:k)").0, "(?-i)(?-i:k)");
        assert_eq!(translated(r"(?ai)\x4B").0, "(?-i)[kK]");
        assert_eq!(translated("(?ai)[a-c]").0, "(?-i)[[a-c]ABC]");
        assert_eq!(translated("(?ai)[^K-]").0, r"(?-i)[^[K\-]k]");
        assert_eq!(translated("(?ai)[^^]").0, r"(?-i)[^\^]");
        assert_eq!(translated("(?ai)[^^k]").0, r"(?-i)[^[\^k]K]");
        assert_eq!(translated("(?ai-x:[1])").0, "(?-xi:[1])");
    }

    #[test]
    fn ignore_case_folds_the_dotted_i_letters() {
        assert_eq!(translated("(?i)[a-z]").0, "(?i)[[a-z]\u{130}\u{131}]");
        assert_eq!(translated("(?i)[i-]").0, "(?i)[[i\\-]\u{130}\u{131}]");
        assert_eq!(translated("(?i)[^a-h]").0, "(?i)[^a-h]");
        assert_eq!(translated("(?i)pi").0, "(?i)p[Ii\u{130}\u{131}]");
        assert_eq!(translated(r"(?i)\x49").0, "(?i)[Ii\u{130}\u{131}]");
        assert_eq!(translated("(?i)(?P<id>x)(?P=id)").0, "(?i)(?P<id>x)(?P=id)");
        assert_eq!(translated("pi[i]").0, "pi[i]");
        assert_eq!(translated("(?ai)i").0, "(?-i)[iI]");
    }

    #[test]
    fn verbose_keeps_class_whitespace_and_unicode_spaces() {
        assert_eq!(translated("(?x)[ a]").0, r"(?x)[\x{20}a]");
        assert_eq!(translated("(?x)[#]").0, r"(?x)[\#]");
        assert_eq!(translated("(?x)a\u{a0}b").0, r"(?x)a\x{A0}b");
        assert_eq!(translated("(?x)a b").0, "(?x)a b");
    }

    #[test]
    fn class_syntax_python_reads_literally_is_escaped() {
        assert_eq!(translated("[[:digit:]]").0, r"[\[:digit:]]");
        assert_eq!(translated("[a&&b]").0, r"[a\&\&b]");
        assert_eq!(translated("[a~~b]").0, r"[a\~\~b]");
        assert_eq!(translated("[+--]").0, r"[+-\-]");
        assert_eq!(translated("[--a]").0, r"[\--a]");
        assert_eq!(translated("[a-z0-9_]").0, "[a-z0-9_]");
        assert_eq!(translated(r"[\]-a]").0, r"[\]-a]");
        assert_eq!(translated("[a").0, "[a");
    }

    #[test]
    fn backreferences_where_ignorecase_applies_are_flagged() {
        let folded = |pattern| translate(pattern).case_insensitive_backreference;
        assert!(folded(r"(?i)(a)\1"));
        assert!(folded(r"(?i)(?P<n>a)(?P=n)"));
        assert!(folded(r"(a)(?i:\1)"));
        assert!(folded(r"(?ai)(a)\1"));
        assert!(!folded(r"(a)\1"));
        assert!(!folded(r"(?i:(a))\1"));
        assert!(!folded(r"(?i)(a)(?-i:\1)"));
        // Three octal digits are a character, `\0` is octal, and a class escape is no reference.
        assert!(!folded(r"(?i)(a)\101"));
        assert!(!folded(r"(?i)\0"));
        assert!(!folded(r"(?i)(a)[\1]"));
    }

    #[test]
    fn unicode_word_tests_read_pythons_word_set() {
        let forms = |pattern| {
            let translated = translate(pattern);
            (
                translated.pattern.into_owned(),
                translated.exact.map(Cow::into_owned),
            )
        };
        assert_eq!(forms(r"\w\W"), (format!("{WORD}{NOT_WORD}"), None));
        assert_eq!(forms(r"[\w-]"), (format!(r"[{WORD_CLASS}\-]"), None));
        assert_eq!(forms(r"a\b"), (r"a\b".into(), Some(format!("a{BOUNDARY}"))));
        assert_eq!(
            forms(r"a\B"),
            (r"a\B".into(), Some(format!("a{NOT_BOUNDARY}")))
        );
        assert_eq!(
            forms(r"(?i)[\wk]"),
            (
                format!("(?i)[[k{WORD_CLASS}]\u{130}\u{131}]"),
                Some(format!("(?i)(?:(?-i:[{WORD_CLASS}])|[k])"))
            )
        );
        assert_eq!(
            forms(r"(?i)[^\W]"),
            (
                format!("(?i)[^{NOT_WORD_CLASS}]"),
                Some(format!("(?i)(?:(?!(?-i:[{NOT_WORD_CLASS}]))(?s:.))"))
            )
        );
    }
}
