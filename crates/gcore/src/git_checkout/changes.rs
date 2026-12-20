//! Which paths of a checkout changed, its submodules included.
//!
//! A submodule's own files are never read. It is compared by the commit its `HEAD` names.

use std::ffi::OsStr;
use std::fs;
use std::io::ErrorKind;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use super::{Checkout, REF_TIMEOUT, STATUS_TIMEOUT, Unavailable, clean_git, success};
use crate::git_child::run_git_in_held_directory;

const GITLINK_MODE: &[u8] = b"160000";

/// One path with its two `git status` columns: the index against `HEAD`, then the worktree
/// against the index. An untracked path has `?` in both.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangedPath {
    pub index: u8,
    pub worktree: u8,
    pub path: Vec<u8>,
}

impl Checkout {
    /// The paths that differ from the index or `HEAD`, with the untracked ones if asked for.
    /// `paths` are literal, from the checkout root, and narrow the answer unless empty. A rename
    /// is a deletion and an addition. A submodule is listed when its commit differs, or when it
    /// is initialized and its commit cannot be read.
    pub async fn changed_paths(
        &self,
        untracked: bool,
        paths: &[&str],
    ) -> Result<Vec<ChangedPath>, Unavailable> {
        let untracked = if untracked {
            "--untracked-files=all"
        } else {
            "--untracked-files=no"
        };
        // `all` also hides a staged change of a submodule. Without one in the index there is none
        // to enter, and `dirty` still lists a submodule whose removal is staged.
        let submodules = if self.holds_gitlink {
            "--ignore-submodules=all"
        } else {
            "--ignore-submodules=dirty"
        };
        let status = [
            "status",
            "--porcelain=v1",
            "-z",
            untracked,
            "--no-renames",
            submodules,
        ];
        let output = self.run(&narrowed(&status, paths), STATUS_TIMEOUT).await?;
        let mut changed = status_records(&success(output)?)?;
        if self.holds_gitlink {
            self.add_staged_submodules(&mut changed, paths).await?;
            self.add_worktree_submodules(&mut changed, paths).await?;
        }
        Ok(changed)
    }

    /// The paths a Git operation left conflicted.
    pub async fn conflicted_paths(&self) -> Result<Vec<Vec<u8>>, Unavailable> {
        let output = self
            .run(&["ls-files", "--unmerged", "-z"], STATUS_TIMEOUT)
            .await?;
        let mut paths = index_records(&success(output)?)?
            .into_iter()
            .map(|entry| entry.path)
            .collect::<Vec<_>>();
        // One record per stage, in path order.
        paths.dedup();
        Ok(paths)
    }

    async fn add_staged_submodules(
        &self,
        changed: &mut Vec<ChangedPath>,
        paths: &[&str],
    ) -> Result<(), Unavailable> {
        let staged = [
            "diff",
            "--cached",
            "--raw",
            "-z",
            "--no-renames",
            "--ignore-submodules=dirty",
        ];
        let output = self.run(&narrowed(&staged, paths), STATUS_TIMEOUT).await?;
        let stdout = success(output)?;
        let mut fields = nul_terminated(&stdout)?;
        // `:<old mode> <new mode> <old id> <new id> <letter>`, then the path.
        while let Some(record) = fields.next() {
            let path = fields.next().ok_or(Unavailable)?;
            let mut words = record
                .strip_prefix(b":")
                .ok_or(Unavailable)?
                .split(|&byte| byte == b' ');
            let modes = [words.next(), words.next()];
            let letter = words.nth(2).and_then(<[u8]>::first).ok_or(Unavailable)?;
            if modes.contains(&Some(GITLINK_MODE)) {
                merge(changed, *letter, b' ', path);
            }
        }
        Ok(())
    }

    async fn add_worktree_submodules(
        &self,
        changed: &mut Vec<ChangedPath>,
        paths: &[&str],
    ) -> Result<(), Unavailable> {
        let output = self
            .run(
                &narrowed(&["ls-files", "--stage", "-z"], paths),
                STATUS_TIMEOUT,
            )
            .await?;
        for entry in index_records(&success(output)?)? {
            if entry.mode != GITLINK_MODE {
                continue;
            }
            if entry.conflicted {
                merge(changed, b'U', b'U', &entry.path);
            } else if let Some(letter) = self.submodule_change(&entry).await {
                merge(changed, b' ', letter, &entry.path);
            }
        }
        Ok(())
    }

    /// How the submodule folder differs from its index entry; `None` when it does not, which
    /// includes a submodule that was never initialized.
    async fn submodule_change(&self, entry: &IndexRecord) -> Option<u8> {
        let folder = self.root_path.join(OsStr::from_bytes(&entry.path));
        match fs::symlink_metadata(&folder) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => return Some(b'T'),
            Err(error) if is_absent(error.kind()) => return Some(b'D'),
            Err(_) => return Some(b'M'),
        }
        if fs::symlink_metadata(folder.join(".git")).is_err_and(|error| is_absent(error.kind())) {
            return None;
        }
        let head = submodule_head(&folder).await.ok();
        (head.as_deref() != Some(&entry.oid)).then_some(b'M')
    }
}

/// The commit `HEAD` names in the repository whose worktree is `folder` itself.
async fn submodule_head(folder: &Path) -> Result<Vec<u8>, Unavailable> {
    let held = crate::held_directory::open(folder).map_err(|_| Unavailable)?;
    let mut command = clean_git();
    command.args(["rev-parse", "--show-toplevel", "HEAD"]);
    let start = OwnedFd::from(held.try_clone().map_err(|_| Unavailable)?);
    let output = run_git_in_held_directory(&start, command, REF_TIMEOUT)
        .await
        .map_err(|_| Unavailable)?;
    let stdout = success(output)?;
    let text = stdout.strip_suffix(b"\n").ok_or(Unavailable)?;
    let split = text
        .iter()
        .rposition(|&byte| byte == b'\n')
        .ok_or(Unavailable)?;
    // With an unusable `.git` entry Git answers for a repository further up.
    let toplevel = Path::new(OsStr::from_bytes(&text[..split]));
    crate::held_directory::still_names(toplevel, &held)
        .then(|| text[split + 1..].to_vec())
        .ok_or(Unavailable)
}

/// Adds the columns of one submodule path to its tracked record, or a new record.
fn merge(changed: &mut Vec<ChangedPath>, index: u8, worktree: u8, path: &[u8]) {
    let known = changed
        .iter_mut()
        .find(|change| change.index != b'?' && change.path == path);
    let Some(change) = known else {
        changed.push(ChangedPath {
            index,
            worktree,
            path: path.to_vec(),
        });
        return;
    };
    if index != b' ' {
        change.index = index;
    }
    if worktree != b' ' {
        change.worktree = worktree;
    }
}

/// The records of `git status --porcelain=v1 -z --no-renames`.
pub(super) fn status_records(stdout: &[u8]) -> Result<Vec<ChangedPath>, Unavailable> {
    nul_terminated(stdout)?
        .map(|record| match record {
            [index, worktree, b' ', path @ ..] if !path.is_empty() => Ok(ChangedPath {
                index: *index,
                worktree: *worktree,
                path: path.to_vec(),
            }),
            _ => Err(Unavailable),
        })
        .collect()
}

struct IndexRecord {
    mode: Vec<u8>,
    oid: Vec<u8>,
    conflicted: bool,
    path: Vec<u8>,
}

/// The records of `git ls-files --stage -z`: `<mode> <id> <stage>`, a tab, then the path.
fn index_records(stdout: &[u8]) -> Result<Vec<IndexRecord>, Unavailable> {
    nul_terminated(stdout)?
        .map(|record| {
            let tab = record
                .iter()
                .position(|&byte| byte == b'\t')
                .ok_or(Unavailable)?;
            let mut words = record[..tab].split(|&byte| byte == b' ');
            let (Some(mode), Some(oid), Some(stage)) = (words.next(), words.next(), words.next())
            else {
                return Err(Unavailable);
            };
            Ok(IndexRecord {
                mode: mode.to_vec(),
                oid: oid.to_vec(),
                conflicted: stage != b"0",
                path: record[tab + 1..].to_vec(),
            })
        })
        .collect()
}

/// The fields of `stdout`; unavailable when the last one is cut short.
fn nul_terminated(stdout: &[u8]) -> Result<impl Iterator<Item = &[u8]>, Unavailable> {
    let body = match stdout {
        [] => None,
        _ => Some(stdout.strip_suffix(b"\0").ok_or(Unavailable)?),
    };
    Ok(body
        .into_iter()
        .flat_map(|body| body.split(|&byte| byte == 0)))
}

fn narrowed<'a>(args: &[&'a str], paths: &[&'a str]) -> Vec<&'a str> {
    [args, &["--"], paths].concat()
}

fn is_absent(kind: ErrorKind) -> bool {
    matches!(kind, ErrorKind::NotFound | ErrorKind::NotADirectory)
}
