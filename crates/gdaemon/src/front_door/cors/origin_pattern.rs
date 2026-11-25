//! An origin pattern as Python's `fnmatch.translate` turns it into the regular expression
//! that `CORSMiddleware` full-matches as `allow_origin_regex`.
//!
//! `*` matches any run of characters, newlines included, and `?` any one character.
//! `[...]` is a character class: a leading `!` negates it, `a-z` is a range, a `]` right
//! after the opening bracket (or after `!`) is a member, and a `[` with no closing bracket
//! is a literal. Every other character matches itself, case-sensitively. The match runs
//! over characters, the way Python matches the latin-1 decoded header value.

/// One compiled origin pattern.
#[derive(Clone, Debug)]
pub(super) struct OriginPattern {
    tokens: Vec<Token>,
}

#[derive(Clone, Debug)]
enum Token {
    /// Any run of characters, the empty run included.
    Star,
    /// Exactly one character the matcher accepts.
    One(Matcher),
}

#[derive(Clone, Debug)]
enum Matcher {
    Literal(char),
    /// `?`, or a negated empty class `[!]` once its bracket closes.
    Any,
    /// A class every range of which was empty.
    Never,
    Class {
        negated: bool,
        members: Vec<(char, char)>,
    },
}

impl Matcher {
    fn accepts(&self, character: char) -> bool {
        match self {
            Self::Literal(expected) => *expected == character,
            Self::Any => true,
            Self::Never => false,
            Self::Class { negated, members } => {
                members
                    .iter()
                    .any(|(low, high)| (*low..=*high).contains(&character))
                    != *negated
            }
        }
    }
}

/// A class body character as the translated class reads it: a member character, or the
/// unescaped `-` that joins two chunks into a range.
#[derive(Clone, Copy)]
enum ClassChar {
    Member(char),
    RangeDash,
}

impl OriginPattern {
    /// Translates `pattern` as `fnmatch.translate` does.
    pub(super) fn new(pattern: &str) -> Self {
        let pattern: Vec<char> = pattern.chars().collect();
        let mut tokens = Vec::new();
        let mut index = 0;
        while index < pattern.len() {
            let character = pattern[index];
            index += 1;
            match character {
                '*' => {
                    tokens.push(Token::Star);
                    while pattern.get(index) == Some(&'*') {
                        index += 1;
                    }
                }
                '?' => tokens.push(Token::One(Matcher::Any)),
                '[' => match class(&pattern, index) {
                    Some((matcher, next)) => {
                        tokens.push(Token::One(matcher));
                        index = next;
                    }
                    None => tokens.push(Token::One(Matcher::Literal('['))),
                },
                other => tokens.push(Token::One(Matcher::Literal(other))),
            }
        }
        Self { tokens }
    }

    /// Whether the whole of `origin` matches.
    pub(super) fn matches(&self, origin: &str) -> bool {
        let text: Vec<char> = origin.chars().collect();
        let (mut token, mut at) = (0, 0);
        // The last star seen, and the text position its run currently ends at.
        let mut resume: Option<(usize, usize)> = None;
        while at < text.len() {
            match self.tokens.get(token) {
                Some(Token::Star) => {
                    resume = Some((token, at));
                    token += 1;
                    continue;
                }
                Some(Token::One(matcher)) if matcher.accepts(text[at]) => {
                    token += 1;
                    at += 1;
                    continue;
                }
                _ => {}
            }
            let Some((star, end)) = resume else {
                return false;
            };
            resume = Some((star, end + 1));
            token = star + 1;
            at = end + 1;
        }
        self.tokens[token..]
            .iter()
            .all(|token| matches!(token, Token::Star))
    }
}

/// The class that opens just before `start`, and the index after its closing bracket.
/// None when the bracket never closes, so the `[` is a literal.
fn class(pattern: &[char], start: usize) -> Option<(Matcher, usize)> {
    let mut end = start;
    if pattern.get(end) == Some(&'!') {
        end += 1;
    }
    if pattern.get(end) == Some(&']') {
        end += 1;
    }
    while end < pattern.len() && pattern[end] != ']' {
        end += 1;
    }
    if end >= pattern.len() {
        return None;
    }
    let body = &pattern[start..end];
    let chunks = if body.contains(&'-') {
        range_chunks(pattern, start, end)
    } else {
        vec![body.to_vec()]
    };
    let next = end + 1;
    // The translated body's length: every chunk, and a dash between each two.
    let total: usize = chunks.iter().map(Vec::len).sum::<usize>() + chunks.len().saturating_sub(1);
    if total == 0 {
        return Some((Matcher::Never, next));
    }
    if chunks.len() == 1 && chunks[0] == ['!'] {
        return Some((Matcher::Any, next));
    }
    let mut body: Vec<ClassChar> = Vec::with_capacity(total);
    for (position, chunk) in chunks.iter().enumerate() {
        if position > 0 {
            body.push(ClassChar::RangeDash);
        }
        body.extend(chunk.iter().copied().map(ClassChar::Member));
    }
    let negated = matches!(body.first(), Some(ClassChar::Member('!')));
    if negated {
        body.remove(0);
    }
    Some((
        Matcher::Class {
            negated,
            members: members(&body),
        },
        next,
    ))
}

/// The chunks a class body with a `-` splits into: each `-` that can form a range splits
/// two chunks, and a range whose low end is above its high end is dropped, joining the
/// chunks around it.
fn range_chunks(pattern: &[char], start: usize, end: usize) -> Vec<Vec<char>> {
    let mut chunks: Vec<Vec<char>> = Vec::new();
    let mut from = start;
    let mut search = if pattern[from] == '!' {
        from + 2
    } else {
        from + 1
    };
    while let Some(dash) = (search..end).find(|&at| pattern[at] == '-') {
        chunks.push(pattern[from..dash].to_vec());
        from = dash + 1;
        search = dash + 3;
    }
    let last = pattern[from..end].to_vec();
    if !last.is_empty() {
        chunks.push(last);
    } else if let Some(previous) = chunks.last_mut() {
        previous.push('-');
    }
    for at in (1..chunks.len()).rev() {
        if let (Some(&low), Some(&high)) = (chunks[at - 1].last(), chunks[at].first())
            && low > high
        {
            let mut joined = chunks[at - 1][..chunks[at - 1].len() - 1].to_vec();
            joined.extend_from_slice(&chunks[at][1..]);
            chunks[at - 1] = joined;
            chunks.remove(at);
        }
    }
    chunks
}

/// The members of a class body, read as the regular-expression parser reads a set: a
/// character followed by a range dash and another character is a range, and a dash with
/// nothing after it is a member.
fn members(body: &[ClassChar]) -> Vec<(char, char)> {
    let member = |at: ClassChar| match at {
        ClassChar::Member(character) => character,
        ClassChar::RangeDash => '-',
    };
    let mut members = Vec::new();
    let mut at = 0;
    while at < body.len() {
        let low = member(body[at]);
        at += 1;
        if matches!(body.get(at), Some(ClassChar::RangeDash)) {
            at += 1;
            match body.get(at) {
                Some(&high) => {
                    members.push((low, member(high)));
                    at += 1;
                }
                None => {
                    members.push((low, low));
                    members.push(('-', '-'));
                }
            }
        } else {
            members.push((low, low));
        }
    }
    members
}

#[cfg(test)]
mod tests {
    use super::OriginPattern;

    /// Each row was checked against `re.fullmatch(fnmatch.translate(pattern), origin)` on
    /// Python 3.14.
    #[test]
    fn patterns_match_as_pythons_translated_regex() {
        let cases: [(&str, &str, bool); 26] = [
            // A bracketed IPv6 host is a class of its characters, not a literal.
            ("http://[::1]:*", "http://[::1]:5173", false),
            ("http://[::1]:*", "http://:]:5173", false),
            ("http://[::1]:*", "http://:::5173", true),
            ("http://h[0-9]*", "http://h7:80", true),
            ("http://h[0-9]*", "http://ha:80", false),
            ("http://h[!0-9]*", "http://ha", true),
            ("http://h[!0-9]*", "http://h7", false),
            ("http://h[*", "http://h[x", true),
            ("http://h[*", "http://hx", false),
            ("http://h[]x]*", "http://h]", true),
            ("http://h[]x]*", "http://hx1", true),
            ("http://h[z-a]*", "http://hz", false),
            ("http://h[!]*", "http://h!", false),
            ("http://h[!]*", "http://h[!]", true),
            ("http://h[a-]*", "http://h-", true),
            ("http://h[a-]*", "http://ha", true),
            ("http://h[a-c-e]*", "http://h-", true),
            ("http://h[a-c-e]*", "http://hd", false),
            ("http://h[a-c-e]*", "http://he", true),
            ("http://h[a-cx-z]*", "http://hy", true),
            ("http://h[a-cx-z]*", "http://hm", false),
            ("*a*b", "xaxxb", true),
            ("*a*b", "xbxa", false),
            ("a*\n", "ab\n", true),
            ("h*", "h\nx", true),
            ("h**?", "h", false),
        ];
        let observed: Vec<(&str, &str, bool)> = cases
            .iter()
            .map(|(pattern, origin, _)| {
                (
                    *pattern,
                    *origin,
                    OriginPattern::new(pattern).matches(origin),
                )
            })
            .collect();
        assert_eq!(observed, cases.to_vec());
    }
}
