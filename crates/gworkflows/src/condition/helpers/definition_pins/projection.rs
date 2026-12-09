//! `projected_definition_pins` (`condition_helpers_definition_pins.py:347-530`): the pins a
//! structured write adds to a test or engine source. Existing pins do not freeze their files.
//!
//! Two recorded differences from Python (coordinator 0e9d7529): a bare empty line inside an
//! `apply_patch` hunk is the empty context line, as `apply_patch` reads it; and the projection
//! reads the checkout the tool call targets, which the caller passes as `root`. Paths are
//! confined lexically under `root`, and [`read_checkout_source`] opens every component below it
//! without following a link (coordinator ruling C). A third: every text the projection would
//! build, after each edit and each hunk, is held to the source read's `MAX_SOURCE_BYTES` before
//! it is built, and past it the path refuses as too large; Python projects without a bound.

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, LazyLock};

use regex::Regex;

use super::{MAX_SOURCE_BYTES, PinRefusal, definition_pins};
use crate::condition::value::{Dict, Value, truthy};

static PATCH_HEADER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\*\*\* (Add|Update|Delete) File: (.+)").expect("patch header pattern")
});

/// Why a source could not be projected. The text names no path or content.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProjectionFailure {
    /// The target is not a regular file.
    NotRegular,
    /// The target is larger than `MAX_SOURCE_BYTES`.
    TooLarge,
    /// The target is not UTF-8.
    Decode,
    /// The target could not be read.
    Unreadable,
    /// A targeted edit's old text is absent.
    Edit,
    /// A patch hunk's old text is absent.
    Hunk,
    /// A move's source is outside the checkout.
    MoveSource,
    /// The source's pins could not be read.
    Pins(PinRefusal),
    /// The checkout could not be asked at all. The whole projection answers `None`, which keeps
    /// the guard, instead of a failure line.
    Unavailable,
}

impl ProjectionFailure {
    /// The reason in a failure line.
    pub fn reason(self) -> &'static str {
        match self {
            Self::NotRegular => "target must be a regular file",
            Self::TooLarge => "target is too large to inspect (maximum 2 MiB)",
            Self::Decode => "target is not valid UTF-8",
            Self::Unreadable => "target could not be read",
            Self::Edit => "could not project the targeted edit",
            Self::Hunk => "could not project the patch hunk",
            Self::MoveSource => "move source is outside the project",
            Self::Pins(refusal) => refusal.reason(),
            Self::Unavailable => "checkout could not be read",
        }
    }
}

/// Reads one source: `Ok(None)` when it does not exist, as `_read` answers `""`.
pub trait SourceFiles {
    /// At most `limit` bytes of the regular file at `path`.
    fn read(&mut self, path: &str, limit: usize) -> Result<Option<Vec<u8>>, ProjectionFailure>;
}

/// The sources of one local checkout, each read through [`read_checkout_source`].
pub struct CheckoutSources(pub PathBuf);

impl SourceFiles for CheckoutSources {
    fn read(&mut self, path: &str, limit: usize) -> Result<Option<Vec<u8>>, ProjectionFailure> {
        read_checkout_source(&self.0, Path::new(path), limit)
    }
}

/// At most `limit` bytes of the regular file `path` below `root`, read through directory
/// descriptors that never follow a link below `root`, as the confined `git apply` patch read
/// does. `None` only when a component is absent under that traversal, which is Python's missing
/// file. A link, a special or multiply linked file, or any other failure refuses.
pub fn read_checkout_source(
    root: &Path,
    path: &Path,
    limit: usize,
) -> Result<Option<Vec<u8>>, ProjectionFailure> {
    let relative = path
        .strip_prefix(root)
        .map_err(|_| ProjectionFailure::Unreadable)?;
    let mut parts = Vec::new();
    for component in relative.components() {
        match component {
            Component::Normal(part) => parts.push(part),
            _ => return Err(ProjectionFailure::Unreadable),
        }
    }
    read_without_following(root, &parts, limit)
}

#[cfg(unix)]
fn read_without_following(
    root: &Path,
    parts: &[&std::ffi::OsStr],
    limit: usize,
) -> Result<Option<Vec<u8>>, ProjectionFailure> {
    use rustix::fs::{CWD, FileType, Mode, OFlags, fstat, openat};
    use rustix::io::Errno;
    use std::io::Read as _;
    let absent = |error: Errno| {
        if error == Errno::NOENT {
            Ok(None)
        } else {
            Err(ProjectionFailure::Unreadable)
        }
    };
    let Some((leaf, parents)) = parts.split_last() else {
        return Err(ProjectionFailure::Unreadable);
    };
    let directory = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let mut parent =
        openat(CWD, root, directory, Mode::empty()).map_err(|_| ProjectionFailure::Unreadable)?;
    for part in parents {
        parent = match openat(&parent, *part, directory | OFlags::NOFOLLOW, Mode::empty()) {
            Ok(child) => child,
            Err(error) => return absent(error),
        };
    }
    let leaf_flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file = match openat(&parent, *leaf, leaf_flags, Mode::empty()) {
        Ok(file) => file,
        Err(error) => return absent(error),
    };
    let status = fstat(&file).map_err(|_| ProjectionFailure::Unreadable)?;
    if FileType::from_raw_mode(status.st_mode) != FileType::RegularFile || status.st_nlink != 1 {
        return Err(ProjectionFailure::NotRegular);
    }
    let mut raw = Vec::new();
    std::fs::File::from(file)
        .take(limit as u64)
        .read_to_end(&mut raw)
        .map_err(|_| ProjectionFailure::Unreadable)?;
    Ok(Some(raw))
}

/// Without `O_NOFOLLOW` directory descriptors the confined read cannot be proven.
#[cfg(not(unix))]
fn read_without_following(
    _root: &Path,
    _parts: &[&std::ffi::OsStr],
    _limit: usize,
) -> Result<Option<Vec<u8>>, ProjectionFailure> {
    Err(ProjectionFailure::Unreadable)
}

/// `_read` after the open: the size check, the bounded read, UTF-8 and newline normalization.
/// `size` is the file's size; `read` returns at most the limit it is given.
pub fn bounded_source(
    size: u64,
    read: impl FnOnce(usize) -> Result<Vec<u8>, ProjectionFailure>,
) -> Result<String, ProjectionFailure> {
    if size > MAX_SOURCE_BYTES as u64 {
        return Err(ProjectionFailure::TooLarge);
    }
    let content = read(MAX_SOURCE_BYTES + 1)?;
    if content.len() > MAX_SOURCE_BYTES {
        return Err(ProjectionFailure::TooLarge);
    }
    let text = String::from_utf8(content).map_err(|_| ProjectionFailure::Decode)?;
    Ok(text.replace("\r\n", "\n").replace('\r', "\n"))
}

/// The current and projected text of each touched source, in Python's dict order.
#[derive(Default)]
struct Sources {
    before: Vec<(String, String)>,
    after: Vec<(String, String)>,
}

impl Sources {
    fn current(
        &mut self,
        files: &mut dyn SourceFiles,
        path: &str,
    ) -> Result<String, ProjectionFailure> {
        if let Some((_, text)) = self.after.iter().find(|(known, _)| known == path) {
            return Ok(text.clone());
        }
        if let Some((_, text)) = self.before.iter().find(|(known, _)| known == path) {
            return Ok(text.clone());
        }
        let text = match files.read(path, MAX_SOURCE_BYTES + 1)? {
            Some(bytes) => bounded_source(bytes.len() as u64, |_| Ok(bytes))?,
            None => String::new(),
        };
        self.before.push((path.to_owned(), text.clone()));
        Ok(text)
    }

    fn set(&mut self, path: &str, text: String) {
        match self.after.iter_mut().find(|(known, _)| known == path) {
            Some(entry) => entry.1 = text,
            None => self.after.push((path.to_owned(), text)),
        }
    }

    fn remove(&mut self, path: &str) {
        self.after.retain(|(known, _)| known != path);
    }
}

fn field<'v>(dict: &'v Dict, name: &str) -> Option<&'v Value> {
    dict.get(&Value::Str(Arc::from(name))).ok().flatten()
}

fn text(value: Option<&Value>) -> Option<&str> {
    match value {
        Some(Value::Str(text)) => Some(text),
        _ => None,
    }
}

/// `projected_definition_pins(tool_input, root, event_data, names=...)`. `root` is the checkout
/// the call targets; `catalog` is read only when a source is projected.
pub fn projected_definition_pins(
    files: &mut dyn SourceFiles,
    root: Option<&str>,
    tool_input: &Value,
    event_data: &Value,
    catalog: impl FnOnce() -> Option<Arc<BTreeSet<String>>>,
) -> Option<Vec<String>> {
    let Some(root) = root.map(normalize) else {
        return Some(Vec::new());
    };
    let event = match event_data {
        Value::Dict(dict) if !dict.is_empty() => Some(dict),
        _ => None,
    };
    let empty = Dict::new();
    let mut payload = match tool_input {
        Value::Dict(dict) => dict,
        _ => &empty,
    };
    if payload.is_empty()
        && let Some(Value::Dict(nested)) = event.and_then(|event| field(event, "tool_input"))
    {
        payload = nested;
    }
    let shell = ["command", "cmd"]
        .iter()
        .any(|key| text(field(payload, key)).is_some());
    let structured = [
        "content",
        "edits",
        "changes",
        "patch",
        "old_string",
        "old_str",
        "old_text",
    ]
    .iter()
    .any(|key| field(payload, key).is_some());
    let bash = event.is_some_and(|event| text(field(event, "tool_name")) == Some("Bash"));
    if !structured && (bash || shell) {
        return Some(Vec::new());
    }
    let mut sources = Sources::default();
    let mut failures = Vec::new();
    let mut handled: Vec<String> = Vec::new();
    let relative = |path: &str| path[root.len()..].trim_start_matches('/').to_owned();
    let fail = |failures: &mut Vec<String>, path: &str, failure: ProjectionFailure| {
        failures.push(format!(
            "{}: {}; use a projectable write",
            relative(path),
            failure.reason()
        ));
    };
    let patch = match tool_input {
        Value::Str(patch) => Some(&**patch),
        _ => text(field(payload, "patch")),
    };
    if let Some(patch) = patch {
        for operation in patches(patch) {
            if let Some(origin) = guarded_path(&root, &operation.path) {
                handled.push(origin);
            }
            let raw_target = operation.destination.as_deref().unwrap_or(&operation.path);
            let Some(target) = guarded_path(&root, raw_target) else {
                continue;
            };
            handled.push(target.clone());
            if operation.kind == "Delete" {
                sources.remove(&target);
                continue;
            }
            let projected = (|| {
                let original = sources.current(files, &target)?;
                let source = if operation.destination.is_some() {
                    let origin = normalize(&join(&root, &operation.path));
                    if !within(&root, &origin) {
                        return Err(ProjectionFailure::MoveSource);
                    }
                    sources.current(files, &origin)?
                } else {
                    original
                };
                apply_hunks(&source, &operation.hunks, operation.kind == "Add")
            })();
            match projected {
                Ok(text) => sources.set(&target, text),
                Err(ProjectionFailure::Unavailable) => return None,
                Err(failure) => fail(&mut failures, &target, failure),
            }
        }
    } else {
        for change in mappings(field(payload, "changes"), payload) {
            let raw = [field(change, "file_path"), field(change, "path")]
                .into_iter()
                .flatten()
                .find(|value| truthy(value));
            let Some(target) = text(raw).and_then(|raw| guarded_path(&root, raw)) else {
                continue;
            };
            handled.push(target.clone());
            let projected = (|| {
                let mut current = sources.current(files, &target)?;
                if let Some(content) = text(field(change, "content")) {
                    within_budget(Some(content.len()))?;
                    return Ok(content.to_owned());
                }
                for edit in mappings(field(change, "edits"), change) {
                    current = apply_edit(&current, edit)?;
                }
                Ok(current)
            })();
            match projected {
                Ok(text) => sources.set(&target, text),
                Err(ProjectionFailure::Unavailable) => return None,
                Err(failure) => fail(&mut failures, &target, failure),
            }
        }
    }
    if let Some(Value::List(paths)) = event.and_then(|event| field(event, "canonical_file_paths")) {
        for raw in paths {
            let target = text(Some(raw)).and_then(|raw| guarded_path(&root, raw));
            if let Some(target) = target.filter(|target| !handled.contains(target)) {
                failures.push(format!("{}: use a projectable write", relative(&target)));
            }
        }
    }
    if sources.after.is_empty() {
        return Some(failures);
    }
    let names = catalog()?;
    for (path, content) in &sources.after {
        let before = &sources
            .before
            .iter()
            .find(|(known, _)| known == path)
            .expect("read before")
            .1;
        let pins = definition_pins(content, &names)
            .and_then(|after| Ok((after, definition_pins(before, &names)?)));
        match pins {
            Ok((after, before)) => {
                for pin in added(&after, &before) {
                    failures.push(format!("{}: {pin}", relative(path)));
                }
            }
            Err(refusal) => fail(&mut failures, path, ProjectionFailure::Pins(refusal)),
        }
    }
    Some(failures)
}

/// The mappings of `value` when it is a list (others skipped), else `[fallback]`, as
/// `for item in value if isinstance(value, list) else [fallback]` reads them.
fn mappings<'v>(value: Option<&'v Value>, fallback: &'v Dict) -> Vec<&'v Dict> {
    match value {
        Some(Value::List(items)) => items
            .iter()
            .filter_map(|item| match item {
                Value::Dict(dict) => Some(dict),
                _ => None,
            })
            .collect(),
        _ => vec![fallback],
    }
}

/// `Counter(after) - Counter(before)`, each surplus pin once, in first-seen order.
fn added<'p>(after: &'p [String], before: &[String]) -> Vec<&'p str> {
    let mut surplus: Vec<(&str, isize)> = Vec::new();
    for pin in after {
        match surplus.iter_mut().find(|(known, _)| known == pin) {
            Some(entry) => entry.1 += 1,
            None => surplus.push((pin, 1)),
        }
    }
    for pin in before {
        if let Some(entry) = surplus.iter_mut().find(|(known, _)| known == pin) {
            entry.1 -= 1;
        }
    }
    surplus
        .into_iter()
        .filter(|(_, count)| *count > 0)
        .map(|(pin, _)| pin)
        .collect()
}

fn edit_text<'v>(edit: &'v Dict, names: [&str; 3]) -> Option<&'v Value> {
    names.into_iter().find_map(|name| field(edit, name))
}

/// `_edit(text, edit)`.
fn apply_edit(text: &str, edit: &Dict) -> Result<String, ProjectionFailure> {
    let old = edit_text(edit, ["old_string", "old_str", "old_text"]);
    let new = edit_text(edit, ["new_string", "new_str", "new_text"]);
    let (Some(Value::Str(old)), Some(Value::Str(new))) = (old, new) else {
        return Err(ProjectionFailure::Edit);
    };
    if old.is_empty() || !text.contains(&**old) {
        return Err(ProjectionFailure::Edit);
    }
    let all = field(edit, "replace_all").is_some_and(truthy);
    let count = if all { text.matches(&**old).count() } else { 1 };
    within_budget(
        count
            .checked_mul(new.len())
            .and_then(|added| (text.len() - count * old.len()).checked_add(added)),
    )?;
    Ok(if all {
        text.replace(&**old, new)
    } else {
        text.replacen(&**old, new, 1)
    })
}

/// Refuses a projected text whose length passes the source read's budget, or overflows, before
/// it is built.
fn within_budget(len: Option<usize>) -> Result<(), ProjectionFailure> {
    match len {
        Some(len) if len <= MAX_SOURCE_BYTES => Ok(()),
        _ => Err(ProjectionFailure::TooLarge),
    }
}

/// One file operation of an `apply_patch` body.
struct Operation {
    kind: String,
    path: String,
    destination: Option<String>,
    hunks: Vec<Vec<String>>,
}

/// `_patches(patch)`, with a bare empty line inside a hunk read as an empty context line.
fn patches(patch: &str) -> Vec<Operation> {
    let mut operations = Vec::new();
    let mut current: Option<Operation> = None;
    for line in split_lines(patch) {
        let bare = line.trim_end_matches(['\r', '\n']);
        if let Some(header) = PATCH_HEADER.captures(bare) {
            operations.extend(current.take());
            current = Some(Operation {
                kind: header[1].to_owned(),
                path: header[2].to_owned(),
                destination: None,
                hunks: Vec::new(),
            });
            continue;
        }
        // Lines before the first header attach to no file, as Python's empty path drops them.
        let mut scratch = Operation {
            kind: String::new(),
            path: String::new(),
            destination: None,
            hunks: Vec::new(),
        };
        let operation = current.as_mut().unwrap_or(&mut scratch);
        if let Some(destination) = line.strip_prefix("*** Move to: ") {
            operation.destination = Some(python_strip(destination).to_owned());
        } else if line.starts_with("@@") {
            operation.hunks.push(Vec::new());
        } else if line.starts_with([' ', '+', '-'])
            && !line.starts_with("---")
            && !line.starts_with("+++")
        {
            if operation.hunks.is_empty() {
                operation.hunks.push(Vec::new());
            }
            operation
                .hunks
                .last_mut()
                .expect("hunk")
                .push(line.to_owned());
        } else if is_line_break(line) && !operation.hunks.is_empty() {
            operation
                .hunks
                .last_mut()
                .expect("hunk")
                .push(format!(" {line}"));
        }
    }
    operations.extend(current.filter(|operation| !operation.path.is_empty()));
    operations
}

/// A line that is only its line break.
fn is_line_break(line: &str) -> bool {
    let mut chars = line.chars();
    line == "\r\n"
        || matches!((chars.next(), chars.next()), (Some(ch), None) if python_line_break(ch))
}

/// `_apply_hunks(text, hunks, create=...)`.
fn apply_hunks(
    text: &str,
    hunks: &[Vec<String>],
    create: bool,
) -> Result<String, ProjectionFailure> {
    let body = |line: &String| line[1..].to_owned();
    if create {
        let added = || hunks.iter().flatten().filter(|line| line.starts_with('+'));
        within_budget(Some(added().map(|line| line.len() - 1).sum()))?;
        return Ok(added().map(body).collect());
    }
    let mut text = text.to_owned();
    let mut cursor = 0;
    for hunk in hunks {
        let mut old: String = hunk
            .iter()
            .filter(|line| !line.starts_with('+'))
            .map(body)
            .collect();
        let mut new: String = hunk
            .iter()
            .filter(|line| !line.starts_with('-'))
            .map(body)
            .collect();
        let mut index = text[cursor..].find(&old).map(|found| cursor + found);
        if index.is_none() {
            // apply_patch also accepts the final source line without its trailing newline.
            old = old.trim_end_matches('\n').to_owned();
            new = new.trim_end_matches('\n').to_owned();
            index = text[cursor..].find(&old).map(|found| cursor + found);
        }
        let index = index.ok_or(ProjectionFailure::Hunk)?;
        within_budget((text.len() - old.len()).checked_add(new.len()))?;
        text.replace_range(index..index + old.len(), &new);
        cursor = index + new.len();
    }
    Ok(text)
}

/// Python's `str.splitlines(keepends=True)`.
fn split_lines(text: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((index, ch)) = chars.next() {
        if !python_line_break(ch) {
            continue;
        }
        let mut end = index + ch.len_utf8();
        if ch == '\r' && chars.peek().is_some_and(|(_, next)| *next == '\n') {
            chars.next();
            end += 1;
        }
        lines.push(&text[start..end]);
        start = end;
    }
    if start < text.len() {
        lines.push(&text[start..]);
    }
    lines
}

fn python_line_break(ch: char) -> bool {
    matches!(
        ch,
        '\n' | '\r'
            | '\x0b'
            | '\x0c'
            | '\x1c'
            | '\x1d'
            | '\x1e'
            | '\u{85}'
            | '\u{2028}'
            | '\u{2029}'
    )
}

/// Python's `str.strip()`: Unicode whitespace and the information separators.
fn python_strip(text: &str) -> &str {
    text.trim_matches(|ch: char| ch.is_whitespace() || ('\x1c'..='\x1f').contains(&ch))
}

/// `root / raw` for a POSIX path: an absolute `raw` replaces the root.
fn join(root: &str, raw: &str) -> String {
    if raw.starts_with('/') {
        raw.to_owned()
    } else {
        format!("{root}/{raw}")
    }
}

/// The lexical form of an absolute POSIX path: `.` dropped, `..` applied, no trailing slash.
fn normalize(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    format!("/{}", parts.join("/"))
}

fn within(root: &str, path: &str) -> bool {
    path == root
        || root == "/"
        || path
            .strip_prefix(root)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// `_guarded_path(root, raw)`: a test file, or a `.py` or `.rs` source, inside `root`.
fn guarded_path(root: &str, raw: &str) -> Option<String> {
    let path = normalize(&join(root, raw));
    if !within(root, &path) {
        return None;
    }
    let relative = path[root.len()..].trim_start_matches('/');
    let parts: Vec<&str> = relative
        .split('/')
        .filter(|part| !part.is_empty())
        .collect();
    let name = *parts.last()?;
    let in_tests = parts.len() > 1 && parts[0] == "tests";
    let suffix = name
        .rfind('.')
        .filter(|&dot| dot > 0 && dot + 1 < name.len())
        .map(|dot| &name[dot..]);
    (in_tests || matches!(suffix, Some(".py" | ".rs"))).then_some(path)
}
