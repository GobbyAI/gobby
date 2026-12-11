//! Python's `fnmatch.fnmatch`, for the offload exemption patterns: `*` and `?` cross `/` and
//! newlines, and sets follow `fnmatch._translate`'s rules (a leading `!` negates, an unclosed
//! `[` is literal, empty ranges are removed).
//!
//! `fnmatch.fnmatch` first passes the name and the pattern through `os.path.normcase`. On
//! POSIX that is the identity, so matching is case-sensitive. On Windows it turns `/` into
//! `\` and lowercases, so matching is case-insensitive there.

use std::borrow::Cow;

/// One element of a compiled pattern.
#[derive(Debug, Clone, PartialEq)]
enum Glob {
    /// `*`: any run of characters, `/` and newlines included.
    Star,
    /// `?`: any one character.
    One,
    /// A literal character.
    Literal(char),
    /// `[...]`: one character in (or, negated, not in) the inclusive ranges.
    Class {
        negated: bool,
        ranges: Vec<(char, char)>,
    },
    /// An empty set, which matches nothing.
    Never,
}

/// One character of a set's body after Python's chunking: a literal, or a range hyphen.
#[derive(Debug, Clone, Copy, PartialEq)]
enum SetChar {
    Literal(char),
    RangeHyphen,
}

/// Whether `name` matches `pattern` as `fnmatch.fnmatch(name, pattern)` answers on this
/// platform.
pub(super) fn fnmatch(name: &str, pattern: &str) -> bool {
    fnmatch_on(name, pattern, cfg!(windows))
}

/// Whether `name` matches `pattern` as `fnmatch.fnmatchcase(name, pattern)` answers: the
/// POSIX reading on every platform, with no case folding.
pub fn fnmatchcase(name: &str, pattern: &str) -> bool {
    fnmatch_on(name, pattern, false)
}

/// `os.path.normcase`: `ntpath.normcase` when `windows`, else `posixpath.normcase`.
fn normcase(text: &str, windows: bool) -> Cow<'_, str> {
    if windows {
        Cow::Owned(text.replace('/', "\\").to_lowercase())
    } else {
        Cow::Borrowed(text)
    }
}

/// `fnmatch.fnmatch` with `os.path.normcase` for Windows (`windows`) or POSIX.
fn fnmatch_on(name: &str, pattern: &str, windows: bool) -> bool {
    let globs = compile(&normcase(pattern, windows));
    let text: Vec<char> = normcase(name, windows).chars().collect();
    let (mut ti, mut gi) = (0, 0);
    let mut resume: Option<(usize, usize)> = None;
    while ti < text.len() {
        match globs.get(gi) {
            Some(Glob::Star) => {
                resume = Some((gi, ti));
                gi += 1;
                continue;
            }
            Some(glob) if matches_one(glob, text[ti]) => {
                ti += 1;
                gi += 1;
                continue;
            }
            _ => {}
        }
        match resume {
            Some((star, from)) => {
                gi = star + 1;
                ti = from + 1;
                resume = Some((star, from + 1));
            }
            None => return false,
        }
    }
    globs
        .get(gi..)
        .is_none_or(|rest| rest.iter().all(|glob| *glob == Glob::Star))
}

fn matches_one(glob: &Glob, character: char) -> bool {
    match glob {
        Glob::Star | Glob::Never => false,
        Glob::One => true,
        Glob::Literal(expected) => *expected == character,
        Glob::Class { negated, ranges } => {
            ranges
                .iter()
                .any(|(low, high)| (*low..=*high).contains(&character))
                != *negated
        }
    }
}

/// `fnmatch._translate`, compiled to [`Glob`]s instead of a regular expression.
fn compile(pattern: &str) -> Vec<Glob> {
    let pat: Vec<char> = pattern.chars().collect();
    let n = pat.len();
    let mut globs = Vec::new();
    let mut i = 0;
    while i < n {
        let c = pat[i];
        i += 1;
        match c {
            '*' => {
                if globs.last() != Some(&Glob::Star) {
                    globs.push(Glob::Star);
                }
            }
            '?' => globs.push(Glob::One),
            '[' => {
                let mut j = i;
                if j < n && pat[j] == '!' {
                    j += 1;
                }
                if j < n && pat[j] == ']' {
                    j += 1;
                }
                while j < n && pat[j] != ']' {
                    j += 1;
                }
                if j >= n {
                    globs.push(Glob::Literal('['));
                } else {
                    globs.push(compile_set(&pat, i, j));
                    i = j + 1;
                }
            }
            other => globs.push(Glob::Literal(other)),
        }
    }
    globs
}

/// The set `pat[start..end]` (between `[` and `]`), chunked on its range hyphens and with
/// its empty ranges removed as `fnmatch._translate` does.
fn compile_set(pat: &[char], start: usize, end: usize) -> Glob {
    let body = &pat[start..end];
    let stuff: Vec<SetChar> = if body.contains(&'-') {
        let mut chunks: Vec<Vec<char>> = Vec::new();
        let mut i = start;
        let mut k = if pat[start] == '!' {
            start + 2
        } else {
            start + 1
        };
        while let Some(found) = (k..end).find(|index| pat[*index] == '-') {
            chunks.push(pat[i..found].to_vec());
            i = found + 1;
            k = found + 3;
        }
        let chunk = pat[i..end].to_vec();
        match chunks.last_mut() {
            Some(last) if chunk.is_empty() => last.push('-'),
            _ => chunks.push(chunk),
        }
        // Remove empty ranges, as Python does before building its regular expression.
        for k in (1..chunks.len()).rev() {
            if let (Some(left), Some(right)) = (chunks[k - 1].last(), chunks[k].first())
                && left > right
            {
                let tail = chunks.remove(k);
                let left = &mut chunks[k - 1];
                left.pop();
                left.extend_from_slice(&tail[1..]);
            }
        }
        let mut joined = Vec::new();
        for (index, chunk) in chunks.iter().enumerate() {
            if index != 0 {
                joined.push(SetChar::RangeHyphen);
            }
            joined.extend(chunk.iter().map(|c| SetChar::Literal(*c)));
        }
        joined
    } else {
        body.iter().map(|c| SetChar::Literal(*c)).collect()
    };
    match stuff.as_slice() {
        [] => Glob::Never,
        [SetChar::Literal('!')] => Glob::One,
        [SetChar::Literal('!'), rest @ ..] => Glob::Class {
            negated: true,
            ranges: set_ranges(rest),
        },
        all => Glob::Class {
            negated: false,
            ranges: set_ranges(all),
        },
    }
}

/// A set body as the regular expression engine reads it: `a-b` is a range, anything
/// else one character.
fn set_ranges(stuff: &[SetChar]) -> Vec<(char, char)> {
    let mut ranges = Vec::new();
    let mut index = 0;
    while index < stuff.len() {
        let low = match stuff[index] {
            SetChar::Literal(c) => c,
            SetChar::RangeHyphen => '-',
        };
        if let (Some(SetChar::RangeHyphen), Some(SetChar::Literal(high))) =
            (stuff.get(index + 1), stuff.get(index + 2))
        {
            ranges.push((low, *high));
            index += 3;
        } else {
            ranges.push((low, low));
            index += 1;
        }
    }
    ranges
}

#[cfg(test)]
mod tests {
    use super::{fnmatch, fnmatch_on};

    #[test]
    fn posix_matching_is_case_sensitive() {
        assert!(fnmatch_on(
            "synthetic-server/get_item",
            "synthetic-server/get_*",
            false
        ));
        assert!(!fnmatch_on(
            "Synthetic-Server/Get_Item",
            "synthetic-server/get_*",
            false
        ));
        assert!(!fnmatch_on(
            "synthetic-server/get_item",
            "SYNTHETIC-SERVER/*",
            false
        ));
    }

    #[test]
    fn windows_matching_folds_case_and_slashes() {
        assert!(fnmatch_on(
            "Synthetic-Server/Get_Item",
            "synthetic-server/get_*",
            true
        ));
        assert!(fnmatch_on(
            "synthetic-server/get_item",
            "SYNTHETIC-SERVER\\*",
            true
        ));
        assert!(!fnmatch_on(
            "synthetic-server/list_items",
            "synthetic-server/get_*",
            true
        ));
    }

    #[test]
    fn the_platform_entry_follows_the_build_target() {
        assert_eq!(
            fnmatch("Synthetic-safe/small_tool", "synthetic-safe/small_*"),
            cfg!(windows)
        );
    }
}
