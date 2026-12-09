//! Python's end anchors in a user pattern. Outside multiline mode, Python's `$` matches at the
//! end of the subject or before a final newline, and `\Z` only at the very end. Both native
//! engines read `$` as the very end and lack Python's `\Z`, so `compile()` rewrites them first.
//!
//! When every top-level branch ends in a top-level `$` and the pattern has no other `$`, those
//! anchors become one trailing `(\n)?\z` group around the whole pattern, which the compiled
//! pattern hides, so the linear engine still serves it. Any other `$` becomes the lookahead
//! `(?=\n?\z)`, which only the fallback engine accepts.
//! A `$` inside a class, after an escape, in a comment or under the multiline flag is left as
//! Python reads it.

use std::borrow::Cow;

use super::after_unescaped;

const LOOKAHEAD_END: &str = r"(?=\n?\z)";
const STRICT_END: &str = r"\z";
const HIDDEN_FINAL_NEWLINE: &str = r")(\n)?\z";

/// A pattern with Python's end anchors spelled for the native engines.
pub(super) struct Anchored<'a> {
    pub(super) pattern: Cow<'a, str>,
    /// The pattern's last group is the hidden final newline of a trailing `$`.
    pub(super) final_newline: bool,
}

#[derive(Clone, Copy, Default)]
struct Flags {
    multiline: bool,
    verbose: bool,
}

#[derive(Clone, Copy)]
enum Edit {
    /// A `$` end anchor at this byte, and whether it sits at top level.
    End { at: usize, top_level: bool },
    /// A `\Z` at this byte.
    StrictEnd(usize),
}

impl Edit {
    fn at(self) -> usize {
        match self {
            Self::End { at, .. } | Self::StrictEnd(at) => at,
        }
    }
}

pub(super) fn python_anchors(pattern: &str) -> Anchored<'_> {
    let (edits, branch_ends) = scan(pattern.as_bytes());
    if edits.is_empty() {
        return Anchored {
            pattern: Cow::Borrowed(pattern),
            final_newline: false,
        };
    }
    let mut ends = edits.iter().filter_map(|edit| match *edit {
        Edit::End { at, top_level } => Some((at, top_level)),
        Edit::StrictEnd(_) => None,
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
    for edit in edits {
        rewritten.push_str(&pattern[copied..edit.at()]);
        match edit {
            Edit::End { .. } if final_newline => {}
            Edit::End { .. } => rewritten.push_str(LOOKAHEAD_END),
            Edit::StrictEnd(_) => rewritten.push_str(STRICT_END),
        }
        copied = edit.at()
            + match edit {
                Edit::End { .. } => 1,
                Edit::StrictEnd(_) => 2,
            };
    }
    rewritten.push_str(&pattern[copied..]);
    if final_newline {
        rewritten.push_str(HIDDEN_FINAL_NEWLINE);
    }
    Anchored {
        pattern: Cow::Owned(rewritten),
        final_newline,
    }
}

/// The end anchors of `pattern` in order, and where each top-level branch ends: at each
/// top-level `|`, then at the end of the pattern.
fn scan(pattern: &[u8]) -> (Vec<Edit>, Vec<usize>) {
    let mut edits = Vec::new();
    let mut branch_ends = Vec::new();
    let mut scopes = vec![Flags::default()];
    let mut rest = pattern;
    while let Some((&byte, tail)) = rest.split_first() {
        let at = pattern.len() - rest.len();
        let flags = *scopes.last().unwrap_or(&Flags::default());
        rest = match (byte, tail) {
            (b'\\', [b'Z', rest @ ..]) => {
                edits.push(Edit::StrictEnd(at));
                rest
            }
            (b'\\', [_, rest @ ..]) => rest,
            (b'[', tail) => {
                let tail = tail.strip_prefix(b"^").unwrap_or(tail);
                let tail = tail.strip_prefix(b"]").unwrap_or(tail);
                after_unescaped(tail, b']')
            }
            (b'(', [b'?', b'#', comment @ ..]) => after_unescaped(comment, b')'),
            (b'(', [b'?', group @ ..]) => match flag_group(group, flags) {
                Some((next, true, rest)) => {
                    scopes.push(next);
                    rest
                }
                Some((next, false, rest)) => {
                    if let Some(scope) = scopes.last_mut() {
                        *scope = next;
                    }
                    rest
                }
                None => {
                    scopes.push(flags);
                    tail
                }
            },
            (b'(', tail) => {
                scopes.push(flags);
                tail
            }
            (b')', tail) => {
                if scopes.len() > 1 {
                    scopes.pop();
                }
                tail
            }
            (b'|', tail) => {
                if scopes.len() == 1 {
                    branch_ends.push(at);
                }
                tail
            }
            (b'#', tail) if flags.verbose => tail
                .iter()
                .position(|&byte| byte == b'\n')
                .map_or(&[][..], |end| &tail[end + 1..]),
            (b'$', tail) if !flags.multiline => {
                edits.push(Edit::End {
                    at,
                    top_level: scopes.len() == 1,
                });
                tail
            }
            (_, tail) => tail,
        };
    }
    branch_ends.push(pattern.len());
    (edits, branch_ends)
}

/// An inline flag group after `(?`: its flags, whether they scope a group (`(?m:`) rather than
/// the enclosing one (`(?m)`), and the text after it. `None` for any other group.
fn flag_group(group: &[u8], flags: Flags) -> Option<(Flags, bool, &[u8])> {
    let mut next = flags;
    let mut enable = true;
    for (index, &byte) in group.iter().enumerate() {
        match byte {
            b'-' if enable => enable = false,
            b'm' => next.multiline = enable,
            b'x' => next.verbose = enable,
            b'a' | b'i' | b'L' | b's' | b'u' => {}
            b':' => return Some((next, true, &group[index + 1..])),
            b')' => return Some((next, false, &group[index + 1..])),
            _ => return None,
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::python_anchors;

    fn rewritten(pattern: &str) -> (String, bool) {
        let anchored = python_anchors(pattern);
        (anchored.pattern.into_owned(), anchored.final_newline)
    }

    #[test]
    fn trailing_top_level_end_hides_a_final_newline_group() {
        assert_eq!(
            rewritten("^git push$"),
            (r"(?:^git push)(\n)?\z".into(), true)
        );
        assert_eq!(rewritten("a|b$"), (r"a|b(?=\n?\z)".into(), false));
        assert_eq!(rewritten("^a$|^b$"), (r"(?:^a|^b)(\n)?\z".into(), true));
        assert_eq!(
            rewritten("a$b|c$"),
            (r"a(?=\n?\z)b|c(?=\n?\z)".into(), false)
        );
        assert_eq!(rewritten("(a$)"), (r"(a(?=\n?\z))".into(), false));
    }

    #[test]
    fn literal_and_multiline_dollars_stay() {
        for pattern in [
            r"a\$",
            "[$]",
            "[]$]",
            "(?m)a$",
            "(?m:a$)",
            "(?#$)a",
            "(?x)a # $\n",
        ] {
            assert_eq!(rewritten(pattern), (pattern.into(), false), "{pattern}");
        }
        assert_eq!(
            rewritten("(?m:a$)b$"),
            (r"(?:(?m:a$)b)(\n)?\z".into(), true)
        );
        assert_eq!(
            rewritten("(?m)(?-m:a$)"),
            (r"(?m)(?-m:a(?=\n?\z))".into(), false)
        );
    }

    #[test]
    fn python_strict_end_is_the_native_strict_end() {
        assert_eq!(rewritten(r"a\Z"), (r"a\z".into(), false));
        assert_eq!(rewritten(r"a\\Z"), (r"a\\Z".into(), false));
        assert_eq!(rewritten(r"[\Z]"), (r"[\Z]".into(), false));
    }
}
