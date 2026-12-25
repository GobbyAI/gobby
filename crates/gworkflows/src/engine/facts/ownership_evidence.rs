//! Git and ledger evidence shared by the staged-commit and dirty-edit facts.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Duration;

use gobby_core::git_child::{GitChildError, GitExit, GitOutput};
use serde_json::{Map, Value};

use super::reads::{CleanLedgerRelease, OwnershipReadError, PathOwners};
use super::{CheckoutChanges, FactReads, session_dirty_file_set_for_resolved_checkout};
use crate::engine::lifecycle::truthy;
use crate::engine::observers::{Read, normalize_task_edited_path};
use crate::normalize::pyre::py_strip;
use crate::seams::PathKind;

pub(super) const TIMEOUT: Duration = Duration::from_secs(10);
pub(super) type Paths = BTreeSet<String>;
pub(super) type Inspection<T> = Result<T, OwnershipReadError>;

pub(super) fn unavailable(detail: impl Into<String>) -> OwnershipReadError {
    OwnershipReadError::Unavailable(detail.into())
}

pub(super) fn git_failure(result: &Result<GitOutput, GitChildError>) -> String {
    match result {
        Err(GitChildError::TimedOut) => "timeout".into(),
        Err(GitChildError::SpawnFailed) => "failed".into(),
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let detail = py_strip(&stderr);
            if detail.is_empty() {
                "failed".into()
            } else {
                detail.into()
            }
        }
    }
}

pub(super) async fn git_paths(
    reads: &dyn FactReads,
    cwd: &str,
    args: &[&str],
) -> Inspection<Paths> {
    let mut argv = vec!["--literal-pathspecs", "-c", "core.fsmonitor=false"];
    argv.extend_from_slice(args);
    let result = reads.git(cwd, &argv, TIMEOUT).await;
    listed_paths(
        result,
        &args.iter().take(2).copied().collect::<Vec<_>>().join(" "),
    )
}

/// The NUL-separated paths in `result`; `command` names the call in its failure.
pub(super) fn listed_paths(
    result: Result<GitOutput, GitChildError>,
    command: &str,
) -> Inspection<Paths> {
    let output = match result {
        Ok(output) if output.status == GitExit::Code(0) => output.stdout,
        result => {
            let detail = git_failure(&result);
            return Err(unavailable(format!("git {command} failed: {detail}")));
        }
    };
    let output =
        std::str::from_utf8(&output).map_err(|_| unavailable("git returned a non-UTF-8 path"))?;
    Ok(output.split('\0').filter_map(normalize_path).collect())
}

fn normalize_path(path: &str) -> Option<String> {
    normalize_task_edited_path(&Value::String(path.into()))
}

pub(super) fn covers(parent: &str, child: &str) -> bool {
    parent == "."
        || parent == child
        || child
            .strip_prefix(parent.trim_end_matches('/'))
            .is_some_and(|rest| rest.starts_with('/'))
}

pub(super) fn overlaps(variables: &Map<String, Value>, root: &str) -> Paths {
    variables
        .get("worktree_shell_overlaps")
        .and_then(|value| value.get(root))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

async fn run_operation_git(
    reads: &dyn FactReads,
    root: &str,
    args: &[&str],
) -> Result<GitOutput, GitChildError> {
    let mut argv = vec!["-c", "core.fsmonitor=false"];
    argv.extend_from_slice(args);
    reads.git(root, &argv, TIMEOUT).await
}

async fn rebase_in_progress(reads: &dyn FactReads, root: &str) -> Inspection<bool> {
    let state = run_operation_git(
        reads,
        root,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--absolute-git-dir",
            "--git-common-dir",
            "--git-path",
            "rebase-merge",
            "--git-path",
            "rebase-apply",
        ],
    )
    .await;
    let output = match state {
        Ok(output) if output.status == GitExit::Code(0) => output,
        result => {
            return Err(unavailable(format!(
                "git rebase metadata probe failed: {}",
                git_failure(&result)
            )));
        }
    };
    let text = std::str::from_utf8(&output.stdout)
        .map_err(|_| unavailable("git returned non-UTF-8 operation paths"))?;
    let mut lines = text.split_terminator('\n');
    let (Some(admin), Some(common), Some(merge), Some(apply), None) = (
        lines.next(),
        lines.next(),
        lines.next(),
        lines.next(),
        lines.next(),
    ) else {
        return Err(unavailable("git returned malformed rebase metadata paths"));
    };
    let valid_dir = |value: &str| {
        Path::new(value).is_absolute()
            && !value.contains('\0')
            && !value
                .split(std::path::is_separator)
                .any(|part| matches!(part, "." | ".."))
    };
    let admin_path = Path::new(admin);
    // Rebase state belongs to this checkout's admin directory, including in linked
    // worktrees that share the common directory with other checkouts.
    if !valid_dir(admin)
        || !valid_dir(common)
        || admin_path.join("rebase-merge").as_os_str() != merge
        || admin_path.join("rebase-apply").as_os_str() != apply
    {
        return Err(unavailable("git returned malformed rebase metadata paths"));
    }
    let kinds = reads.path_kinds(Some(admin), &[merge, apply]).await?;
    if kinds.len() != 2
        || kinds
            .iter()
            .any(|kind| !matches!(kind, PathKind::Dir | PathKind::Missing))
    {
        return Err(unavailable("cannot inspect rebase state directories"));
    }
    Ok(kinds.contains(&PathKind::Dir))
}

pub(super) async fn operation_paths(reads: &dyn FactReads, root: &str) -> Inspection<Paths> {
    let mut paths = Paths::new();
    let mut in_progress = false;
    let present = |reference| async move {
        run_operation_git(reads, root, &["rev-parse", "-q", "--verify", reference])
            .await
            .is_ok_and(|output| output.status == GitExit::Code(0))
    };
    if present("MERGE_HEAD").await {
        in_progress = true;
        let args: &[&str] =
            match run_operation_git(reads, root, &["merge-base", "HEAD", "MERGE_HEAD"]).await {
                Ok(output) if output.status == GitExit::Code(0) => &[
                    "diff",
                    "--name-only",
                    "--no-renames",
                    "-z",
                    "HEAD...MERGE_HEAD",
                ],
                Ok(output) if output.status == GitExit::Code(1) => {
                    &["ls-tree", "-r", "--name-only", "-z", "MERGE_HEAD"]
                }
                result => {
                    return Err(unavailable(format!(
                        "git merge-base failed: {}",
                        git_failure(&result)
                    )));
                }
            };
        paths.extend(git_paths(reads, root, args).await?);
    }
    let mut refs = vec!["CHERRY_PICK_HEAD", "REVERT_HEAD"];
    if rebase_in_progress(reads, root).await? {
        refs.push("REBASE_HEAD");
    }
    for reference in refs {
        if present(reference).await {
            in_progress = true;
            paths.extend(
                git_paths(
                    reads,
                    root,
                    &[
                        "diff-tree",
                        "--root",
                        "--no-commit-id",
                        "--name-only",
                        "-r",
                        "--no-renames",
                        "-z",
                        "--diff-merges=first-parent",
                        reference,
                    ],
                )
                .await?,
            );
        }
    }
    if in_progress {
        let conflicted = reads.conflicted_paths(root).await;
        paths.extend(listed_paths(conflicted, "diff --name-only")?);
    }
    Ok(paths)
}

pub(super) async fn operation_exemptions(
    reads: &dyn FactReads,
    variables: &Map<String, Value>,
    root: &str,
    paths: &Paths,
    owners: &PathOwners,
    overlaps: Paths,
) -> Inspection<(Paths, Paths)> {
    let Some(entry) = variables
        .get("git_operation_ownership")
        .and_then(|value| value.get(root))
        .and_then(Value::as_object)
    else {
        return Ok((Paths::new(), Paths::new()));
    };
    let Some(started_at) = entry
        .get("started_at")
        .and_then(Value::as_f64)
        .filter(|_| !truthy(entry.get("pending")))
    else {
        return Ok((Paths::new(), Paths::new()));
    };
    let identity = reads.operation_identity(root).await?;
    let stored = entry.get("identity").and_then(Value::as_str);
    let Some(hashes) = entry
        .get("hashes")
        .and_then(Value::as_object)
        .filter(|_| identity.is_some() && identity.as_deref() == stored)
    else {
        return Ok((Paths::new(), Paths::new()));
    };
    let mut protected = overlaps;
    protected.extend(
        paths
            .iter()
            .filter(|path| {
                owners.iter().any(|(held, holders)| {
                    (covers(held, path) || covers(path, held))
                        && holders.iter().any(|owner| {
                            owner
                                .edited_at
                                .is_none_or(|edited_at| edited_at >= started_at)
                        })
                })
            })
            .cloned(),
    );
    let candidates: Paths = paths
        .difference(&protected)
        .filter(|path| hashes.get(path.as_str()).and_then(digest_value).is_some())
        .cloned()
        .collect();
    let digests = fingerprints(reads, root, &candidates).await;
    let exempt = candidates
        .into_iter()
        .filter(|path| digest_matches(digests.get(path), hashes.get(path).and_then(digest_value)))
        .collect();
    Ok((exempt, protected))
}

pub(super) async fn current_owned_paths(
    reads: &dyn FactReads,
    variables: &Map<String, Value>,
    session_id: &str,
    root: &str,
) -> Inspection<Paths> {
    let Some(canonical_root) = ownership_checkout_root(reads, root).await? else {
        return Ok(Paths::new());
    };
    let dirty = session_dirty_file_set_for_resolved_checkout(variables, Some(&canonical_root));
    let mut owned = recorded_task_paths(reads, variables, &canonical_root, &dirty).await;
    let matching = recorded_unclaimed_paths(reads, variables, &canonical_root, &dirty).await;
    if !matching.is_empty() {
        let held = reads
            .live_path_owners(root, session_id, Some(&matching))
            .await?;
        owned.extend(
            matching
                .into_iter()
                .filter(|path| !covered_by_holder(path, &held)),
        );
    }
    Ok(owned)
}

pub(super) async fn ownership_checkout_root(
    reads: &dyn FactReads,
    root: &str,
) -> Inspection<Option<String>> {
    match reads.checkout_root(root).await {
        Read::Available(root) => Ok(Some(root)),
        Read::Missing => Ok(None),
        Read::Unavailable => Err(unavailable("checkout ownership root unavailable")),
    }
}

pub(super) fn covered_by_holder(path: &str, holders: &PathOwners) -> bool {
    holders.keys().any(|holder| covers(holder, path))
}

pub(super) fn scope_owners(owners: &PathOwners, candidates: &Paths, current: &Paths) -> PathOwners {
    let mut scoped = PathOwners::new();
    for (owned, holders) in owners {
        for path in candidates {
            let scope = if owned != path && covers(owned, path) {
                if current.iter().any(|own| covers(own, path)) {
                    continue;
                }
                path
            } else if covers(path, owned) {
                owned
            } else {
                continue;
            };
            let entries = scoped.entry(scope.clone()).or_default();
            for holder in holders {
                let mut holder = holder.clone();
                holder.path.clone_from(scope);
                if !entries.contains(&holder) {
                    entries.push(holder);
                }
            }
        }
    }
    for holders in scoped.values_mut() {
        holders.sort_by(|a, b| (&a.session_ref, &a.task_ref).cmp(&(&b.session_ref, &b.task_ref)));
    }
    scoped
}

pub(super) async fn recorded_task_paths(
    reads: &dyn FactReads,
    variables: &Map<String, Value>,
    canonical_root: &str,
    dirty: &Paths,
) -> Paths {
    let records: Vec<_> = variables
        .get("task_edited_checkout_hashes")
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(|tasks| tasks.values())
        .filter_map(|task| task.get(canonical_root).and_then(Value::as_object))
        .map(|entries| {
            entries
                .iter()
                .filter_map(|(path, digest)| Some((normalize_path(path)?, digest_value(digest)?)))
                .collect::<BTreeMap<_, _>>()
        })
        .collect();
    let recorded: Paths = dirty
        .iter()
        .filter(|path| records.iter().any(|entries| entries.contains_key(*path)))
        .cloned()
        .collect();
    let digests = fingerprints(reads, canonical_root, &recorded).await;
    recorded
        .into_iter()
        .filter(|path| {
            records
                .iter()
                .any(|record| digest_matches(digests.get(path), record.get(path).copied()))
        })
        .collect()
}

pub(super) async fn recorded_unclaimed_paths(
    reads: &dyn FactReads,
    variables: &Map<String, Value>,
    canonical_root: &str,
    dirty: &Paths,
) -> Paths {
    let active_claim = variables
        .get("active_task_id")
        .and_then(Value::as_str)
        .is_some_and(|id| {
            variables
                .get("claimed_tasks")
                .and_then(Value::as_object)
                .is_some_and(|tasks| tasks.contains_key(id))
        });
    let Some(unclaimed) = variables
        .get("session_unclaimed_edits")
        .and_then(|value| value.get(canonical_root))
        .and_then(Value::as_object)
        .filter(|_| active_claim)
    else {
        return Paths::new();
    };
    let recorded: Paths = dirty
        .iter()
        .filter(|path| unclaimed.get(*path).is_some_and(Value::is_object))
        .cloned()
        .collect();
    let hashes = fingerprints(reads, canonical_root, &recorded).await;
    recorded
        .into_iter()
        .filter(|path| {
            let expected = unclaimed.get(path).and_then(|entry| entry.get("digest"));
            digest_matches(hashes.get(path), expected.map_or(Some(None), digest_value))
        })
        .collect()
}

pub(super) async fn fingerprints(
    reads: &dyn FactReads,
    root: &str,
    paths: &Paths,
) -> BTreeMap<String, Read<Option<String>>> {
    if paths.is_empty() {
        BTreeMap::new()
    } else {
        reads.file_fingerprints(root, paths).await
    }
}

pub(super) fn digest_value(value: &Value) -> Option<Option<&str>> {
    match value {
        Value::Null => Some(None),
        Value::String(hash) => Some(Some(hash)),
        _ => None,
    }
}

pub(super) fn digest_matches(
    actual: Option<&Read<Option<String>>>,
    expected: Option<Option<&str>>,
) -> bool {
    matches!((actual, expected), (Some(Read::Available(actual)), Some(expected)) if actual.as_deref() == expected)
}

pub(super) async fn dirty_paths(
    reads: &dyn FactReads,
    root: &str,
    paths: &Paths,
) -> Inspection<Paths> {
    if paths.is_empty() {
        return Ok(Paths::new());
    }
    let paths: Vec<_> = paths.iter().map(String::as_str).collect();
    let output = reads
        .changed_paths(root, CheckoutChanges::Status(&paths))
        .await
        .ok()
        .filter(|output| output.status == GitExit::Code(0))
        .ok_or_else(|| unavailable("git status unavailable for owned paths"))?;
    read_status_paths(&output.stdout)
        .map(|paths| {
            paths
                .iter()
                .filter_map(|path| normalize_path(path))
                .collect()
        })
        .ok_or_else(|| unavailable("git status unavailable for owned paths"))
}

/// Read literal paths, including both sides of renames and copies, from porcelain v1 status.
pub fn read_status_paths(stdout: &[u8]) -> Option<BTreeSet<String>> {
    if stdout.is_empty() {
        return Some(Paths::new());
    }
    let stdout = std::str::from_utf8(stdout).ok()?.strip_suffix('\0')?;
    let mut paths = Paths::new();
    let mut records = stdout.split('\0');
    while let Some(record) = records.next() {
        let bytes = record.as_bytes();
        if bytes.len() < 4 || bytes[2] != b' ' {
            return None;
        }
        paths.insert(record.get(3..)?.to_owned());
        if bytes[..2].iter().any(|byte| matches!(byte, b'R' | b'C')) {
            let original = records.next().filter(|record| !record.is_empty())?;
            paths.insert(original.to_owned());
        }
    }
    Some(paths)
}

pub(super) fn clean_ledger_releases(
    root: &str,
    scoped: &PathOwners,
    dirty: &Paths,
) -> Vec<CleanLedgerRelease> {
    let mut releases: Vec<CleanLedgerRelease> = Vec::new();
    for (path, holders) in scoped {
        if dirty.iter().any(|child| covers(path, child)) {
            continue;
        }
        for owner in holders {
            if let Some(release) = releases
                .iter_mut()
                .find(|entry| entry.owner_session_id == owner.owner_session_id)
            {
                release.paths.insert(path.clone());
            } else {
                releases.push(CleanLedgerRelease {
                    owner_session_id: owner.owner_session_id.clone(),
                    checkout_root: root.into(),
                    paths: Paths::from([path.clone()]),
                });
            }
        }
    }
    releases
}
