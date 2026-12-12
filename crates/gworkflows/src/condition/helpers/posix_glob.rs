//! `PurePosixPath(path).full_match(pattern)` (Python 3.13 `pathlib`, `glob.translate` with
//! `recursive=True, include_hidden=True`), case-sensitive, matched segment by segment.

#[cfg(test)]
#[path = "posix_glob/tests.rs"]
mod tests;

/// Whether the whole normalized `path` matches the normalized glob `pattern`.
pub fn full_match(path: &str, pattern: &str) -> bool {
    let path = normalized(path);
    let pattern = normalized(pattern);
    let path: Vec<&str> = path.split('/').collect();
    let pattern: Vec<&str> = pattern.split('/').collect();
    segments_match(&path, &pattern)
}

/// `str(PurePosixPath(text))`, with `.` read as the empty pattern string as `_pattern_str` does.
fn normalized(text: &str) -> String {
    let root = if text.starts_with("//") && !text.starts_with("///") {
        "//"
    } else if text.starts_with('/') {
        "/"
    } else {
        ""
    };
    let parts: Vec<&str> = text
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    format!("{root}{}", parts.join("/"))
}

/// Pattern segments against path segments; both come from splitting on `/`, so an absolute
/// path's leading empty segment must meet an empty pattern segment or a `**`.
fn segments_match(path: &[&str], pattern: &[&str]) -> bool {
    // reachable[i]: the first i path segments are consumed by the pattern segments seen so far.
    let mut reachable = vec![false; path.len() + 1];
    reachable[0] = true;
    let last = pattern.len() - 1;
    for (index, part) in pattern.iter().enumerate() {
        let mut next = vec![false; path.len() + 1];
        let recursive = *part == "**";
        if recursive && index < last && pattern[index + 1] == "**" {
            // `glob.translate` drops a `**` that another `**` follows.
            continue;
        }
        for start in (0..=path.len()).filter(|&start| reachable[start]) {
            if recursive && index == last {
                // `.*` after the separator: one or more remaining segments, any content.
                if start < path.len() {
                    next[path.len()] = true;
                }
            } else if recursive {
                // `(?:.+/)?`: nothing, or segments whose joined text is nonempty.
                next[start] = true;
                for end in start + 1..=path.len() {
                    if path[start..end].iter().any(|segment| !segment.is_empty()) || end - start > 1
                    {
                        next[end] = true;
                    }
                }
            } else if *part == "*" {
                if start < path.len() && !path[start].is_empty() {
                    next[start + 1] = true;
                }
            } else if start < path.len() && segment_match(path[start], part) {
                next[start + 1] = true;
            }
        }
        reachable = next;
    }
    reachable[path.len()]
}

enum Token {
    Star,
    Any,
    Class {
        negated: bool,
        items: Vec<(char, char)>,
    },
    Literal(char),
}

/// `fnmatch._translate` for one segment, matched without a regex engine.
pub(crate) fn segment_match(text: &str, pattern: &str) -> bool {
    let tokens = tokens(pattern);
    let text: Vec<char> = text.chars().collect();
    let mut reachable = vec![false; text.len() + 1];
    reachable[0] = true;
    for token in &tokens {
        let mut next = vec![false; text.len() + 1];
        for start in (0..=text.len()).filter(|&start| reachable[start]) {
            match token {
                Token::Star => next[start..].iter_mut().for_each(|slot| *slot = true),
                _ if start == text.len() => {}
                Token::Any => next[start + 1] = true,
                Token::Literal(c) => next[start + 1] |= text[start] == *c,
                Token::Class { negated, items } => {
                    let c = text[start];
                    let inside = items.iter().any(|(low, high)| (*low..=*high).contains(&c));
                    next[start + 1] |= inside != *negated;
                }
            }
        }
        reachable = next;
    }
    reachable[text.len()]
}

fn tokens(pattern: &str) -> Vec<Token> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        i += 1;
        match c {
            '*' => {
                if !matches!(tokens.last(), Some(Token::Star)) {
                    tokens.push(Token::Star);
                }
            }
            '?' => tokens.push(Token::Any),
            '[' => match class(&chars, i) {
                Some((token, end)) => {
                    tokens.push(token);
                    i = end;
                }
                None => tokens.push(Token::Literal('[')),
            },
            _ => tokens.push(Token::Literal(c)),
        }
    }
    tokens
}

/// A bracket expression starting after `[` at `start`: the token and the index after `]`, or
/// `None` when it never closes and `[` is literal.
fn class(chars: &[char], start: usize) -> Option<(Token, usize)> {
    let mut j = start;
    if chars.get(j) == Some(&'!') {
        j += 1;
    }
    if chars.get(j) == Some(&']') {
        j += 1;
    }
    let close = j + chars.get(j..)?.iter().position(|&c| c == ']')?;
    let body = &chars[start..close];
    let (negated, body) = match body.split_first() {
        Some((&'!', rest)) => (true, rest),
        _ => (false, body),
    };
    if body.is_empty() {
        // `[!]` matches any one character; `[]` never closes above, so an empty set is `(?!)`.
        let token = if negated {
            Token::Any
        } else {
            Token::Class {
                negated: false,
                items: Vec::new(),
            }
        };
        return Some((token, close + 1));
    }
    Some((
        Token::Class {
            negated,
            items: ranges(body),
        },
        close + 1,
    ))
}

/// The ranges of a class body: `a-z` is a range, an inverted range is dropped as `fnmatch`
/// drops it, and any other `-` is literal.
fn ranges(body: &[char]) -> Vec<(char, char)> {
    // Split into chunks at each `-` that can open a range, as `fnmatch._translate` does.
    let mut chunks: Vec<Vec<char>> = Vec::new();
    let mut from = 0;
    let mut k = 1;
    while let Some(offset) = body
        .get(k..)
        .and_then(|rest| rest.iter().position(|&c| c == '-'))
    {
        let dash = k + offset;
        chunks.push(body[from..dash].to_vec());
        from = dash + 1;
        k = dash + 3;
    }
    let tail = body[from..].to_vec();
    if tail.is_empty() {
        if let Some(last) = chunks.last_mut() {
            last.push('-');
        }
    } else {
        chunks.push(tail);
    }
    let mut index = chunks.len().saturating_sub(1);
    while index > 0 {
        let (left, right) = (&chunks[index - 1], &chunks[index]);
        if let (Some(&high), Some(&low)) = (left.last(), right.first())
            && high > low
        {
            let mut joined = left[..left.len() - 1].to_vec();
            joined.extend_from_slice(&right[1..]);
            chunks[index - 1] = joined;
            chunks.remove(index);
        }
        index -= 1;
    }
    let mut items = Vec::new();
    for (position, chunk) in chunks.iter().enumerate() {
        for (offset, &c) in chunk.iter().enumerate() {
            let joins_next = offset + 1 == chunk.len() && position + 1 < chunks.len();
            let joins_previous = offset == 0 && position > 0;
            if joins_previous {
                continue;
            }
            if joins_next {
                items.push((c, chunks[position + 1][0]));
            } else {
                items.push((c, c));
            }
        }
    }
    items
}
