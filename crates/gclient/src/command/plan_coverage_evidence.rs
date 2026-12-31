use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use serde::Serialize;
use serde_json::Value;

use super::{error, python_repr, CommandError};

#[derive(Clone, Copy)]
pub(super) struct Request<'a> {
    pub(super) kind: &'static str,
    pub(super) reference: &'a str,
}

#[derive(Eq, Hash, PartialEq, Serialize)]
pub(super) struct Row {
    kind: &'static str,
    #[serde(rename = "ref")]
    reference: String,
    status: &'static str,
    detail: String,
    artifacts_touched: Vec<String>,
}

impl Row {
    pub(super) fn summary(&self) -> String {
        format!("{}:{}:{}", self.kind, self.reference, self.status)
    }
}

impl Request<'_> {
    fn row(self, status: &'static str, detail: impl Into<String>, paths: Vec<String>) -> Row {
        Row {
            kind: self.kind,
            reference: self.reference.to_owned(),
            status,
            detail: detail.into(),
            artifacts_touched: paths,
        }
    }

    fn invalid(self, detail: impl Into<String>) -> Row {
        self.row("invalid", detail, Vec::new())
    }
}

pub(super) fn parse(spec: Option<&str>) -> Result<Option<Request<'_>>, CommandError> {
    let Some(spec) = spec.filter(|spec| !spec.is_empty()) else {
        return Ok(None);
    };
    if spec == "none" {
        return Ok(Some(Request {
            kind: "none",
            reference: "none",
        }));
    }
    let Some((kind, reference)) = spec
        .split_once(':')
        .filter(|(_, reference)| !reference.is_empty())
    else {
        return Err(error(3, format!("Invalid evidence spec: {spec}")));
    };
    let kind = match kind {
        "commits" => "commits",
        "task-diff" => "task-diff",
        "worktree-diff" => "worktree-diff",
        "coverage-matrix" => "coverage-matrix",
        other => return Err(error(3, format!("Unsupported evidence kind: {other}"))),
    };
    validate_ref(reference)?;
    if kind == "commits" && !reference.contains("..") {
        return Err(error(3, format!(
            "commits evidence requires an explicit revision range containing '..'; single revision {} is not allowed",
            python_repr(reference)
        )));
    }
    Ok(Some(Request { kind, reference }))
}

fn validate_ref(reference: &str) -> Result<(), CommandError> {
    if reference.starts_with('-') {
        return Err(error(
            3,
            format!(
                "Option-shaped evidence ref {} is not allowed",
                python_repr(reference)
            ),
        ));
    }
    Ok(())
}

fn missing_project(reference: &str) -> CommandError {
    error(
        3,
        format!("Evidence spec requires --project-id for {reference}"),
    )
}

pub(super) fn resolve(
    request: Request<'_>,
    cwd: &Path,
    database: bool,
    metadata: &Value,
) -> Result<Vec<Row>, CommandError> {
    match request.kind {
        "none" => Ok(vec![request.row(
            "resolved",
            "explicit operator override",
            Vec::new(),
        )]),
        "commits" => commits(request, cwd),
        "coverage-matrix" => coverage_matrix(request, cwd),
        "task-diff" if !database => Ok(vec![
            request.invalid(missing_project(request.reference).message)
        ]),
        "task-diff" => Ok(vec![task_diff(request, cwd, metadata)?]),
        "worktree-diff" if !database => Err(missing_project(request.reference)),
        "worktree-diff" => Ok(vec![worktree(request, metadata)?]),
        _ => Err(error(3, "unsupported coverage evidence")),
    }
}

fn git(cwd: &Path, args: &[&str]) -> Result<Output, CommandError> {
    Command::new("git")
        .arg("--no-pager")
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .output()
        .map_err(|problem| error(3, problem.to_string()))
}

fn diagnostic(output: &Output, fallback: impl FnOnce() -> String) -> String {
    let message = String::from_utf8_lossy(&output.stderr);
    let message = message.trim();
    if message.is_empty() {
        fallback()
    } else {
        message.to_owned()
    }
}

fn unique(paths: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = HashSet::new();
    paths
        .into_iter()
        .filter(|path| !path.is_empty() && seen.insert(path.clone()))
        .collect()
}

fn paths(output: &Output) -> Vec<String> {
    unique(
        String::from_utf8_lossy(&output.stdout)
            .split('\0')
            .map(str::to_owned),
    )
}

fn full_sha(value: &str) -> bool {
    value.len() == 40
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn commits(request: Request<'_>, cwd: &Path) -> Result<Vec<Row>, CommandError> {
    let range = request.reference;
    let list = git(
        cwd,
        &["rev-list", "--reverse", "--end-of-options", range, "--"],
    )?;
    if !list.status.success() {
        return Ok(vec![request.invalid(diagnostic(&list, || {
            format!("commit range {range} did not resolve")
        }))]);
    }
    let mut rows = Vec::new();
    for sha in String::from_utf8_lossy(&list.stdout)
        .lines()
        .map(str::trim)
        .filter(|sha| full_sha(sha))
    {
        let item = Request {
            reference: sha,
            ..request
        };
        let output = git(
            cwd,
            &[
                "diff-tree",
                "--no-commit-id",
                "--name-only",
                "-r",
                "-z",
                sha,
                "--",
            ],
        )?;
        rows.push(if output.status.success() {
            item.row("resolved", format!("commit {sha}"), paths(&output))
        } else {
            item.invalid(diagnostic(&output, || {
                format!("commit {sha} diff did not resolve")
            }))
        });
    }
    if rows.is_empty() {
        let output = git(
            cwd,
            &[
                "diff",
                "--no-ext-diff",
                "--name-only",
                "-z",
                "--end-of-options",
                range,
                "--",
            ],
        )?;
        if !output.status.success() {
            return Err(error(
                3,
                diagnostic(&output, || format!("commit range {range} diff failed")),
            ));
        }
        rows.push(request.row("resolved", format!("commit range {range}"), paths(&output)));
    }
    Ok(rows)
}

fn task_diff(request: Request<'_>, cwd: &Path, metadata: &Value) -> Result<Row, CommandError> {
    if let Some(problem) = metadata["error"].as_str() {
        return Ok(request.invalid(problem));
    }
    let Some(commits) = metadata["commits"].as_array() else {
        return Ok(request.invalid("invalid task diff metadata"));
    };
    let mut touched = Vec::new();
    for sha in commits.iter().filter_map(Value::as_str) {
        let sha = sha.trim();
        if !(7..=40).contains(&sha.len()) || !sha.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Ok(request.invalid("invalid linked commit SHA"));
        }
        let output = git(
            cwd,
            &[
                "show",
                "--no-ext-diff",
                "--format=",
                "--name-only",
                "-z",
                sha,
                "--",
            ],
        )?;
        if !output.status.success() {
            return Ok(request.invalid(diagnostic(&output, || {
                format!("commit {sha} diff did not resolve")
            })));
        }
        touched.extend(paths(&output));
    }
    Ok(request.row(
        "resolved",
        format!("task diff for {}", request.reference),
        unique(touched),
    ))
}

fn worktree(request: Request<'_>, metadata: &Value) -> Result<Row, CommandError> {
    if let Some(problem) = metadata["error"].as_str() {
        return Err(error(3, problem));
    }
    let reference = request.reference;
    let artifacts = &metadata["artifacts"];
    if artifacts.is_null() {
        return Ok(request.invalid(format!("no artifacts row for {reference}")));
    }
    let Some(path) = artifacts["path"]
        .as_str()
        .map(Path::new)
        .filter(|path| path.is_absolute())
    else {
        return Ok(request.invalid(format!(
            "no isolation path on artifacts row for {reference}"
        )));
    };
    let Some(base) = artifacts["base_commit_sha"].as_str() else {
        return Ok(request.invalid("missing base_commit_sha; use set_artifact(base_commit_sha=...) to record the verified original base"));
    };
    validate_ref(base)?;
    let revision = format!("{base}^{{commit}}");
    let resolved = git(
        path,
        &["rev-parse", "--verify", "--end-of-options", &revision],
    )?;
    if !resolved.status.success() {
        return Ok(request.invalid(format!(
            "base_commit_sha {base} does not resolve in {}",
            path.display()
        )));
    }
    let resolved = String::from_utf8_lossy(&resolved.stdout);
    let mut diff_base = resolved.trim().to_owned();
    let mut display_base = base;
    if let Some(tip) = artifacts["landed_tip"].as_str().filter(|tip| full_sha(tip)) {
        let fork = git(path, &["merge-base", "HEAD", tip])?;
        let fork_sha = String::from_utf8_lossy(&fork.stdout);
        if fork.status.success() && full_sha(fork_sha.trim()) {
            diff_base = fork_sha.trim().to_owned();
            display_base = &diff_base;
        }
    }
    let range = format!("{diff_base}...HEAD");
    let output = git(
        path,
        &["diff", "--no-ext-diff", "--name-only", "-z", &range, "--"],
    )?;
    if !output.status.success() {
        return Ok(request.invalid(diagnostic(&output, || {
            format!("git diff {display_base}...HEAD failed")
        })));
    }
    let touched = paths(&output);
    Ok(request.row(
        "resolved",
        format!(
            "diff {display_base}...HEAD in {} touched {} file(s)",
            path.display(),
            touched.len()
        ),
        touched,
    ))
}

fn coverage_matrix(request: Request<'_>, cwd: &Path) -> Result<Vec<Row>, CommandError> {
    let invalid = |problem: &dyn std::fmt::Display| {
        error(
            3,
            format!("Invalid coverage matrix {}: {problem}", request.reference),
        )
    };
    let bytes = fs::read(cwd.join(request.reference)).map_err(|problem| invalid(&problem))?;
    let value: Value = serde_yaml::from_slice(&bytes).map_err(|problem| invalid(&problem))?;
    let from_header: Vec<_> = value["header"]["evidence"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|row| row.is_object())
        .map(|row| embedded(request, row, &[]))
        .collect();
    if !from_header.is_empty() {
        return Ok(from_header);
    }
    let mut result = Vec::new();
    for (index, row) in value["rows"].as_array().into_iter().flatten().enumerate() {
        if !row.is_object() {
            return Err(invalid(&format!("row {} must be a mapping", index + 1)));
        }
        let reference = match (row["section_id"].as_str(), row["item_id"].as_str()) {
            (Some(section), Some(item)) if !section.is_empty() && !item.is_empty() => {
                format!("{section}:{item}")
            }
            _ => format!("{}#{}", request.reference, index + 1),
        };
        let item = Request {
            reference: &reference,
            ..request
        };
        let touched = value_paths(&row["leaves"], |leaf| leaf["matched_artifact_ref"].as_str());
        if let Some(rows) = row["evidence"].as_array().filter(|rows| !rows.is_empty()) {
            result.extend(
                rows.iter()
                    .filter(|row| row.is_object())
                    .map(|row| embedded(item, row, &touched)),
            );
        } else {
            let status = row["status"].as_str();
            let detail = row["detail"]
                .as_str()
                .filter(|detail| !detail.is_empty())
                .or(status)
                .unwrap_or("coverage row");
            result.push(item.row(
                if matches!(status, Some("invalid" | "missing")) {
                    "invalid"
                } else {
                    "resolved"
                },
                detail,
                touched,
            ));
        }
    }
    Ok(result)
}

fn value_paths(value: &Value, get: impl Fn(&Value) -> Option<&str>) -> Vec<String> {
    unique(
        value
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(get)
            .map(str::to_owned),
    )
}

fn embedded(item: Request<'_>, row: &Value, fallback_paths: &[String]) -> Row {
    let reference = row["ref"]
        .as_str()
        .filter(|value| !value.is_empty())
        .unwrap_or(item.reference);
    let item = Request { reference, ..item };
    let status = if row["status"] == "invalid" {
        "invalid"
    } else {
        "resolved"
    };
    let detail = row["detail"].as_str().unwrap_or("coverage row");
    let paths = value_paths(&row["artifacts_touched"], Value::as_str);
    let paths = if paths.is_empty() {
        fallback_paths.to_vec()
    } else {
        paths
    };
    item.row(status, detail, paths)
}
