//! Uncovered terminal failures and read-backed dispositions.

use std::collections::BTreeSet;
use std::str;
use std::sync::LazyLock;
use std::time::Duration;

use gobby_core::git_child::GitExit;
use regex::Regex;

use super::FactReads;
use super::validation_cover::{
    SourceTree, ValidationOutcome, ValidationRun, cargo_package_selection_failed, has_suffix,
    join_path, missing_targets, node_path, remove_missing_targets, run_covers, run_targets,
    shares_category, source_tree,
};
use crate::engine::observers::Read;
use crate::evidence::command_equivalence::target_covers;
use crate::normalize::pyre::{py_strip, py_word_char};
use crate::seams::PathKind;

static REPORTED_FAILURE_PATH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?im)^[\s\x1c-\x1f]*(?:FAILED|ERROR)[\s\x1c-\x1f]+([^\s\x1c-\x1f:]+)|",
        r"^[\s\x1c-\x1f]*([^\s\x1c-\x1f:]+\.[A-Za-z0-9]+):\d+(?::\d+)?:[\s\x1c-\x1f]+(?:error|warning)\b",
    ))
    .expect("valid reported failure-path pattern")
});

pub(super) struct ValidationFailureInput<'a> {
    pub session_id: &'a str,
    pub project_path: Option<&'a str>,
    pub execution_home: Option<&'a str>,
    pub owner_handoff: bool,
    pub foreign_paths: &'a BTreeSet<String>,
}

pub(super) async fn uncovered_failure_commands(
    reads: &dyn FactReads,
    runs: &[ValidationRun],
    input: &ValidationFailureInput<'_>,
) -> Vec<String> {
    let mut failures: Vec<_> = runs
        .iter()
        .filter(|run| run.outcome == ValidationOutcome::Failure)
        .collect();
    failures.sort_by_key(|failure| failure.order);
    let mut unresolved = Vec::new();
    for failed in failures {
        if cargo_package_selection_failed(failed) {
            continue;
        }
        let failure_tree = source_tree(&failed.command, input.project_path, input.execution_home);
        if scratch_only(reads, failed, input.project_path, failure_tree.as_ref()).await {
            continue;
        }
        let greens = covering_category(runs, failed);
        if greens.clone().any(|green| {
            run_covers(green, failed)
                && (green.order > failed.order || other_tree(green, failure_tree.as_ref(), input))
        }) {
            continue;
        }
        let later_greens = greens.filter(|green| green.order > failed.order);
        if let Some(surviving) =
            surviving_path_failure(reads, failed, input.project_path, failure_tree.as_ref()).await
            && later_greens
                .clone()
                .any(|green| run_covers(green, &surviving))
        {
            continue;
        }
        if input.owner_handoff
            && verified_foreign_clearance(failed, later_greens, input.foreign_paths)
        {
            continue;
        }
        unresolved.push(failed);
    }

    // The source finishes coverage probes for all failures before reading any task links.
    let mut seen = BTreeSet::new();
    let mut commands = Vec::new();
    for failed in unresolved {
        let paths = reported_failure_paths(failed);
        if !paths.is_empty()
            && covering_category(runs, failed)
                .filter(|green| green.order > failed.order)
                .any(|green| green_avoids_paths(green, &paths))
            && owner_filed_disposition(reads, input.session_id, failed, &paths).await
        {
            continue;
        }
        if seen.insert(failed.command.as_str()) {
            commands.push(failed.command.clone());
        }
    }
    commands
}

fn covering_category<'a>(
    runs: &'a [ValidationRun],
    failed: &'a ValidationRun,
) -> impl Iterator<Item = &'a ValidationRun> + Clone {
    runs.iter().filter(|run| {
        run.outcome == ValidationOutcome::Success
            && shares_category(&run.categories, &failed.categories)
    })
}

fn other_tree(
    green: &ValidationRun,
    failed: Option<&SourceTree>,
    input: &ValidationFailureInput<'_>,
) -> bool {
    let Some(failed) = failed.filter(|tree| tree.directory.is_some()) else {
        return false;
    };
    source_tree(&green.command, input.project_path, input.execution_home)
        .is_some_and(|tree| tree.directory.is_some() && &tree != failed)
}

async fn scratch_only(
    reads: &dyn FactReads,
    run: &ValidationRun,
    project_path: Option<&str>,
    tree: Option<&SourceTree>,
) -> bool {
    let Some(tree) = tree else {
        return false;
    };
    let Some(directory) = tree.directory.as_deref() else {
        return false;
    };
    let mut paths: Vec<_> = run_targets(run)
        .iter()
        .filter(|target| !target.starts_with('-'))
        .map(|target| join_path(directory, node_path(target)))
        .collect();
    if paths.is_empty() {
        paths.push(directory.to_owned());
    }
    let paths: Vec<_> = paths
        .iter()
        .chain(&tree.pythonpath)
        .map(String::as_str)
        .collect();
    matches!(
        reads
            .found_work_scratchpad_scope(project_path, &paths)
            .await,
        Read::Available(true)
    )
}

async fn surviving_path_failure(
    reads: &dyn FactReads,
    failure: &ValidationRun,
    project_path: Option<&str>,
    failure_tree: Option<&SourceTree>,
) -> Option<ValidationRun> {
    let missing = missing_targets(failure)?;
    let directory = failure_tree?.directory.as_deref()?;
    let files: Vec<_> = missing.iter().map(|target| node_path(target)).collect();
    let kinds = reads.path_kinds(Some(directory), &files).await.ok()?;
    if kinds.len() != files.len() || kinds.iter().any(|kind| *kind != PathKind::Missing) {
        return None;
    }
    if tracked_at_head(reads, directory, project_path, &files).await {
        return None;
    }
    // Scope, including selectors, is checked only after both absence proofs.
    remove_missing_targets(failure, &missing)
}

async fn tracked_at_head(
    reads: &dyn FactReads,
    directory: &str,
    project_path: Option<&str>,
    files: &[&str],
) -> bool {
    let mut args = vec!["ls-tree", "--name-only", "HEAD", "--"];
    args.extend_from_slice(files);
    for cwd in std::iter::once(directory).chain(project_path.filter(|path| *path != directory)) {
        if let Ok(output) = reads.git(cwd, &args, Duration::from_secs(5)).await
            && output.status == GitExit::Code(0)
        {
            return str::from_utf8(&output.stdout).map_or(true, |text| !py_strip(text).is_empty());
        }
    }
    true
}

fn reported_failure_paths(run: &ValidationRun) -> BTreeSet<String> {
    let mut paths: BTreeSet<_> = REPORTED_FAILURE_PATH
        .captures_iter(run.output.as_deref().unwrap_or_default())
        .filter_map(|capture| capture.get(1).or_else(|| capture.get(2)))
        .map(|raw| raw.as_str())
        .map(|raw| node_path(raw.strip_prefix("./").unwrap_or(raw)).to_owned())
        .collect();
    if paths.is_empty() {
        paths.extend(
            run_targets(run)
                .into_iter()
                .filter(|target| has_suffix(target)),
        );
    }
    paths
}

fn green_avoids_paths(run: &ValidationRun, failed_paths: &BTreeSet<String>) -> bool {
    let targets: Vec<_> = run_targets(run)
        .into_iter()
        .filter(|target| !target.starts_with('-'))
        .collect();
    !targets.is_empty()
        && targets.iter().all(|target| {
            failed_paths
                .iter()
                .all(|failed| !target_covers(target, failed) && !target_covers(failed, target))
        })
}

fn verified_foreign_clearance<'a>(
    failure: &ValidationRun,
    mut later_greens: impl Iterator<Item = &'a ValidationRun>,
    foreign_paths: &BTreeSet<String>,
) -> bool {
    let paths = reported_failure_paths(failure);
    !paths.is_empty()
        && paths.is_subset(foreign_paths)
        && later_greens.any(|green| green_avoids_paths(green, foreign_paths))
}

async fn owner_filed_disposition(
    reads: &dyn FactReads,
    session_id: &str,
    failure: &ValidationRun,
    failure_paths: &BTreeSet<String>,
) -> bool {
    let Read::Available(links) = reads.found_work_linked_tasks(session_id).await else {
        return false;
    };
    for link in links {
        if link.action != "discovered" || link.closed_at.is_some() {
            continue;
        }
        let (Some(creator), Some(created), Some(linked)) = (
            link.created_in_session_id.as_deref(),
            link.created_at,
            link.link_created_at,
        ) else {
            continue;
        };
        if creator == session_id || created < failure.started_at || linked < created {
            continue;
        }
        let summary = format!(
            "{} {}",
            link.title,
            link.description.as_deref().unwrap_or_default()
        );
        if !failure_paths
            .iter()
            .any(|path| contains_path(&summary, path))
            || !matches!(
                reads.found_work_session_live(creator).await,
                Read::Available(true)
            )
        {
            continue;
        }
        if link.labels.iter().any(|label| {
            matches!(
                label.as_str(),
                "needs-decision" | "needs-planning" | "clean-window"
            )
        }) {
            return true;
        }
        if let Some(receiver) = link.delegated_to_session_id.as_deref()
            && matches!(
                reads.found_work_session_live(receiver).await,
                Read::Available(true)
            )
        {
            return true;
        }
    }
    false
}

fn contains_path(summary: &str, path: &str) -> bool {
    let Some(first) = path.chars().next() else {
        return false;
    };
    let mut offset = 0;
    while let Some(found) = summary[offset..].find(path) {
        let start = offset + found;
        let end = start + path.len();
        let left = summary[..start].chars().next_back();
        let right = summary[end..].chars().next();
        let word_or_punctuation = |ch: char| py_word_char(ch) || matches!(ch, '.' | '-');
        if !left.is_some_and(word_or_punctuation)
            && !right.is_some_and(|ch| word_or_punctuation(ch) || ch == '/')
        {
            return true;
        }
        // Advance one character so a later overlapping match can still qualify.
        offset = start + first.len_utf8();
    }
    false
}

#[cfg(test)]
#[path = "validation_failures_tests.rs"]
mod tests;
