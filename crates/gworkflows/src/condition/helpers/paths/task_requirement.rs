use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};

use gobby_core::admission::py_strip;

use super::{Fault, PathHost, field, is_plan_path, nonempty, push_unique, py_suffix};
use crate::condition::helpers::bind_with;
use crate::condition::regex_specs::PatternCompiler;
use crate::condition::value::{Dict, Value, truthy};
use crate::condition::{Args, HelperError};
use crate::seams::{CheckoutReadCode, CheckoutReadError, CheckoutReads, NodeCheckoutBackend};

pub(in crate::condition::helpers) fn requires_task_for_any_touched_file<
    B: NodeCheckoutBackend,
    C: PatternCompiler,
>(
    reads: &mut CheckoutReads<'_, B>,
    host: &PathHost,
    compiler: &mut C,
    args: &Args,
) -> Result<Value, HelperError> {
    let [
        tool_input,
        _,
        plan_mode,
        event,
        allow_plan_artifacts,
        patterns,
    ] = bind_with(
        args,
        &[
            "tool_input",
            "source",
            "plan_mode",
            "event_data",
            "allow_plan_artifacts",
            "exempt_path_patterns",
        ],
        1,
    )?;
    let mut paths = super::touched_file_paths(&tool_input);
    if paths.is_empty() {
        paths = canonical_event_paths(&event);
    }
    if paths.is_empty() {
        return Ok(Value::Bool(true));
    }

    let structured = matches!(
        field(&event, "canonical_structured_mutation"),
        Some(Value::Bool(true))
    );
    let plan_mode = truthy(&plan_mode);
    for path in &paths {
        if matches!(allow_plan_artifacts, Value::Bool(true))
            && is_project_plan_artifact(reads, &event, path)?
        {
            continue;
        }
        if truthy(&patterns)
            && matches_exempt_pattern(reads, host, compiler, &event, path, &patterns)?
        {
            continue;
        }
        if (!structured && is_plan_path(path)) || (plan_mode && path.ends_with(".md")) {
            continue;
        }
        return Ok(Value::Bool(true));
    }
    Ok(Value::Bool(false))
}

fn canonical_event_paths(event: &Value) -> Vec<String> {
    let mut paths = Vec::new();
    if let Some(Value::List(values)) = field(event, "canonical_file_paths") {
        for value in values {
            if let Value::Str(path) = value {
                push_unique(&mut paths, py_strip(path));
            }
        }
    }
    if paths.is_empty()
        && let Some(path) = nonempty(field(event, "canonical_file_path"))
    {
        push_unique(&mut paths, py_strip(path));
    }
    paths
}

fn matches_exempt_pattern<B: NodeCheckoutBackend, C: PatternCompiler>(
    reads: &mut CheckoutReads<'_, B>,
    host: &PathHost,
    compiler: &mut C,
    event: &Value,
    path: &str,
    patterns: &Value,
) -> Result<bool, HelperError> {
    let patterns = patterns
        .clone()
        .into_iter_values()
        .map_err(|_| HelperError::Exception)?;
    let mut event = match event {
        Value::Dict(event) => event.clone(),
        _ => Dict::new(),
    };
    let mut tool = Dict::new();
    let path = Value::Str(path.into());
    event
        .insert(
            Value::Str("canonical_file_paths".into()),
            Value::List(vec![path.clone()]),
        )
        .map_err(|_| HelperError::Exception)?;
    event
        .insert(Value::Str("canonical_file_path".into()), path.clone())
        .map_err(|_| HelperError::Exception)?;
    tool.insert(Value::Str("file_path".into()), path)
        .map_err(|_| HelperError::Exception)?;
    let event = Value::Dict(event);
    let tool = Value::Dict(tool);
    for pattern in &patterns {
        if super::write_paths_match(reads, host, compiler, &event, &tool, pattern)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn is_project_plan_artifact<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    event: &Value,
    path: &str,
) -> Result<bool, HelperError> {
    let root = match field(event, "project_path") {
        Some(Value::Str(root)) => root,
        Some(Value::None) | None => return Ok(false),
        Some(_) => return Err(HelperError::Exception),
    };
    let Some(root) = resolve_plan_path(reads, root, None)? else {
        return Ok(false);
    };
    let Some(candidate) = resolve_plan_path(reads, py_strip(path), Some(&root))? else {
        return Ok(false);
    };
    Ok(is_resolved_plan_artifact(&candidate, &root, true))
}

pub(crate) fn is_resolved_plan_artifact(
    candidate: &Path,
    root: &Path,
    include_coverage: bool,
) -> bool {
    let Ok(relative) = candidate.strip_prefix(root) else {
        return false;
    };
    let Ok(artifact) = relative.strip_prefix(".gobby/plans") else {
        return false;
    };
    let markdown = artifact
        .file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| py_suffix(name) == ".md");
    let mut parts = artifact.components();
    let coverage =
        parts.next() == Some(Component::Normal(OsStr::new("coverage"))) && parts.next().is_some();
    markdown || (include_coverage && coverage)
}

pub(super) fn resolve_plan_path<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    path: &str,
    base: Option<&Path>,
) -> Result<Option<PathBuf>, HelperError> {
    // An empty project root means the working directory. A root made of
    // whitespace is a literal relative directory, so keep its bytes.
    let blank_root = (base.is_none() && py_strip(path).is_empty()).then(|| format!("./{path}"));
    let path = blank_root.as_deref().unwrap_or(path);
    let relative_root = base.is_none() && !path.starts_with(['/', '~']);
    let result = if relative_root && reads.node_origin() {
        reads
            .path_facts(None, &[path.to_owned()], None)
            .map(|facts| {
                facts
                    .files
                    .into_iter()
                    .next()
                    .map(|file| PathBuf::from(file.resolved))
            })
    } else if relative_root {
        let Ok(cwd) = std::env::current_dir() else {
            return Ok(None);
        };
        reads.resolve_tool_path(path, Some(&cwd))
    } else {
        reads.resolve_tool_path(path, base)
    };
    match result {
        Ok(path) => Ok(path),
        Err(CheckoutReadError::Unavailable(error))
            if matches!(
                error.code,
                CheckoutReadCode::LinkLoop | CheckoutReadCode::LinkUnreadable
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(Fault::from(error).into()),
    }
}
