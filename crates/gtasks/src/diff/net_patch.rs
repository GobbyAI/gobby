//! Git-derived paths for the linked commit set and its delivery candidate.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use gobby_core::daemon_git::{DaemonGit, GitOutcome, GitRequest};
use uuid::Uuid;

use super::DiffError;
use super::stream::{CommitGraph, Repo, args, canonicalize};

const GIT_TIMEOUT: Duration = Duration::from_secs(30);
const NAME_STATUS: [&str; 4] = ["--find-renames", "--find-copies", "--name-status", "-z"];
type PathChanges = Vec<(Vec<u8>, bool)>;

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct NetCommitPaths {
    pub(crate) changed: BTreeSet<String>,
    pub(crate) deleted: BTreeSet<String>,
    pub(crate) undelivered: Vec<String>,
}

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "reserved for the linked-set close gate in #25972")
)]
pub(crate) async fn collect_net_commit_paths(
    git: &DaemonGit,
    root: &Path,
    linked: &[String],
    candidate: Option<&str>,
) -> Result<NetCommitPaths, DiffError> {
    let mut result = NetCommitPaths::default();
    if linked.is_empty() {
        return Ok(result);
    }
    let repo = Repo {
        git,
        cwd: root,
        timeout: GIT_TIMEOUT,
    };
    let mut revisions = linked.to_vec();
    revisions.extend(candidate.map(str::to_owned));
    let mut canonical = canonicalize(&repo, &revisions).await?;
    let graph = CommitGraph::load(&repo, &canonical)
        .await
        .ok_or_else(|| net_error("Cannot read linked commit ancestry"))?;
    let candidate = candidate.and_then(|_| canonical.pop());
    let mut delivered = Vec::new();
    for (input, sha) in linked.iter().zip(canonical) {
        if candidate
            .as_ref()
            .is_some_and(|tip| !graph.is_ancestor(&sha, tip))
        {
            result.undelivered.push(input.clone());
        } else if !delivered.contains(&sha) {
            delivered.push(sha);
        }
    }
    if delivered.is_empty() {
        return Ok(result);
    }

    let ordered = ancestry_order(&repo, &delivered, &graph).await?;
    // Unlinked edits between linked commits can make isolated replay impossible.
    let changes = match replay_name_status(&repo, &ordered, &graph).await {
        Ok(changes) => changes,
        Err(_) => last_touch_name_status(&repo, &ordered, &graph).await?,
    };
    let candidate_tree = if let Some(tip) = candidate.filter(|_| !changes.is_empty()) {
        let output = repo
            .read(args([
                "ls-tree",
                "--full-tree",
                "-r",
                "--name-only",
                "-z",
                &tip,
                "--",
            ]))
            .await?;
        if !output.is_empty() && output.last() != Some(&0) {
            return Err(net_error("Git returned an incomplete tree path"));
        }
        Some(output)
    } else {
        None
    };
    // Literal bytes distinguish invalid UTF-8 from the valid replacement character.
    let tracked = candidate_tree
        .as_deref()
        .map(|output| output.split(|byte| *byte == 0).collect::<BTreeSet<_>>());
    for (path, deleted) in changes {
        let deleted = tracked
            .as_ref()
            .map_or(deleted, |paths| !paths.contains(path.as_slice()));
        let path = String::from_utf8(path)
            .map_err(|_| net_error("A changed Git path cannot be represented as UTF-8"))?;
        if deleted {
            result.deleted.insert(path.clone());
        }
        result.changed.insert(path);
    }
    Ok(result)
}

/// Git's global option that reads stored objects, never `git replace` substitutes.
const EXACT_OBJECTS: &str = "--no-replace-objects";

/// The paths one commit changes, and its committer time, both read from the same stored
/// commit object.
#[derive(Debug)]
pub(crate) struct CommitPaths {
    pub(crate) paths: BTreeSet<String>,
    /// The committer timestamp; `None` unless the object carries one canonical, well-framed
    /// `author` and `committer` pair.
    pub(crate) committed: Option<f64>,
}

/// Every path `commit` changes against any of its parents (a root commit's tree against the
/// empty tree), so a merge answers for each branch it can be delivered onto. Strict: a
/// malformed commit object, a parent that is no readable commit, an incomplete Git read, an
/// unparsable record or an unrepresentable path is an error, never a narrower fallback.
pub(crate) async fn collect_commit_paths(
    git: &DaemonGit,
    root: &Path,
    commit: &str,
) -> Result<CommitPaths, DiffError> {
    let repo = Repo {
        git,
        cwd: root,
        timeout: GIT_TIMEOUT,
    };
    let invalid = || net_error("Git returned an invalid commit object");
    let tip = resolve_commit(&repo, commit).await?;
    // Parents come from the commit object itself: history traversal stops at a shallow
    // boundary and would present a cut commit as a root.
    let object = run_with_input(
        &repo,
        [EXACT_OBJECTS, "cat-file", "commit", tip.as_str()],
        Vec::new(),
    )
    .await?;
    let headers = CommitHeaders::parse(&object, tip.len()).ok_or_else(invalid)?;
    let mut deltas = Vec::new();
    for parent in headers.parents {
        if resolve_commit(&repo, parent).await? != parent {
            return Err(invalid());
        }
        deltas.push((parent.to_owned(), tip.clone()));
    }
    if deltas.is_empty() {
        // A genuine root: its referenced tree must itself be a stored tree object.
        let kind = run_with_input(
            &repo,
            [EXACT_OBJECTS, "cat-file", "-t", headers.tree],
            Vec::new(),
        )
        .await?;
        if kind != b"tree\n" {
            return Err(invalid());
        }
        let empty =
            run_with_input(&repo, ["hash-object", "-t", "tree", "--stdin"], Vec::new()).await?;
        let empty = object_id(empty.strip_suffix(b"\n").unwrap_or_default(), tip.len())
            .ok_or_else(invalid)?;
        deltas.push((empty.to_owned(), headers.tree.to_owned()));
    }
    let mut paths = BTreeSet::new();
    // A parent tree missing from the object store fails its diff, so the paths are unproven.
    for (base, target) in &deltas {
        let command = [
            EXACT_OBJECTS,
            "diff-tree",
            "-r",
            "--no-commit-id",
            "--name-status",
            "--no-renames",
            "--ignore-submodules=none",
            "-z",
            base.as_str(),
            target.as_str(),
            "--",
        ];
        let bytes = run_with_input(&repo, command, Vec::new()).await?;
        for (path, _) in parse_name_status(&bytes, false)? {
            paths.insert(
                String::from_utf8(path)
                    .map_err(|_| net_error("A changed Git path cannot be represented as UTF-8"))?,
            );
        }
    }
    Ok(CommitPaths {
        paths,
        committed: headers.committed,
    })
}

/// The full object id of the commit `revision` names, read without replacements.
async fn resolve_commit(repo: &Repo<'_>, revision: &str) -> Result<String, DiffError> {
    let revision = format!("{revision}^{{commit}}");
    let resolved = run_with_input(
        repo,
        [
            EXACT_OBJECTS,
            "rev-parse",
            "--verify",
            "--quiet",
            revision.as_str(),
        ],
        Vec::new(),
    )
    .await?;
    resolved
        .strip_suffix(b"\n")
        .and_then(|line| object_id(line, 0))
        .map(str::to_owned)
        .ok_or_else(|| net_error("Git returned an invalid commit id"))
}

/// `bytes` as a hex object id of `width` characters (40 or 64 when `width` is 0).
fn object_id(bytes: &[u8], width: usize) -> Option<&str> {
    let fits = match width {
        0 => matches!(bytes.len(), 40 | 64),
        width => bytes.len() == width,
    };
    if !fits || !bytes.iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    std::str::from_utf8(bytes).ok()
}

/// A stored commit object's header block: `tree`, then contiguous `parent` lines, then the
/// rest, ended by a blank line.
struct CommitHeaders<'a> {
    tree: &'a str,
    parents: Vec<&'a str>,
    committed: Option<f64>,
}

impl<'a> CommitHeaders<'a> {
    fn parse(object: &'a [u8], width: usize) -> Option<Self> {
        let end = object.windows(2).position(|pair| pair == b"\n\n")?;
        let mut lines = object[..end].split(|byte| *byte == b'\n').peekable();
        let tree = object_id(lines.next()?.strip_prefix(b"tree ")?, width)?;
        let mut parents = Vec::new();
        while let Some(parent) = lines
            .peek()
            .copied()
            .and_then(|line| line.strip_prefix(b"parent "))
        {
            parents.push(object_id(parent, width)?);
            lines.next();
        }
        let rest: Vec<&[u8]> = lines.collect();
        if rest
            .iter()
            .any(|line| line.starts_with(b"tree ") || line.starts_with(b"parent "))
        {
            return None;
        }
        // Chronology needs the canonical `author` then `committer` pair right after the parents,
        // both well framed, and no other record of either; anything else leaves it unproven.
        let committed = match rest.as_slice() {
            [author, committer, later @ ..]
                if !later.iter().any(|line| {
                    line.starts_with(b"author ") || line.starts_with(b"committer ")
                }) =>
            {
                author
                    .strip_prefix(b"author ")
                    .and_then(identity_seconds)
                    .and(
                        committer
                            .strip_prefix(b"committer ")
                            .and_then(identity_seconds),
                    )
            }
            _ => None,
        };
        Some(Self {
            tree,
            parents,
            committed,
        })
    }
}

/// The integer seconds of a `<name> <<email>> <seconds> <zone>` identity record.
fn identity_seconds(identity: &[u8]) -> Option<f64> {
    let mut fields = identity.rsplitn(3, |byte| *byte == b' ');
    let (zone, seconds, person) = (fields.next()?, fields.next()?, fields.next()?);
    let zone_valid = matches!(zone, [b'+' | b'-', digits @ ..]
        if digits.len() == 4 && digits.iter().all(u8::is_ascii_digit));
    // A non-empty name ending in a space, then `<email>` closing the record, with no other
    // angle bracket on either side.
    let angle = |byte: &u8| matches!(byte, b'<' | b'>');
    let person_valid = person.strip_suffix(b">").is_some_and(|framed| {
        framed
            .iter()
            .position(|byte| *byte == b'<')
            .is_some_and(|open| {
                let (name, email) = (&framed[..open], &framed[open + 1..]);
                name.len() > 1
                    && name.ends_with(b" ")
                    && !name.iter().any(angle)
                    && !email.iter().any(angle)
            })
    });
    let seconds_valid =
        matches!(seconds, [b'0'] | [b'1'..=b'9', ..]) && seconds.iter().all(u8::is_ascii_digit);
    if !zone_valid || !person_valid || !seconds_valid {
        return None;
    }
    // A `u64` is finite as `f64`; one out of range is unproven.
    let seconds: u64 = std::str::from_utf8(seconds).ok()?.parse().ok()?;
    Some(seconds as f64)
}

fn net_error(message: &str) -> DiffError {
    DiffError::new("git_failed", message, None)
}

async fn ancestry_order(
    repo: &Repo<'_>,
    commits: &[String],
    graph: &CommitGraph,
) -> Result<Vec<String>, DiffError> {
    if commits.len() == 1 {
        return Ok(commits.to_vec());
    }
    let base = repo
        .read(args(
            ["merge-base", "--octopus"]
                .into_iter()
                .chain(commits.iter().map(String::as_str)),
        ))
        .await?;
    let base = String::from_utf8_lossy(base.trim_ascii());
    let mut command = args(["rev-list", "--topo-order", "--reverse"]);
    command.extend(args(commits.iter().map(String::as_str)));
    if let Some(parent) = graph.parents(&base).first() {
        command.push(format!("^{parent}").into());
    }
    let history = repo.read(command).await?;
    let wanted: BTreeSet<_> = commits.iter().map(String::as_str).collect();
    let ordered: Vec<_> = String::from_utf8_lossy(&history)
        .lines()
        .filter(|line| wanted.contains(*line))
        .map(str::to_owned)
        .collect();
    if ordered.len() != commits.len() {
        return Err(net_error("Git did not return every linked commit"));
    }
    Ok(ordered)
}

async fn replay_name_status(
    repo: &Repo<'_>,
    ordered: &[String],
    graph: &CommitGraph,
) -> Result<PathChanges, DiffError> {
    let (tip, earlier) = ordered
        .split_last()
        .ok_or_else(|| net_error("No commits to replay"))?;
    // The landing's first-parent diff already contains its second-parent deliveries.
    if let [first, second, ..] = graph.parents(tip)
        && earlier
            .iter()
            .all(|sha| graph.is_ancestor(sha, second) && !graph.is_ancestor(sha, first))
    {
        let bytes = repo
            .read(args(["diff"].into_iter().chain(NAME_STATUS).chain([
                first.as_str(),
                tip,
                "--",
            ])))
            .await?;
        return parse_name_status(&bytes, true);
    }

    let (mut syncs, mut replay): (Vec<_>, Vec<_>) = ordered
        .iter()
        .partition(|sha| graph.is_sync_merge(sha, ordered));
    let merges: Vec<_> = replay
        .iter()
        .copied()
        .filter(|sha| graph.parents(sha).len() > 1)
        .collect();
    // A replayed merge absorbs links reachable exclusively through a later parent.
    let absorbed = |sha: &String| {
        merges.iter().any(|merge| {
            sha != *merge
                && graph.is_ancestor(sha, merge)
                && !graph.is_ancestor(sha, &graph.parents(merge)[0])
        })
    };
    replay.retain(|sha| !absorbed(sha));
    syncs.retain(|sha| !absorbed(sha));
    let first = replay
        .first()
        .ok_or_else(|| net_error("No commits to replay"))?;
    let index = ScratchIndex::new()?;
    let index_git = repo.git.with_index_file(&index.0.join("index"));
    let indexed = Repo {
        git: &index_git,
        ..*repo
    };
    let base = match graph.parents(first).first() {
        Some(sha) => sha.clone(),
        None => {
            let empty =
                run_with_input(repo, ["hash-object", "-t", "tree", "--stdin"], Vec::new()).await?;
            String::from_utf8_lossy(empty.trim_ascii()).into_owned()
        }
    };
    indexed.read(args(["read-tree", &base])).await?;
    for sha in replay {
        let options = [
            "--find-renames",
            "--find-copies",
            "--binary",
            "--no-ext-diff",
            "--no-textconv",
        ];
        let command = if graph.parents(sha).len() > 1 {
            args(["diff"].into_iter().chain(options).chain([
                graph.parents(sha)[0].as_str(),
                sha,
                "--",
            ]))
        } else {
            args(
                ["show", "--format="]
                    .into_iter()
                    .chain(options)
                    .chain([sha.as_str(), "--"]),
            )
        };
        let patch = repo.read(command).await?;
        if !patch.trim_ascii().is_empty() {
            run_with_input(
                &indexed,
                ["apply", "--cached", "--binary", "--whitespace=nowarn", "-"],
                patch,
            )
            .await?;
        }
    }
    let listing = indexed
        .read(args(
            ["diff", "--cached"]
                .into_iter()
                .chain(NAME_STATUS)
                .chain([base.as_str(), "--"]),
        ))
        .await?;
    let mut changes = parse_name_status(&listing, true)?;
    for sha in syncs {
        let listing = repo
            .read(args(
                ["show", "--remerge-diff", "--format="]
                    .into_iter()
                    .chain(NAME_STATUS)
                    .chain([sha.as_str(), "--"]),
            ))
            .await?;
        changes.extend(parse_name_status(&listing, true)?);
    }
    Ok(changes)
}

async fn last_touch_name_status(
    repo: &Repo<'_>,
    ordered: &[String],
    graph: &CommitGraph,
) -> Result<PathChanges, DiffError> {
    let mut changes = BTreeMap::new();
    for sha in ordered {
        let prefix: &[&str] = match graph.parents(sha).len() {
            0 | 1 => &["diff-tree", "--root", "--no-commit-id", "-r"],
            2 => &["show", "--remerge-diff", "--format="],
            _ => {
                return Err(net_error(
                    "Unsupported merge without a replayable net patch",
                ));
            }
        };
        let command =
            prefix
                .iter()
                .copied()
                .chain(["--name-status", "--no-renames", "-z", sha, "--"]);
        let bytes = run_with_input(repo, command, Vec::new()).await?;
        changes.extend(parse_name_status(&bytes, false)?);
    }
    Ok(changes.into_iter().collect())
}

async fn run_with_input<'a>(
    repo: &Repo<'_>,
    command: impl IntoIterator<Item = &'a str>,
    stdin: Vec<u8>,
) -> Result<Vec<u8>, DiffError> {
    let request = GitRequest::new(repo.cwd, command, repo.timeout).with_stdin(stdin);
    match repo.git.run(request).await {
        GitOutcome::Exited {
            code: 0,
            stdout,
            stderr,
        } if stderr.is_empty() => Ok(stdout),
        _ => Err(net_error("Git could not derive the net changes")),
    }
}

fn parse_name_status(bytes: &[u8], allow_renames: bool) -> Result<PathChanges, DiffError> {
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    let Some(records) = bytes.strip_suffix(&[0]) else {
        return Err(net_error("Git returned an incomplete name-status record"));
    };
    let mut fields = records.split(|byte| *byte == 0);
    let mut changes = Vec::new();
    while let Some(status) = fields.next() {
        let path = next_path(&mut fields)?;
        match status {
            [b'A' | b'M' | b'T'] => changes.push((path, false)),
            [b'D'] => changes.push((path, true)),
            [kind @ (b'R' | b'C'), score @ ..]
                if allow_renames && !score.is_empty() && score.iter().all(u8::is_ascii_digit) =>
            {
                if *kind == b'R' {
                    changes.push((path, true));
                }
                changes.push((next_path(&mut fields)?, false));
            }
            _ => return Err(net_error("Git returned an unsupported name-status code")),
        }
    }
    Ok(changes)
}

fn next_path<'a>(fields: &mut impl Iterator<Item = &'a [u8]>) -> Result<Vec<u8>, DiffError> {
    let path = fields
        .next()
        .ok_or_else(|| net_error("Git omitted a changed path"))?;
    if path.is_empty()
        || path.starts_with(b"/")
        || path.split(|byte| *byte == b'/').any(|part| part == b"..")
    {
        return Err(net_error("Git returned an invalid repository path"));
    }
    Ok(path.to_vec())
}

struct ScratchIndex(PathBuf);

impl ScratchIndex {
    fn new() -> Result<Self, DiffError> {
        let path = std::env::temp_dir().join(format!("gobby-net-index-{}", Uuid::new_v4()));
        let directory = std::fs::DirBuilder::new();
        #[cfg(unix)]
        let directory = {
            use std::os::unix::fs::DirBuilderExt;
            let mut directory = directory;
            directory.mode(0o700);
            directory
        };
        directory
            .create(&path)
            .map_err(|_| net_error("Cannot create a scratch Git index"))?;
        Ok(Self(path))
    }
}

impl Drop for ScratchIndex {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
