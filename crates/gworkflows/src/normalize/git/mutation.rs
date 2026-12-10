//! Git writes and the positional checkout probe (`_normalization_git.py:198-307,427-651`).

use super::apply::ApplyRewriteScope;
use super::{git_add_positional_args_after, git_command_parts, git_option_flags, git_restore_positional_args_after, set};
use crate::normalize::operands::shell_positional_args_after;
use crate::normalize::paths::rebase_shell_paths;
use crate::normalize::segments::{SegmentKind, ShellSegmentMetadata};
use crate::normalize::shell::{SCRIPT_LIKE, contains_unexpanded_shell_reference, looks_path_target};
use crate::seams::{CheckoutReadError, CheckoutReads, LocalProof, NodeCheckoutBackend, PathKind};
use gobby_core::git_child::{GitChildError, GitExit, GitOutput};
use serde_json::{Map, Value};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Each `rev-parse` or `ls-files` probe gets one second (`_normalization_git.py:227,252`).
const PROBE_TIMEOUT: Duration = Duration::from_secs(1);

fn metadata(kind: SegmentKind, paths: Vec<String>, repo_mutation: bool) -> ShellSegmentMetadata {
    let mut metadata = ShellSegmentMetadata::new(kind);
    metadata.paths = paths;
    metadata.repo_mutation = repo_mutation;
    metadata
}

fn unscoped_write() -> ShellSegmentMetadata {
    metadata(SegmentKind::Write, Vec::new(), true)
}

fn strings(values: &[String]) -> Value {
    Value::Array(values.iter().cloned().map(Value::String).collect())
}

fn root_string(root: &Path) -> String {
    root.to_string_lossy().into_owned()
}

/// A probe the node could not answer is Python's `OSError`: the path mode is unknown.
fn unanswered<T>(result: Result<T, CheckoutReadError>) -> Result<Option<T>, CheckoutReadError> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(CheckoutReadError::Unavailable(_)) => Ok(None),
        Err(error) => Err(error),
    }
}

/// `returncode` handling of one probe; a spawn failure or timeout leaves it unknown.
fn probe_status(output: &Result<GitOutput, GitChildError>) -> Option<i32> {
    match output {
        Ok(GitOutput {
            status: GitExit::Code(code),
            ..
        }) => Some(*code),
        _ => None,
    }
}

fn os_args(words: &[&str], paths: &[String]) -> Vec<OsString> {
    words
        .iter()
        .map(OsString::from)
        .chain(paths.iter().map(OsString::from))
        .collect()
}

/// Prove path mode, including an indexed file missing from the filesystem.
///
/// `Some(true)` is a path checkout, `Some(false)` a revision checkout, and `None` an
/// unknown mode, which the caller turns into an unscoped write.
pub(crate) fn positional_checkout_is_path<B: NodeCheckoutBackend>(
    paths: &[String],
    cwd: &str,
    branch_candidate: Option<&str>,
    reads: &mut CheckoutReads<'_, B>,
) -> Result<Option<bool>, CheckoutReadError> {
    if paths.len() > 1 {
        return Ok(Some(true));
    }
    if paths.is_empty() {
        return Ok(Some(false));
    }
    let directory = Path::new(cwd);
    if let Some(branch) = branch_candidate {
        let revision = if branch == "-" { "@{-1}" } else { branch };
        let args = os_args(
            &[
                "-c",
                "core.fsmonitor=false",
                "rev-parse",
                "--verify",
                "--quiet",
                "--end-of-options",
                &format!("{revision}^{{commit}}"),
            ],
            &[],
        );
        let Some(output) = unanswered(reads.run_git(directory, &args, None, PROBE_TIMEOUT))? else {
            return Ok(None);
        };
        match probe_status(&output) {
            Some(0) => return Ok(Some(false)),
            Some(1) => {}
            _ => return Ok(None),
        }
    }
    if reads.node_origin() {
        let Some(facts) = unanswered(reads.path_facts(Some(cwd), paths, None))? else {
            return Ok(None);
        };
        let kinds: Vec<PathKind> = facts.files.iter().map(|fact| fact.kind).collect();
        if kinds
            .iter()
            .any(|kind| matches!(kind, PathKind::File | PathKind::Dir | PathKind::Other))
        {
            return Ok(Some(true));
        }
        if kinds.contains(&PathKind::Outside) {
            // Fail closed: an outside path may exist, and None makes the caller write.
            return Ok(None);
        }
    } else {
        let candidates: Vec<PathBuf> = paths.iter().map(PathBuf::from).collect();
        if reads.local_path_exists(directory, &candidates) == LocalProof::Proven(true) {
            return Ok(Some(true));
        }
    }
    let args = os_args(
        &[
            "-c",
            "core.fsmonitor=false",
            "--literal-pathspecs",
            "ls-files",
            "--cached",
            "-z",
            "--",
        ],
        paths,
    );
    // Inspect the proven checkout, never an inherited repository selector.
    let Some(output) = unanswered(reads.run_git(directory, &args, None, PROBE_TIMEOUT))? else {
        return Ok(None);
    };
    Ok(match (&output, probe_status(&output)) {
        (Ok(output), Some(0)) => Some(!output.stdout.is_empty()),
        _ => None,
    })
}

/// `checkout_root(_checkout_probe(git_cwd))` when the Git cwd is proven, else None.
fn proven_root<B: NodeCheckoutBackend>(
    git_cwd: Option<&str>,
    unknown: bool,
    reads: &mut CheckoutReads<'_, B>,
) -> Result<Option<PathBuf>, CheckoutReadError> {
    match git_cwd {
        Some(git_cwd) if !git_cwd.is_empty() && !unknown => {
            let probe = reads.checkout_probe(git_cwd)?;
            reads.checkout_root(&probe)
        }
        _ => Ok(None),
    }
}

/// Classify Git writes; explicit selectors that lack proof fail closed. `apply_scope`
/// is the Bash tool layer's patch-read grant for a literal `git apply`.
pub(crate) fn classify_git_mutation<B: NodeCheckoutBackend>(
    parts: &[String],
    cwd: Option<&str>,
    base_cwd: Option<&Path>,
    apply_scope: ApplyRewriteScope,
    reads: &mut CheckoutReads<'_, B>,
) -> Result<Option<ShellSegmentMetadata>, CheckoutReadError> {
    let (parts, git_cwd, unknown) = git_command_parts(parts, cwd, base_cwd);
    let git_cwd = git_cwd.as_deref();
    let operation = parts.get(1).map_or("", String::as_str);
    let arguments = parts.get(2..).unwrap_or_default();
    let has = |words: &[&str]| arguments.iter().any(|word| words.contains(&word.as_str()));
    if operation == "switch" || (operation == "checkout" && !has(&["--"])) {
        return classify_checkout(&parts, operation, git_cwd, unknown, reads).map(Some);
    }
    if matches!(operation, "rm" | "mv") {
        let mut skip_value = false;
        for argument in arguments {
            if skip_value {
                skip_value = false;
            } else if argument == "--" {
                break;
            } else if argument == "--pathspec-from-file" && operation == "rm" {
                skip_value = true;
            } else if argument == "--dry-run"
                || (argument.starts_with('-')
                    && !argument.starts_with("--")
                    && argument[1..].contains('n'))
            {
                return Ok(Some(ShellSegmentMetadata::new(SegmentKind::Execute)));
            }
        }
    }
    let recovery = has(&["--quit", "--skip", "--continue", "--abort"]);
    let (restore_flags, proven_restore_options) = if operation == "restore" {
        git_option_flags(
            arguments,
            &["-s", "--source", "--pathspec-from-file"],
            &[
                "--source",
                "--staged",
                "--worktree",
                "--pathspec-from-file",
                "--pathspec-file-nul",
                "--ours",
                "--theirs",
            ],
        )
    } else {
        Default::default()
    };
    if operation == "restore" && !proven_restore_options {
        let root = proven_root(git_cwd, unknown, reads)?;
        let paths = root.as_deref().map(root_string).into_iter().collect();
        return Ok(Some(metadata(SegmentKind::Write, paths, true)));
    }
    let flag = |name: &str| restore_flags.contains(name);
    if operation == "restore" && (flag("-S") || flag("--staged")) && !(flag("-W") || flag("--worktree"))
    {
        return Ok(Some(metadata(SegmentKind::Execute, Vec::new(), true)));
    }
    if operation == "apply" {
        // Only the Bash tool layer grants the patch read, together with the rewrite that
        // consumes the checked text; every other caller passes Denied.
        // The root serves only the patch proof, so a form that reads no patch, a denied
        // scope or a node origin makes no root lookup and no backend I/O.
        let (flags, operands) = match super::apply::apply_without_patch(arguments, unknown) {
            Ok(parsed) => parsed,
            Err(metadata) => return Ok(Some(*metadata)),
        };
        let root = if apply_scope == ApplyRewriteScope::Granted && !reads.node_origin() {
            proven_root(git_cwd, unknown, reads)?
        } else {
            None
        };
        return Ok(Some(super::apply::classify_patch_apply(
            &flags,
            &operands,
            arguments,
            git_cwd,
            root.as_deref(),
            apply_scope,
            reads,
        )));
    }
    if matches!(operation, "add" | "checkout" | "restore" | "rm" | "mv") {
        return classify_path_operation(&parts, operation, git_cwd, unknown, &restore_flags, reads)
            .map(Some);
    }
    let mut operation_extra = Map::new();
    if matches!(operation, "merge" | "rebase" | "cherry-pick" | "revert" | "pull")
        && let Some(root) = proven_root(git_cwd, unknown, reads)?
    {
        operation_extra.insert(
            "canonical_git_operation_roots".into(),
            strings(&[root_string(&root)]),
        );
    }
    if operation == "revert" || (operation == "cherry-pick" && recovery) {
        if let Some(git_cwd) = git_cwd.filter(|git_cwd| !unknown && !git_cwd.is_empty() && recovery)
        {
            let mut extra = operation_extra;
            extra.insert("canonical_edit_file_paths".into(), Value::Array(Vec::new()));
            extra.insert(
                "canonical_git_sequencer_scope_paths".into(),
                strings(&[git_cwd.to_owned()]),
            );
            let mut result = metadata(SegmentKind::Write, vec![git_cwd.to_owned()], true);
            result.extra = Some(extra);
            return Ok(Some(result));
        }
        let mut result = unscoped_write();
        result.extra = Some(operation_extra);
        return Ok(Some(result));
    }
    if !operation_extra.is_empty() {
        let mut result = metadata(SegmentKind::Execute, Vec::new(), true);
        result.extra = Some(operation_extra);
        return Ok(Some(result));
    }
    Ok(None)
}

/// `git switch`, and `git checkout` without a `--` separator.
fn classify_checkout<B: NodeCheckoutBackend>(
    parts: &[String],
    operation: &str,
    git_cwd: Option<&str>,
    unknown: bool,
    reads: &mut CheckoutReads<'_, B>,
) -> Result<ShellSegmentMetadata, CheckoutReadError> {
    let arguments = parts.get(2..).unwrap_or_default();
    let has = |words: &[&str]| arguments.iter().any(|word| words.contains(&word.as_str()));
    let checkout = operation == "checkout";
    let operands = shell_positional_args_after(
        parts,
        2,
        "",
        Some(&set(&["-b", "-B", "--orphan"])),
        None,
    );
    if checkout
        && operands
            .iter()
            .any(|operand| operand.starts_with('~') || operand.contains(SCRIPT_LIKE))
    {
        return Ok(unscoped_write());
    }
    if checkout
        && arguments.iter().any(|argument| {
            matches!(argument.as_str(), "-p" | "--patch" | "--pathspec-from-file")
                || argument.starts_with("--pathspec-from-file=")
                || (argument.starts_with('-')
                    && !argument.starts_with("--")
                    && argument[1..].contains('p'))
                || argument.contains(['*', '?', '['])
                || argument.starts_with(':')
                || contains_unexpanded_shell_reference(argument)
        })
    {
        return Ok(unscoped_write());
    }
    let supported_long_options: &[&str] = if checkout {
        &[
            "--force",
            "--detach",
            "--orphan",
            "--pathspec-from-file",
            "--merge",
            "--ours",
            "--theirs",
        ]
    } else {
        &[
            "--force",
            "--discard-changes",
            "--detach",
            "--orphan",
            "--create",
            "--force-create",
            "--merge",
        ]
    };
    let (flags, proven_options) = git_option_flags(
        arguments,
        &[
            "-b",
            "-B",
            "-c",
            "-C",
            "--orphan",
            "--pathspec-from-file",
            "--create",
            "--force-create",
        ],
        supported_long_options,
    );
    let forced = !proven_options
        || ["-f", "--force", "--discard-changes", "-m", "--merge"]
            .iter()
            .any(|flag| flags.contains(*flag));
    let head_checkout = checkout && matches!(arguments, [only] if only == "HEAD");
    let Some(root) = proven_root(git_cwd, unknown, reads)? else {
        if (operation == "switch" || head_checkout) && !forced && !unknown {
            return Ok(ShellSegmentMetadata::new(SegmentKind::Execute));
        }
        return Ok(unscoped_write());
    };
    // A proven root implies a proven, non-empty Git cwd.
    let git_cwd = git_cwd.unwrap_or_default();
    let root = root_string(&root);
    let mut extra = Map::new();
    extra.insert("canonical_edit_file_paths".into(), Value::Array(Vec::new()));
    if forced {
        extra.insert(
            "canonical_git_force_checkout_roots".into(),
            strings(std::slice::from_ref(&root)),
        );
        extra.insert("canonical_git_checkout_mutation".into(), Value::Bool(true));
        extra.insert("canonical_dirty_edit_paths".into(), strings(std::slice::from_ref(&root)));
        let mut result = metadata(SegmentKind::Write, vec![root], true);
        result.extra = Some(extra);
        return Ok(result);
    }
    // A positional checkout operand can be either a revision or a path, even a tracked
    // file deleted on disk. Retain checkout ownership checks when only the containing
    // worktree root can be proven.
    let checked_paths =
        checkout && !operands.is_empty() && !head_checkout && !has(&["-b", "-B", "--orphan"]);
    if checked_paths {
        extra.insert("canonical_git_checkout_mutation".into(), Value::Bool(true));
    }
    let positional_paths = if checked_paths {
        rebase_shell_paths(&operands, Some(git_cwd))
    } else {
        Vec::new()
    };
    // Content checkout ownership follows literal operands. Revision checkout uses Git's
    // conflict handling and the forced worktree-root check.
    extra.insert("canonical_dirty_edit_paths".into(), strings(&positional_paths));
    let branch_candidate = (checked_paths && operands.len() == 1 && !has(&["--ours", "--theirs"]))
        .then(|| operands[0].as_str());
    let Some(path_checkout) =
        positional_checkout_is_path(&positional_paths, git_cwd, branch_candidate, reads)?
    else {
        let mut result = unscoped_write();
        result.extra = Some(extra);
        return Ok(result);
    };
    if !path_checkout {
        extra.insert("canonical_dirty_edit_paths".into(), Value::Array(Vec::new()));
    }
    let (kind, paths) = if path_checkout {
        (SegmentKind::Write, positional_paths)
    } else {
        (SegmentKind::Execute, vec![root])
    };
    let mut result = metadata(kind, paths, checked_paths);
    result.extra = Some(extra);
    Ok(result)
}

/// `git add`, `restore`, `rm`, `mv`, and `checkout` with a `--` separator.
fn classify_path_operation<B: NodeCheckoutBackend>(
    parts: &[String],
    operation: &str,
    git_cwd: Option<&str>,
    unknown: bool,
    restore_flags: &std::collections::BTreeSet<String>,
    reads: &mut CheckoutReads<'_, B>,
) -> Result<ShellSegmentMetadata, CheckoutReadError> {
    if unknown {
        return Ok(unscoped_write());
    }
    let arguments = parts.get(2..).unwrap_or_default();
    let separator = arguments.iter().position(|word| word == "--");
    if operation == "restore" && restore_flags.contains("--pathspec-from-file") {
        let root = proven_root(git_cwd, false, reads)?;
        let paths = root.as_deref().map(root_string).into_iter().collect();
        return Ok(metadata(SegmentKind::Write, paths, true));
    }
    let candidates = match (operation, separator) {
        ("add", _) => git_add_positional_args_after(parts, 2),
        ("rm", _) => shell_positional_args_after(
            parts,
            2,
            "",
            Some(&set(&["--pathspec-from-file"])),
            None,
        ),
        ("mv", _) => shell_positional_args_after(parts, 2, "", Some(&set(&[])), None),
        (_, Some(separator)) => arguments[separator + 1..].to_vec(),
        ("restore", None) => git_restore_positional_args_after(parts, 2),
        _ => Vec::new(),
    };
    if operation != "add"
        && candidates.iter().any(|candidate| {
            candidate.contains(['*', '?', '['])
                || candidate.starts_with([':', '~'])
                || candidate.contains(SCRIPT_LIKE)
        })
    {
        return Ok(unscoped_write());
    }
    let paths: Vec<&String> = candidates
        .iter()
        .filter(|word| {
            separator.is_some() || looks_path_target(word) || contains_unexpanded_shell_reference(word)
        })
        .collect();
    let kind = if operation == "add" {
        SegmentKind::Execute
    } else {
        SegmentKind::Write
    };
    Ok(metadata(kind, rebase_shell_paths(&paths, git_cwd), true))
}
