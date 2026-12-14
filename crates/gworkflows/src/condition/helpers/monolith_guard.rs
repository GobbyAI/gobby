//! Outstanding task-edited source files, using the delivery's checkout origin.

use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value as Json};

use super::bind;
use super::read_path_patterns::{HostEnvironment, py_join_parts, py_parts};
use crate::condition::value::Value;
use crate::condition::{Args, HelperError};
use crate::normalize::pyre::{py_splitlines, py_strip};
use crate::seams::{
    CheckoutReadCode, CheckoutReadError, CheckoutReads, CheckoutSourceError, NodeCheckoutBackend,
    PathKind, read_checkout_source,
};

const LINE_LIMIT: usize = 1_000;
const NODE_READ_LIMIT: usize = 8_388_608;
const NODE_READ_BATCH: usize = 1_000;

mod projection;
pub(crate) use projection::projected_monolith_paths;

struct Projection {
    relative: String,
    current_count: usize,
    unavailable: Option<String>,
    bytes: Option<Vec<u8>>,
}

pub(crate) fn outstanding_monolith_paths<B: NodeCheckoutBackend>(
    checkout: &mut CheckoutReads<'_, B>,
    project_path: Option<&str>,
    variables: &Map<String, Json>,
    args: &Args,
) -> Result<Value, HelperError> {
    bind::<0>(args, &[])?;
    let Some(root) = project_root(project_path, checkout.node_origin()) else {
        return Ok(Value::List(Vec::new()));
    };
    let Some(ledger) = variables.get("task_edited_files").and_then(Json::as_object) else {
        return Ok(Value::List(Vec::new()));
    };
    let paths: Vec<_> = ledger
        .values()
        .filter_map(Json::as_array)
        .flatten()
        .filter_map(Json::as_str)
        .filter_map(|raw| absolute_path(&root, raw))
        .collect();
    if checkout.node_origin() {
        prefetch_node_paths(checkout, &paths);
    }

    let mut seen = HashSet::new();
    let mut listed = Vec::new();
    for path in paths {
        let Some(projection) = projection_for_path(checkout, &root, &path) else {
            continue;
        };
        if projection.current_count < LINE_LIMIT && projection.unavailable.is_none() {
            continue;
        }
        let path = listed_path(projection);
        if seen.insert(path.clone()) {
            listed.push(Value::Str(path.into()));
        }
    }
    Ok(Value::List(listed))
}

fn project_root(project_path: Option<&str>, node_origin: bool) -> Option<PathBuf> {
    let project_path = project_path.filter(|path| !path.is_empty())?;
    if node_origin {
        let root = PathBuf::from(project_path);
        return root.is_absolute().then_some(root);
    }
    let path = if project_path.starts_with('~') {
        let home = std::env::var("HOME")
            .ok()
            .map(|home| ("HOME".to_owned(), home));
        PathBuf::from(HostEnvironment::new(home).expanduser(project_path))
    } else {
        PathBuf::from(project_path)
    };
    let root = path.canonicalize().ok()?;
    root.is_dir().then_some(root)
}

fn absolute_path(root: &Path, raw: &str) -> Option<String> {
    let normalized = raw.replace('\\', "/");
    let raw = py_strip(&normalized);
    if raw.is_empty() {
        return None;
    }
    let absolute = root.join(raw);
    Some(py_join_parts(&py_parts(absolute.to_str()?)))
}

fn prefetch_node_paths<B: NodeCheckoutBackend>(
    checkout: &mut CheckoutReads<'_, B>,
    paths: &[String],
) {
    let mut seen = HashSet::new();
    let unique: Vec<_> = paths
        .iter()
        .filter(|path| seen.insert(path.as_str()))
        .cloned()
        .collect();
    for batch in unique.chunks(NODE_READ_BATCH) {
        if checkout
            .path_facts(None, batch, Some(NODE_READ_LIMIT))
            .is_err()
        {
            // The per-path lookup below carries the diagnostic for an unavailable read.
            break;
        }
    }
}

fn projection_for_path<B: NodeCheckoutBackend>(
    checkout: &mut CheckoutReads<'_, B>,
    root: &Path,
    absolute: &str,
) -> Option<Projection> {
    if checkout.node_origin() {
        return node_projection(checkout, root, absolute);
    }
    let path = Path::new(absolute).canonicalize().ok()?;
    local_projection(root, &path)
}

fn local_projection(root: &Path, path: &Path) -> Option<Projection> {
    let relative = guard_relative(root, path)?;
    let bytes = match path.symlink_metadata() {
        Ok(metadata) if !metadata.is_file() => return None,
        Ok(metadata) => match read_checkout_source(root, path, usize::MAX) {
            Ok(bytes) => bytes,
            Err(error) => {
                return Some(local_unavailable(
                    relative,
                    local_read_code(error, &metadata),
                ));
            }
        },
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Err(_) => return Some(local_unavailable(relative, "unreadable")),
    };
    Some(Projection {
        relative,
        current_count: bytes.as_deref().map_or(0, line_count),
        unavailable: None,
        bytes,
    })
}

fn local_read_code(error: CheckoutSourceError, metadata: &std::fs::Metadata) -> &'static str {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;

        if error == CheckoutSourceError::NotRegular && metadata.nlink() > 1 {
            return "hard_link";
        }
    }
    #[cfg(not(unix))]
    let _ = (error, metadata);
    "unreadable"
}

fn local_unavailable(relative: String, code: &str) -> Projection {
    Projection {
        relative,
        current_count: 0,
        unavailable: Some(format!("checkout_read_unavailable: {code} (local)")),
        bytes: None,
    }
}

fn node_projection<B: NodeCheckoutBackend>(
    checkout: &mut CheckoutReads<'_, B>,
    root: &Path,
    absolute: &str,
) -> Option<Projection> {
    let paths = [absolute.to_owned()];
    let facts = match checkout.path_facts(None, &paths, Some(NODE_READ_LIMIT)) {
        Ok(facts) => facts,
        Err(CheckoutReadError::Unavailable(error)) => {
            let relative = node_relative(root, absolute)?;
            return Some(Projection {
                relative,
                current_count: 0,
                unavailable: Some(node_diagnostic(&error.code, Some(error.machine_id))),
                bytes: None,
            });
        }
        Err(CheckoutReadError::NotNodeDelivery) => return None,
    };
    let fact = facts.files.into_iter().next()?;
    if fact.kind == PathKind::Outside {
        return None;
    }
    let relative = node_relative(root, &fact.resolved)?;
    let bytes = if fact.kind == PathKind::File {
        fact.data
    } else {
        None
    };
    let current_count = bytes.as_deref().map_or(0, line_count);
    let unavailable = (fact.truncated && current_count < LINE_LIMIT)
        .then(|| node_diagnostic(&CheckoutReadCode::Truncated, checkout.node_machine_id()));
    Some(Projection {
        relative,
        current_count,
        unavailable,
        bytes,
    })
}

fn node_diagnostic(code: &CheckoutReadCode, machine: Option<uuid::Uuid>) -> String {
    let code = match code {
        CheckoutReadCode::InvalidPayload => "invalid_payload",
        CheckoutReadCode::NoProjectRoot => "no_project_root",
        CheckoutReadCode::Outside => "outside",
        CheckoutReadCode::Truncated => "truncated",
        CheckoutReadCode::NodeTimeout => "node_timeout",
        CheckoutReadCode::NodeReplyLost => "node_reply_lost",
        CheckoutReadCode::ChannelClosed => "channel_closed",
        CheckoutReadCode::LinkLoop => "link_loop",
        CheckoutReadCode::LinkUnreadable => "link_unreadable",
        CheckoutReadCode::Other(code) => code,
    };
    let machine = machine.map_or_else(|| "unknown".to_owned(), |id| id.to_string());
    format!("checkout_read_unavailable: {code} (machine {machine})")
}

fn listed_path(projection: Projection) -> String {
    match projection.unavailable {
        Some(diagnostic) => format!("{} ({diagnostic})", projection.relative),
        None => projection.relative,
    }
}

fn guard_relative(root: &Path, path: &Path) -> Option<String> {
    let relative = checkout_relative(root, path)?;
    is_monolith_guard_path(&relative).then_some(relative)
}

fn checkout_relative(root: &Path, path: &Path) -> Option<String> {
    Some(
        path.strip_prefix(root)
            .ok()?
            .components()
            .map(|component| component.as_os_str().to_str())
            .collect::<Option<Vec<_>>>()?
            .join("/"),
    )
}

fn node_relative(root: &Path, path: &str) -> Option<String> {
    // Python's lexical path comparison distinguishes the "/" and "//" roots.
    let root_parts = py_parts(root.to_str()?);
    let path_parts = py_parts(path);
    let relative = py_join_parts(path_parts.strip_prefix(root_parts.as_slice())?);
    is_monolith_guard_path(&relative).then_some(relative)
}

fn is_monolith_guard_path(path: &str) -> bool {
    let path = path.replace('\\', "/");
    let parts = py_parts(py_strip(&path).to_lowercase().as_str());
    let Some((name, directories)) = parts.split_last() else {
        return false;
    };
    let name = Path::new(name);
    let Some(extension) = name.extension().and_then(|value| value.to_str()) else {
        return false;
    };
    if !matches!(
        extension,
        "py" | "ts" | "tsx" | "css" | "rs" | "js" | "mjs" | "cjs" | "sh"
    ) {
        return false;
    }
    if directories.iter().any(|part| {
        matches!(
            part.as_str(),
            "__fixtures__"
                | "__tests__"
                | ".venv"
                | "baseline"
                | "baselines"
                | "docs"
                | "documentation"
                | "fixture"
                | "fixtures"
                | "generated"
                | "node_modules"
                | "site-packages"
                | "test"
                | "tests"
                | "third-party"
                | "third_party"
                | "vendor"
                | "vendors"
                | "venv"
        )
    }) || directories
        .iter()
        .take_while(|part| part.as_str() != "src")
        .any(|part| matches!(part.as_str(), "build" | "dist" | "target"))
    {
        return false;
    }
    let stem = name
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or_default();
    let filename = name.to_str().unwrap_or_default();
    !(stem == "conftest"
        || (extension == "rs" && stem == "tests")
        || ["test_", "generated_"]
            .into_iter()
            .any(|prefix| stem.starts_with(prefix))
        || ["_test", "-test", "_generated", "_baseline"]
            .into_iter()
            .any(|suffix| stem.ends_with(suffix))
        || [".test.", ".spec.", ".generated.", ".gen.", ".baseline."]
            .into_iter()
            .any(|marker| filename.contains(marker)))
}

fn line_count(bytes: &[u8]) -> usize {
    py_splitlines(&String::from_utf8_lossy(bytes)).len()
}
