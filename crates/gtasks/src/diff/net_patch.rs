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
        let mut directory = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            directory.mode(0o700);
        }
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
