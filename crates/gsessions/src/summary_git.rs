//! Git state of the files a session edited, for its summary.

use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use gobby_core::admission::py_strip;
use gobby_core::daemon_git::{DaemonGit, GitRequest};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use serde_json::json;

use crate::analyzer::HandoffContext;
use crate::git_views::{git_output, resolve_from};

const STATE_TIMEOUT: Duration = Duration::from_secs(5);
const DIFF_TIMEOUT: Duration = Duration::from_secs(10);
const DIFF_CHARS: usize = 8_000;

/// Replace the handoff's Git status and commits with what Git says about the edited files.
///
/// A session without edits keeps the commits its transcript shows.
pub async fn enrich_git_context(git: &DaemonGit, handoff: &mut HandoffContext, workspace: &Path) {
    if handoff.files_modified.is_empty() {
        return;
    }
    let root = resolved(workspace).await;
    if let Some(reason) = missing_workspace(git, &root).await {
        handoff.git_status = reason;
        return;
    }
    handoff.git_status.clear();
    handoff.git_commits.clear();
    let edits = Edits::new(git, &handoff.files_modified, workspace, &root);
    if edits.paths.is_empty() {
        return;
    }
    let (status, commits) = tokio::join!(edits.status(), edits.commits());
    handoff.git_status = status;
    handoff.git_commits = commits;
}

/// The prompt's Git sections. All are empty for a session without edits in its workspace.
#[derive(Default)]
pub(crate) struct GitSections {
    pub(crate) status: String,
    pub(crate) file_changes: String,
    pub(crate) diff_summary: String,
}

/// Build the prompt's Git sections from a handoff that `enrich_git_context` has filled.
pub(crate) async fn git_sections(
    git: &DaemonGit,
    handoff: &mut HandoffContext,
    workspace: &Path,
) -> Result<GitSections, DomainError> {
    if handoff.files_modified.is_empty() {
        return Ok(GitSections::default());
    }
    let root = resolved(workspace).await;
    if let Some(reason) = missing_workspace(git, &root).await {
        handoff.git_status.clone_from(&reason);
        return Ok(GitSections {
            status: reason.clone(),
            file_changes: reason,
            diff_summary: String::new(),
        });
    }
    let edits = Edits::new(git, &handoff.files_modified, workspace, &root);
    // Python reads an empty path list as no limit and sends the whole workspace's changes.
    if edits.paths.is_empty() {
        return Ok(GitSections::default());
    }
    let (file_changes, diff_summary) =
        tokio::try_join!(edits.file_changes(), edits.diff_summary())?;
    let status: Vec<_> = handoff
        .git_status
        .split('\n')
        .filter(|line| {
            line.get(3..)
                .is_some_and(|path| edits.paths.iter().any(|edited| edited == path))
        })
        .collect();
    Ok(GitSections {
        status: status.join("\n"),
        file_changes,
        diff_summary,
    })
}

/// `path` with its links resolved, whether or not it exists.
async fn resolved(path: &Path) -> PathBuf {
    let given = path.to_owned();
    tokio::task::spawn_blocking(move || resolve_from(std::env::current_dir().ok()?, &given))
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| path.to_owned())
}

/// Why the workspace has no Git state, or `None` when it may have one.
async fn missing_workspace(git: &DaemonGit, root: &Path) -> Option<String> {
    let path = root.to_owned();
    let found = tokio::task::spawn_blocking(move || path.metadata()).await;
    let reason = match found.ok()? {
        Err(error) if error.kind() == ErrorKind::NotFound => "no longer exists",
        Err(_) => return None,
        Ok(_) => {
            let probe = GitRequest::new(root, ["rev-parse", "--git-dir"], STATE_TIMEOUT);
            let failure = git_output(git.run(probe).await).err()?;
            // Any other failure is no evidence that the repository is gone.
            if !failure.to_lowercase().contains("not a git repository") {
                return None;
            }
            "is not a git repository"
        }
    };
    Some(format!(
        "[git context unavailable: session workspace {reason}: {}]",
        root.display()
    ))
}

/// A relative path with `.` and `..` folded by name, or `None` when it leaves its start.
///
/// Like Git, this reads no links, so `link/../a` is `a` wherever `link` points.
fn folded(path: &Path) -> Option<String> {
    let mut names = Vec::new();
    for part in path.components() {
        match part {
            Component::Normal(name) => names.push(name.to_str()?),
            Component::CurDir => {}
            Component::ParentDir => {
                names.pop()?;
            }
            Component::Prefix(_) | Component::RootDir => return None,
        }
    }
    Some(if names.is_empty() {
        ".".into()
    } else {
        names.join("/")
    })
}

/// The edited files inside the workspace, relative to it and in the order given.
struct Edits<'a> {
    git: &'a DaemonGit,
    workspace: &'a Path,
    paths: Vec<String>,
}

impl<'a> Edits<'a> {
    /// A file is in the workspace when it is under the path as given or as resolved.
    fn new(git: &'a DaemonGit, files: &[String], workspace: &'a Path, root: &Path) -> Self {
        let mut paths = Vec::new();
        for file in files {
            let file = Path::new(file);
            let relative = if file.is_absolute() {
                file.strip_prefix(workspace)
                    .or_else(|_| file.strip_prefix(root))
            } else {
                Ok(file)
            };
            if let Some(path) = relative.ok().and_then(folded)
                && !paths.contains(&path)
            {
                paths.push(path);
            }
        }
        Self {
            git,
            workspace,
            paths,
        }
    }

    async fn run(
        &self,
        args: &[&str],
        paths: &[String],
        timeout: Duration,
    ) -> Result<String, String> {
        let args = ["--literal-pathspecs"]
            .into_iter()
            .chain(args.iter().copied())
            .chain(["--"])
            .chain(paths.iter().map(String::as_str));
        git_output(
            self.git
                .run(GitRequest::new(self.workspace, args, timeout))
                .await,
        )
    }

    async fn status(&self) -> String {
        let mut paths = self.paths.clone();
        paths.sort_unstable();
        let args = [
            "-c",
            "core.fsmonitor=false",
            "--no-optional-locks",
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
        ];
        let output = match self.run(&args, &paths, STATE_TIMEOUT).await {
            Ok(output) => output,
            Err(detail) => return format!("[git status unavailable: {detail}]"),
        };
        let mut records = output.split_terminator('\0');
        let mut lines = Vec::new();
        while let Some(record) = records.next() {
            // The old path of a rename or copy is a record of its own.
            if record
                .get(..2)
                .is_some_and(|code| code.contains(['R', 'C']))
            {
                records.next();
            }
            lines.push(record);
        }
        lines.join("\n")
    }

    async fn commits(&self) -> Vec<serde_json::Value> {
        let args = ["log", "--oneline", "-10", "--format=%H|%s"];
        self.run(&args, &self.paths, STATE_TIMEOUT)
            .await
            .unwrap_or_default()
            .lines()
            .filter_map(|line| line.split_once('|'))
            .map(|(hash, message)| json!({"hash": hash, "message": message}))
            .collect()
    }

    /// What a command printed, without the space around it. Its failure fails the summary.
    async fn required(
        &self,
        operation: &str,
        args: &[&str],
        timeout: Duration,
    ) -> Result<String, DomainError> {
        match self.run(args, &self.paths, timeout).await {
            Ok(output) => Ok(py_strip(&output).to_owned()),
            Err(detail) => Err(DomainError::new(
                DomainErrorClass::Unavailable,
                format!("{operation} unavailable: {detail}"),
            )),
        }
    }

    async fn file_changes(&self) -> Result<String, DomainError> {
        let (changed, untracked) = tokio::try_join!(
            self.required(
                "Git diff status",
                &["diff", "HEAD", "--name-status"],
                STATE_TIMEOUT
            ),
            self.required(
                "Git untracked status",
                &["ls-files", "--others", "--exclude-standard"],
                STATE_TIMEOUT
            ),
        )?;
        let mut sections = Vec::new();
        if !changed.is_empty() {
            sections.push(format!("Modified/Deleted:\n{changed}"));
        }
        if !untracked.is_empty() {
            sections.push(format!("\nUntracked:\n{untracked}"));
        }
        if sections.is_empty() {
            return Ok("No changes".into());
        }
        Ok(sections.join("\n"))
    }

    /// The diff against HEAD, or the staged diff when that one is empty.
    async fn diff_summary(&self) -> Result<String, DomainError> {
        let (mut stat, mut diff) = tokio::try_join!(
            self.required(
                "Git diff summary",
                &["diff", "HEAD", "--stat"],
                DIFF_TIMEOUT
            ),
            self.required("Git diff", &["diff", "HEAD"], DIFF_TIMEOUT),
        )?;
        if diff.is_empty() {
            diff = self
                .required("Git staged diff", &["diff", "--cached"], DIFF_TIMEOUT)
                .await?;
            if stat.is_empty() {
                stat = self
                    .required(
                        "Git staged diff summary",
                        &["diff", "--cached", "--stat"],
                        DIFF_TIMEOUT,
                    )
                    .await?;
            }
        }
        let mut sections = Vec::new();
        if !stat.is_empty() {
            sections.push(format!("### Diff Summary\n```\n{stat}\n```"));
        }
        if !diff.is_empty() {
            let omitted = diff.chars().count().saturating_sub(DIFF_CHARS);
            if omitted > 0 {
                diff = diff.chars().take(DIFF_CHARS).collect();
                diff += &format!("\n\n... (truncated, {omitted} chars omitted)");
            }
            sections.push(format!("### Actual Changes\n```diff\n{diff}\n```"));
        }
        Ok(sections.join("\n\n"))
    }
}
