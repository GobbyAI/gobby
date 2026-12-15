//! Git reads behind the diff pager: commit canonicalization, the linked-commit graph, the
//! name-status manifest with numstat magnitudes, and the streamed diff view
//! (`tasks/diff_paging.py:95-109,177-281,305-390,442-525`, `tasks/diff_manifest.py:68-162`,
//! `tasks/commit_graph.py:10-95`).

use std::collections::HashMap;
use std::convert::Infallible;
use std::ffi::OsString;
use std::path::Path;
use std::time::Duration;

use gobby_core::daemon_git::{DaemonGit, GitOutcome, GitRequest};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::DiffError;
use super::views::{encode_bytes, path_selector};

/// The checkout and per-call deadline every Git read of one page shares.
pub(super) struct Repo<'a> {
    pub git: &'a DaemonGit,
    pub cwd: &'a Path,
    pub timeout: Duration,
}

fn git_failed(message: String, returncode: Option<i32>) -> DiffError {
    DiffError::new(
        "git_failed",
        message,
        Some(json!({"returncode": returncode})),
    )
}

/// Turn raw path bytes back into an argument, as `os.fsdecode` does.
fn raw_arg(bytes: &[u8]) -> OsString {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        OsString::from_vec(bytes.to_vec())
    }
    // Per OS: Git prints UTF-8 paths on Windows; a non-UTF-8 path is unproven there.
    #[cfg(not(unix))]
    {
        OsString::from(String::from_utf8_lossy(bytes).into_owned())
    }
}

impl Repo<'_> {
    fn request(&self, args: Vec<OsString>) -> GitRequest {
        GitRequest {
            args,
            cwd: self.cwd.to_path_buf(),
            timeout: self.timeout,
            env: None,
            stdin: None,
        }
    }

    /// `_run_git`: stream stdout to `consume`. Returns the exit code, which is nonzero only
    /// when `check` is false.
    pub(super) async fn run(
        &self,
        args: Vec<OsString>,
        consume: impl FnMut(&[u8]),
        check: bool,
    ) -> Result<i32, DiffError> {
        // `_remaining_timeout` runs before each Git call (diff_paging.py:161-174).
        if self.timeout.is_zero() {
            return Err(DiffError::new(
                "invalid_paging_argument",
                "git_timeout_seconds must be positive",
                Some(json!({"parameter": "git_timeout_seconds"})),
            ));
        }
        let mut consume = consume;
        let outcome = self
            .git
            .stream_bytes(self.request(args), |chunk| {
                consume(chunk);
                Ok::<(), Infallible>(())
            })
            .await;
        match outcome {
            Ok(GitOutcome::Exited { code: 0, .. }) => Ok(0),
            Ok(GitOutcome::Exited { code, stderr, .. }) => {
                if !check {
                    return Ok(code);
                }
                let message = String::from_utf8_lossy(&stderr).trim().to_owned();
                Err(git_failed(
                    if message.is_empty() {
                        "git execution failed".to_owned()
                    } else {
                        message
                    },
                    Some(code),
                ))
            }
            Ok(GitOutcome::SpawnFailed(failure)) => {
                let message = failure.to_string().trim().to_owned();
                Err(git_failed(
                    if message.is_empty() {
                        "git execution failed".to_owned()
                    } else {
                        message
                    },
                    None,
                ))
            }
            Ok(GitOutcome::TimedOut { timeout, .. }) => Err(DiffError::new(
                "git_timeout",
                "git subprocess exceeded its deadline",
                Some(json!({"timeout_seconds": timeout.as_secs_f64()})),
            )),
            Err(never) => match never {},
        }
    }

    /// `_read_git`.
    pub(super) async fn read(&self, args: Vec<OsString>) -> Result<Vec<u8>, DiffError> {
        let mut output = Vec::new();
        self.run(args, |chunk| output.extend_from_slice(chunk), true)
            .await?;
        Ok(output)
    }

    /// `daemon_git.run` text output, or `None` unless Git exited zero (`CommitGraph.load`).
    async fn run_text(&self, args: Vec<OsString>) -> Option<String> {
        match self.git.run(self.request(args)).await {
            GitOutcome::Exited {
                code: 0, stdout, ..
            } => Some(String::from_utf8_lossy(&stdout).into_owned()),
            _ => None,
        }
    }
}

pub(super) fn args<I: IntoIterator<Item = S>, S: Into<OsString>>(items: I) -> Vec<OsString> {
    items.into_iter().map(Into::into).collect()
}

/// Python's `repr()` of a string.
pub(crate) fn python_repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::from(quote);
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || (0x7f..0xa0).contains(&(c as u32)) => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

fn is_commit_text(commit: &str) -> bool {
    (4..=64).contains(&commit.len()) && commit.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// `_canonicalize_commits`.
pub(super) async fn canonicalize(
    repo: &Repo<'_>,
    commits: &[String],
) -> Result<Vec<String>, DiffError> {
    let mut canonical = Vec::with_capacity(commits.len());
    for commit in commits {
        if !is_commit_text(commit) {
            return Err(DiffError::new(
                "invalid_commit",
                format!("invalid commit SHA: {}", python_repr(commit)),
                None,
            ));
        }
        let stdout = match repo
            .read(args([
                "rev-parse",
                "--verify",
                &format!("{commit}^{{commit}}"),
            ]))
            .await
        {
            Ok(stdout) => stdout,
            Err(error) if error.error_code == "git_failed" => {
                return Err(DiffError::new(
                    "invalid_commit",
                    format!("commit does not resolve: {commit}"),
                    None,
                ));
            }
            Err(error) => return Err(error),
        };
        let resolved = String::from_utf8_lossy(stdout.trim_ascii()).into_owned();
        if !(40..=64).contains(&resolved.len())
            || !resolved
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(DiffError::new(
                "invalid_commit",
                format!("git returned an invalid SHA for {commit}"),
                None,
            ));
        }
        canonical.push(resolved);
    }
    Ok(canonical)
}

/// A bit set over the linked commits (Python's unbounded integer masks).
#[derive(Clone, Default)]
struct Mask(Vec<u64>);

impl Mask {
    fn bit(index: usize) -> Self {
        let mut words = vec![0; index / 64 + 1];
        words[index / 64] = 1 << (index % 64);
        Self(words)
    }

    fn union(&mut self, other: &Self) {
        if self.0.len() < other.0.len() {
            self.0.resize(other.0.len(), 0);
        }
        for (word, bits) in self.0.iter_mut().zip(&other.0) {
            *word |= bits;
        }
    }

    fn intersects(&self, other: &Self) -> bool {
        self.0.iter().zip(&other.0).any(|(a, b)| a & b != 0)
    }
}

/// `CommitGraph`: ancestor masks restricted to the linked commits.
pub(super) struct CommitGraph {
    parents: HashMap<String, Vec<String>>,
    members: HashMap<String, Mask>,
    reachable: HashMap<String, Mask>,
}

impl CommitGraph {
    /// `CommitGraph.load`; `None` when either Git read or the history parse fails.
    pub(super) async fn load(repo: &Repo<'_>, refs: &[String]) -> Option<Self> {
        if refs.is_empty() {
            return None;
        }
        let mut rev_parse = args(["rev-parse", "--revs-only", "--end-of-options"]);
        rev_parse.extend(
            refs.iter()
                .map(|r| OsString::from(format!("{r}^{{commit}}"))),
        );
        let canonical = repo.run_text(rev_parse).await?;
        let shas: Vec<&str> = canonical.lines().collect();
        if shas.len() != refs.len() {
            return None;
        }
        let mut unique: Vec<&str> = Vec::new();
        for sha in &shas {
            if !unique.contains(sha) {
                unique.push(sha);
            }
        }
        let mut rev_list = args(["rev-list", "--topo-order", "--reverse", "--parents"]);
        rev_list.extend(unique.iter().map(OsString::from));
        let history = repo.run_text(rev_list).await?;
        Self::parse(&unique, &history)
    }

    fn parse(unique: &[&str], history: &str) -> Option<Self> {
        let members: HashMap<String, Mask> = unique
            .iter()
            .enumerate()
            .map(|(index, sha)| ((*sha).to_owned(), Mask::bit(index)))
            .collect();
        let mut parents = HashMap::new();
        let mut reachable: HashMap<String, Mask> = HashMap::new();
        for line in history.lines() {
            let mut fields = line.split_whitespace();
            let sha = fields.next()?;
            if parents.contains_key(sha) {
                return None;
            }
            let ancestors: Vec<String> = fields.map(str::to_owned).collect();
            let mut mask = members.get(sha).cloned().unwrap_or_default();
            for parent in &ancestors {
                mask.union(reachable.get(parent)?);
            }
            parents.insert(sha.to_owned(), ancestors);
            reachable.insert(sha.to_owned(), mask);
        }
        if !members.keys().all(|sha| parents.contains_key(sha)) {
            return None;
        }
        Some(Self {
            parents,
            members,
            reachable,
        })
    }

    pub(super) fn parents(&self, sha: &str) -> &[String] {
        self.parents.get(sha).map_or(&[], Vec::as_slice)
    }

    pub(super) fn is_ancestor(&self, ancestor: &str, descendant: &str) -> bool {
        match (self.reachable.get(descendant), self.members.get(ancestor)) {
            (Some(reachable), Some(member)) => reachable.intersects(member),
            _ => false,
        }
    }

    /// `is_sync_merge`: first-parent or post-merge proof, and no second-parent-only work.
    pub(super) fn is_sync_merge(&self, sha: &str, linked: &[String]) -> bool {
        let [first, second, ..] = self.parents(sha) else {
            return false;
        };
        let mut first_parent_work = false;
        for other in linked.iter().filter(|other| *other != sha) {
            let on_first = self.is_ancestor(other, first);
            if !on_first && self.is_ancestor(other, second) {
                return false;
            }
            first_parent_work |= on_first || self.is_ancestor(sha, other);
        }
        first_parent_work
    }
}

/// `_merge_views`: each linked commit's `git show` merge option.
pub(super) async fn merge_views(
    repo: &Repo<'_>,
    linked: &[String],
) -> Result<HashMap<String, &'static str>, DiffError> {
    if linked.is_empty() {
        return Ok(HashMap::new());
    }
    let Some(graph) = CommitGraph::load(repo, linked).await else {
        return Err(DiffError::new(
            "git_failed",
            "linked commit ancestry did not load",
            None,
        ));
    };
    Ok(linked
        .iter()
        .map(|sha| {
            let view = if graph.is_sync_merge(sha, linked) {
                "--remerge-diff"
            } else {
                "--diff-merges=first-parent"
            };
            (sha.clone(), view)
        })
        .collect())
}

fn malformed(message: &str) -> DiffError {
    DiffError::new("git_failed", message, None)
}

/// `ManifestParser`: NUL-delimited `--name-status -z` records.
struct ManifestParser<'a> {
    commit: &'a str,
    buffer: Vec<u8>,
    status: Vec<u8>,
    paths_remaining: u8,
    path_index: u8,
}

impl<'a> ManifestParser<'a> {
    fn new(commit: &'a str) -> Self {
        Self {
            commit,
            buffer: Vec::new(),
            status: Vec::new(),
            paths_remaining: 0,
            path_index: 0,
        }
    }

    fn feed(&mut self, chunk: &[u8], emit: &mut impl FnMut(Map<String, Value>, Vec<u8>)) {
        self.buffer.extend_from_slice(chunk);
        while let Some(boundary) = self.buffer.iter().position(|byte| *byte == 0) {
            let token: Vec<u8> = self.buffer.drain(..=boundary).take(boundary).collect();
            self.token(token, emit);
        }
    }

    fn finish(&self) -> Result<(), DiffError> {
        if !self.buffer.trim_ascii().is_empty() || self.paths_remaining > 0 {
            return Err(malformed("git returned a malformed name-status manifest"));
        }
        Ok(())
    }

    fn token(&mut self, token: Vec<u8>, emit: &mut impl FnMut(Map<String, Value>, Vec<u8>)) {
        if self.paths_remaining == 0 {
            let start = token.iter().position(|byte| *byte != b'\n');
            let Some(start) = start else {
                return;
            };
            self.status = token[start..].to_vec();
            self.paths_remaining = if matches!(self.status[0], b'R' | b'C') {
                2
            } else {
                1
            };
            self.path_index = 0;
            return;
        }
        let mut item = Map::new();
        item.insert("commit".into(), json!(self.commit));
        let status: String = self
            .status
            .iter()
            .map(|byte| {
                if byte.is_ascii() {
                    char::from(*byte)
                } else {
                    '\u{fffd}'
                }
            })
            .collect();
        item.insert("status".into(), json!(status));
        item.insert("path".into(), encode_bytes(&token));
        item.insert(
            "path_selector".into(),
            json!(path_selector(self.commit, &token)),
        );
        if self.paths_remaining == 2 {
            item.insert("role".into(), json!("old"));
        } else if self.path_index == 1 {
            item.insert("role".into(), json!("new"));
        }
        emit(item, token);
        self.paths_remaining -= 1;
        self.path_index += 1;
    }
}

/// `_parse_count`.
fn parse_count(value: &[u8]) -> Result<Value, DiffError> {
    if value == b"-" {
        return Ok(Value::Null);
    }
    if value.is_empty() || !value.iter().all(u8::is_ascii_digit) {
        return Err(malformed("git returned malformed numstat counts"));
    }
    let digits = std::str::from_utf8(value).unwrap_or_default();
    Ok(digits
        .parse::<u64>()
        .map_or_else(|_| json!(digits), |number| json!(number)))
}

type Magnitude = (Value, Value);

/// `parse_numstat`: raw path to `(added, deleted)`, both paths of a rename included.
fn parse_numstat(data: &[u8]) -> Result<HashMap<Vec<u8>, Magnitude>, DiffError> {
    let mut result = HashMap::new();
    if data.is_empty() {
        return Ok(result);
    }
    let tokens: Vec<&[u8]> = data.split(|byte| *byte == 0).collect();
    if tokens.last().is_some_and(|last| !last.is_empty()) {
        return Err(malformed("git returned a malformed numstat manifest"));
    }
    let terminal = tokens.len() - 1;
    let mut index = 0;
    while index < terminal {
        let record = tokens[index];
        let record = &record[record
            .iter()
            .position(|b| *b != b'\n')
            .unwrap_or(record.len())..];
        index += 1;
        let parts: Vec<&[u8]> = record.splitn(3, |byte| *byte == b'\t').collect();
        let [added, deleted, path] = parts.as_slice() else {
            return Err(malformed("git returned a malformed numstat manifest"));
        };
        let magnitude = (parse_count(added)?, parse_count(deleted)?);
        if !path.is_empty() {
            result.insert(path.to_vec(), magnitude);
            continue;
        }
        if index + 1 >= terminal {
            return Err(malformed("git returned a malformed rename numstat record"));
        }
        let (old_path, new_path) = (tokens[index], tokens[index + 1]);
        index += 2;
        if old_path.is_empty() || new_path.is_empty() {
            return Err(malformed("git returned a malformed rename numstat record"));
        }
        result.insert(old_path.to_vec(), magnitude.clone());
        result.insert(new_path.to_vec(), magnitude);
    }
    Ok(result)
}

fn show_args(merge_view: &str, mode: &[&str], commit: &str) -> Vec<OsString> {
    let mut list = args(["--literal-pathspecs", "show", merge_view]);
    list.extend(mode.iter().map(OsString::from));
    list.push(commit.into());
    list.push("--".into());
    list
}

/// One manifest page and the item a `path_selector` names.
pub(super) struct Manifest {
    pub items: Vec<Map<String, Value>>,
    pub total: i64,
    /// `(commit, raw path)` of the last item whose selector matched.
    pub matched: Option<(String, Vec<u8>)>,
}

/// `_manifest_page_candidates`.
pub(super) async fn manifest_page(
    repo: &Repo<'_>,
    commits: &[String],
    views: &HashMap<String, &'static str>,
    offset: i64,
    limit: i64,
    wanted: Option<&str>,
) -> Result<Manifest, DiffError> {
    let mut manifest = Manifest {
        items: Vec::new(),
        total: 0,
        matched: None,
    };
    let mut item_paths: Vec<Vec<u8>> = Vec::new();
    let window_end = i128::from(offset) + i128::from(limit);
    for commit in commits {
        let first_item = manifest.items.len();
        let view = views
            .get(commit)
            .copied()
            .unwrap_or("--diff-merges=first-parent");
        let mut parser = ManifestParser::new(commit);
        let mut emit = |item: Map<String, Value>, raw_path: Vec<u8>| {
            if wanted.is_some_and(|wanted| item["path_selector"] == wanted) {
                manifest.matched = Some((commit.clone(), raw_path.clone()));
            }
            let position = i128::from(manifest.total);
            if i128::from(offset) <= position && position < window_end {
                manifest.items.push(item);
                item_paths.push(raw_path);
            }
            manifest.total += 1;
        };
        repo.run(
            show_args(view, &["--format=", "--name-status", "-z", "-M"], commit),
            |chunk| parser.feed(chunk, &mut emit),
            true,
        )
        .await?;
        parser.finish()?;
        if manifest.items.len() > first_item {
            let data = repo
                .read(show_args(
                    view,
                    &["--format=", "--numstat", "-z", "-M"],
                    commit,
                ))
                .await?;
            let numstat = parse_numstat(&data)?;
            for (item, raw_path) in manifest.items[first_item..]
                .iter_mut()
                .zip(&item_paths[first_item..])
            {
                if let Some((added, deleted)) = numstat.get(raw_path) {
                    item.insert("lines_added".into(), added.clone());
                    item.insert("lines_deleted".into(), deleted.clone());
                }
            }
        }
    }
    Ok(manifest)
}

/// `_WindowCollector`: keep the requested byte window and count every byte.
pub(super) struct Window {
    offset: i128,
    end: i128,
    pub total: i64,
    pub data: Vec<u8>,
}

impl Window {
    pub(super) fn new(offset: i64, limit: i64) -> Self {
        Self {
            offset: i128::from(offset),
            end: i128::from(offset) + i128::from(limit),
            total: 0,
            data: Vec::new(),
        }
    }

    fn feed(&mut self, chunk: &[u8]) {
        let chunk_start = i128::from(self.total);
        let chunk_end = chunk_start + i128::try_from(chunk.len()).unwrap_or(i128::MAX);
        let start = chunk_start.max(self.offset);
        let end = chunk_end.min(self.end);
        if start < end {
            let from = usize::try_from(start - chunk_start).unwrap_or(0);
            let to = usize::try_from(end - chunk_start).unwrap_or(chunk.len());
            self.data.extend_from_slice(&chunk[from..to]);
        }
        self.total = i64::try_from(chunk_end).unwrap_or(i64::MAX);
    }
}

fn uncommitted_args() -> Vec<OsString> {
    args([
        "--literal-pathspecs",
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "HEAD",
        "--",
    ])
}

/// What one streamed view reads.
pub(super) struct ViewSelection<'a> {
    pub commits: &'a [String],
    pub views: &'a HashMap<String, &'static str>,
    pub selected_commit: Option<&'a str>,
    pub raw_path: Option<&'a [u8]>,
    pub include_uncommitted: bool,
}

/// `_stream_diff_view`: each selected commit's patch, sources joined by a newline, then
/// the labelled uncommitted diff, which also feeds the snapshot digest.
pub(super) async fn stream_diff_view(
    repo: &Repo<'_>,
    selection: &ViewSelection<'_>,
    window: &mut Window,
    snapshot: &mut Sha256,
) -> Result<(), DiffError> {
    let mut has_output = false;
    let selected: Vec<&str> = match selection.selected_commit {
        Some(commit) => vec![commit],
        None => selection.commits.iter().map(String::as_str).collect(),
    };
    for sha in selected {
        let view = selection
            .views
            .get(sha)
            .copied()
            .unwrap_or("--diff-merges=first-parent");
        let mut list = show_args(
            view,
            &["--format=", "--no-ext-diff", "--no-textconv", "-M"],
            sha,
        );
        if let Some(raw_path) = selection.raw_path {
            list.push(raw_arg(raw_path));
        }
        let mut started = false;
        repo.run(
            list,
            |chunk| {
                if !started {
                    if has_output {
                        window.feed(b"\n");
                    }
                    started = true;
                    has_output = true;
                }
                window.feed(chunk);
            },
            true,
        )
        .await?;
    }
    if selection.include_uncommitted {
        let label: &[u8] = if has_output {
            b"\n--- uncommitted changes ---\n"
        } else {
            b"--- uncommitted changes ---\n"
        };
        let mut started = false;
        let show = selection.selected_commit.is_none();
        repo.run(
            uncommitted_args(),
            |chunk| {
                snapshot.update(chunk);
                if !show {
                    return;
                }
                if !started {
                    window.feed(label);
                    started = true;
                }
                window.feed(chunk);
            },
            true,
        )
        .await?;
    }
    Ok(())
}
