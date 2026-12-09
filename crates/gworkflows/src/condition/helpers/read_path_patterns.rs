//! Bounded read-pattern expansion (`read_path_patterns.py`): brace alternatives, filename
//! extglobs, shell dot matches and workspace-root reachability. Nothing here enumerates the
//! filesystem; a resolved prefix comes from the checkout seam.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::path::PathBuf;
use std::sync::LazyLock;

use regex::{Captures, Regex};

use super::paths::casefold;
use super::posix_glob::segment_match;
use crate::condition::HelperError;
use crate::normalize::paths::normpath;
use crate::seams::{CheckoutReadError, CheckoutReads, NodeCheckoutBackend};

#[cfg(test)]
#[path = "read_path_patterns/tests.rs"]
mod tests;

/// `_READ_EXPANSION_LIMIT`: the root word counts against the budget with its expansions.
const READ_EXPANSION_LIMIT: usize = 256;

/// `_BRACE_RANGE`, fullmatched: a numeric or letter range, with an optional numeric step.
static BRACE_RANGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:-?\d+\.\.-?\d+|[a-zA-Z]\.\.[a-zA-Z])(?:\.\.-?\d+)?$")
        .expect("brace range pattern compiles")
});

/// `READ_PATTERN`: a component holding a glob metacharacter.
static READ_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[*?\[]").expect("read pattern compiles"));

/// `EXTGLOB`: the opening of a `@(...)`, `+(...)`, `?(...)`, `!(...)` or `*(...)` group.
static EXTGLOB: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[@+?!*]\(").expect("extglob pattern compiles"));

/// `re.sub(r"\[.*\]", "*", pattern)`: a bracket class, greedy within one line.
static BRACKET_CLASS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[.*\]").expect("bracket class pattern compiles"));

/// `re.search(r"[|(]\.", part)`: a dot alternative inside an extglob group.
static DOT_ALTERNATIVE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[|(]\.").expect("dot alternative pattern compiles"));

/// `posixpath._varpattern` under `re.ASCII`: `$name`, or `${...}` with an optional close.
static VARIABLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\$([A-Za-z0-9_]+|\{[^}]*\}?)").expect("variable pattern compiles")
});

/// The hub process's environment, which `os.path.expandvars` and `os.path.expanduser` read.
/// Its values never reach `Debug` output.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct HostEnvironment {
    variables: BTreeMap<String, String>,
}

impl fmt::Debug for HostEnvironment {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("HostEnvironment")
            .field("variables", &self.variables.len())
            .finish()
    }
}

impl HostEnvironment {
    /// An environment holding exactly `variables`.
    pub fn new(variables: impl IntoIterator<Item = (String, String)>) -> Self {
        Self {
            variables: variables.into_iter().collect(),
        }
    }

    /// This process's environment. A name or value that is not UTF-8 is left out, so a
    /// reference to it stays unexpanded.
    pub fn from_process() -> Self {
        Self::new(std::env::vars_os().filter_map(|(name, value)| {
            Some((name.into_string().ok()?, value.into_string().ok()?))
        }))
    }

    /// `os.path.expandvars`: a known `$name` or `${name}` is replaced; anything else stays.
    pub fn expandvars(&self, path: &str) -> String {
        if !path.contains('$') {
            return path.to_owned();
        }
        VARIABLE
            .replace_all(path, |captures: &Captures<'_>| {
                let whole = &captures[0];
                let mut name = &captures[1];
                if let Some(braced) = name.strip_prefix('{') {
                    match braced.strip_suffix('}') {
                        Some(inner) => name = inner,
                        None => return whole.to_owned(),
                    }
                }
                self.variables
                    .get(name)
                    .cloned()
                    .unwrap_or_else(|| whole.to_owned())
            })
            .into_owned()
    }

    /// `posixpath.expanduser`: `~` from `HOME`, else the password database; `~user` from the
    /// password database. An unknown user or home leaves the path unchanged.
    pub fn expanduser(&self, path: &str) -> String {
        let Some(rest) = path.strip_prefix('~') else {
            return path.to_owned();
        };
        let split = rest.find('/').unwrap_or(rest.len());
        let (user, tail) = rest.split_at(split);
        let home = if user.is_empty() {
            match self.variables.get("HOME") {
                Some(home) => Some(home.clone()),
                None => account_home(None),
            }
        } else {
            account_home(Some(user))
        };
        let Some(home) = home else {
            return path.to_owned();
        };
        let expanded = format!("{}{tail}", home.trim_end_matches('/'));
        if expanded.is_empty() {
            "/".to_owned()
        } else {
            expanded
        }
    }

    /// `os.path.expandvars(os.path.expanduser(raw))`.
    pub fn expand(&self, raw: &str) -> String {
        self.expandvars(&self.expanduser(raw))
    }

    /// `os.environ.get(name)`.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.variables.get(name).map(String::as_str)
    }

    /// The character count [`Self::expandvars`] returns for `path`, computed without building it.
    pub fn expanded_length(&self, path: &str) -> usize {
        let mut length = path.chars().count();
        for captures in VARIABLE.captures_iter(path) {
            let mut name = &captures[1];
            if let Some(braced) = name.strip_prefix('{') {
                match braced.strip_suffix('}') {
                    Some(inner) => name = inner,
                    None => continue,
                }
            }
            if let Some(value) = self.variables.get(name) {
                length = length + value.chars().count() - captures[0].chars().count();
            }
        }
        length
    }
}

/// `pwd.getpwuid(os.getuid()).pw_dir`, or `pwd.getpwnam(user).pw_dir`.
#[cfg(unix)]
fn account_home(user: Option<&str>) -> Option<String> {
    use nix::unistd::{Uid, User};
    let entry = match user {
        None => User::from_uid(Uid::current()),
        Some(user) => User::from_name(user),
    };
    entry
        .ok()
        .flatten()?
        .dir
        .into_os_string()
        .into_string()
        .ok()
}

/// No password database: Python's `import pwd` fails and the path stays unchanged.
#[cfg(not(unix))]
fn account_home(_user: Option<&str>) -> Option<String> {
    None
}

/// `PurePosixPath(path).parts`: the root (`/`, or exactly `//`), then each non-empty,
/// non-`.` component.
pub fn py_parts(path: &str) -> Vec<String> {
    let root = if path.starts_with("//") && !path.starts_with("///") {
        Some("//")
    } else if path.starts_with('/') {
        Some("/")
    } else {
        None
    };
    root.into_iter()
        .chain(path.split('/').filter(|part| !matches!(*part, "" | ".")))
        .map(str::to_owned)
        .collect()
}

/// `str(PurePosixPath(*parts))` for parts that came from [`py_parts`]; `.` when empty.
pub fn py_join_parts(parts: &[String]) -> String {
    let joined = match parts.split_first() {
        Some((root, rest)) if root.starts_with('/') => format!("{root}{}", rest.join("/")),
        _ => parts.join("/"),
    };
    if joined.is_empty() {
        ".".to_owned()
    } else {
        joined
    }
}

/// Whether `part` holds a glob metacharacter (`READ_PATTERN.search`).
pub fn is_read_pattern(part: &str) -> bool {
    READ_PATTERN.is_match(part)
}

/// Whether `word` opens an extglob group (`EXTGLOB.search`).
pub fn has_extglob(word: &str) -> bool {
    EXTGLOB.is_match(word)
}

/// `brace_read_words`: expand comma alternatives one group per pass, last pushed first,
/// and approximate a range with `*`. A brace group that expands nothing stays literal.
/// `None` means the expansion budget was exceeded.
pub fn brace_read_words(raw: &str) -> Option<Vec<String>> {
    let mut pending = vec![raw.to_owned()];
    let mut expanded = Vec::new();
    let mut budget = READ_EXPANSION_LIMIT;
    while let Some(word) = pending.pop() {
        budget = budget.checked_sub(1)?;
        match first_expansion(&word) {
            Some((start, end, alternatives)) => {
                if pending.len() + alternatives.len() > budget {
                    return None;
                }
                let (head, tail) = (&word[..start], &word[end + 1..]);
                pending.extend(
                    alternatives
                        .iter()
                        .map(|choice| format!("{head}{choice}{tail}")),
                );
            }
            None => expanded.push(word),
        }
    }
    Some(expanded)
}

/// The first closing brace that closes an expandable group: its opening and closing byte
/// offsets and its alternatives. Every delimiter is ASCII, so byte offsets are char
/// boundaries.
fn first_expansion(word: &str) -> Option<(usize, usize, Vec<&str>)> {
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for (end, byte) in word.bytes().enumerate() {
        match byte {
            b'{' => groups.push(vec![end]),
            b',' => {
                if let Some(group) = groups.last_mut() {
                    group.push(end);
                }
            }
            b'}' => {
                let Some(mut bounds) = groups.pop() else {
                    continue;
                };
                let start = bounds[0];
                if bounds.len() > 1 {
                    bounds.push(end);
                    let choices = bounds
                        .windows(2)
                        .map(|pair| &word[pair[0] + 1..pair[1]])
                        .collect();
                    return Some((start, end, choices));
                }
                if BRACE_RANGE.is_match(&word[start + 1..end]) {
                    return Some((start, end, vec!["*"]));
                }
            }
            _ => {}
        }
    }
    None
}

/// `extglob_read_word`: replace each extglob group with `*`. A group that is unclosed or
/// holds `/` changes path structure, so the word is refused with `None`.
pub fn extglob_read_word(word: &str) -> Option<String> {
    let mut word = word.to_owned();
    while let Some(found) = EXTGLOB.find(&word) {
        let bytes = word.as_bytes();
        let mut depth = 1_i32;
        let mut end = found.end();
        while end < bytes.len() && depth != 0 {
            depth += i32::from(bytes[end] == b'(') - i32::from(bytes[end] == b')');
            end += 1;
        }
        if depth != 0 || word[found.end()..end].contains('/') {
            return None;
        }
        word = format!("{}*{}", &word[..found.start()], &word[end..]);
    }
    Some(word)
}

/// `resolve_read_target`: the resolved pattern and the index of its first pattern
/// component, which follows the resolved literal prefix. A word holding no pattern resolves
/// whole with no index. `None` when the seam resolves nothing.
pub fn resolve_read_target<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    environment: &HostEnvironment,
    raw: &str,
    base: Option<&std::path::Path>,
) -> Result<Option<(PathBuf, Option<usize>)>, CheckoutReadError> {
    if raw.is_empty() {
        return Ok(None);
    }
    let parts = py_parts(&environment.expand(raw));
    if let Some(index) = parts.iter().position(|part| is_read_pattern(part)) {
        let prefix = reads.resolve_tool_path(&py_join_parts(&parts[..index]), base)?;
        return Ok(prefix.map(|mut prefix| {
            let start = prefix.components().count();
            prefix.extend(&parts[index..]);
            (prefix, Some(start))
        }));
    }
    Ok(reads
        .resolve_tool_path(raw, base)?
        .map(|literal| (literal, None)))
}

/// `shell_dot_read_words`: the pattern, plus a variant for each `.` or `..` component a
/// shell glob there may match, without enumerating entries. `None` when the variants
/// exceed the budget.
pub fn shell_dot_read_words(word: &str, pattern: &str) -> Result<Option<Vec<String>>, HelperError> {
    let originals = py_parts(word);
    let mut variants = vec![py_parts(pattern)];
    for (index, part) in originals.iter().enumerate() {
        if !(part.starts_with('.') || DOT_ALTERNATIVE.is_match(part)) {
            continue;
        }
        for name in [".", ".."] {
            if part == name {
                continue;
            }
            // Python indexes the pattern's parts with the word's index and raises past them.
            let first = variants[0].get(index).ok_or(HelperError::Exception)?;
            if !read_pattern_matches(name, first) {
                continue;
            }
            let added: Vec<Vec<String>> = variants
                .iter()
                .map(|parts| {
                    let mut variant = parts.clone();
                    if index < variant.len() {
                        variant[index] = name.to_owned();
                    } else {
                        variant.push(name.to_owned());
                    }
                    variant
                })
                .collect();
            variants.extend(added);
            if variants.len() > READ_EXPANSION_LIMIT {
                return Ok(None);
            }
        }
    }
    variants
        .iter()
        .map(|parts| py_os_join(parts))
        .collect::<Option<Vec<_>>>()
        .map(Some)
        .ok_or(HelperError::Exception)
}

/// `os.path.join(*parts)` over a part tuple; `None` where Python raises for no arguments.
fn py_os_join(parts: &[String]) -> Option<String> {
    let (first, rest) = parts.split_first()?;
    Some(rest.iter().fold(first.clone(), |joined, part| {
        crate::normalize::paths::join(&joined, part)
    }))
}

/// `lexical_read_target`: the expanded word joined to `base` and normalized without the
/// filesystem, with its first pattern component's index when `pattern` is set.
pub fn lexical_read_target(
    environment: &HostEnvironment,
    raw: &str,
    base: Option<&std::path::Path>,
    pattern: bool,
) -> Option<(PathBuf, Option<usize>)> {
    let mut target = py_parts(&environment.expand(raw));
    if target.first().is_none_or(|first| !first.starts_with('/')) {
        let base = py_parts(&base?.to_string_lossy());
        target = base.into_iter().chain(target).collect();
    }
    let target = normpath(&py_join_parts(&target));
    let start = if pattern {
        py_parts(&target)
            .iter()
            .position(|part| is_read_pattern(part))
    } else {
        None
    };
    Some((PathBuf::from(target), start))
}

/// `read_pattern_matches`: bracket classes widen to `*`, and a casefolded match also counts.
pub fn read_pattern_matches(name: &str, pattern: &str) -> bool {
    let pattern = BRACKET_CLASS.replace_all(pattern, "*");
    segment_match(name, &pattern) || segment_match(&casefold(name), &casefold(&pattern))
}

/// `pattern_reaches_root`: whether the pattern has enough matching components, with `**`
/// spanning any number, to enter the workspace root.
pub fn pattern_reaches_root(parts: &[String], root_parts: &[String]) -> bool {
    let mut pending = vec![(0_usize, 0_usize)];
    let mut visited = HashSet::new();
    while let Some((index, depth)) = pending.pop() {
        if depth == root_parts.len() {
            return true;
        }
        if index == parts.len() || !visited.insert((index, depth)) {
            continue;
        }
        if parts[index] == "**" {
            pending.extend([(index + 1, depth), (index, depth + 1)]);
        } else if read_pattern_matches(&root_parts[depth], &parts[index]) {
            pending.push((index + 1, depth + 1));
        }
    }
    false
}
