use std::path::{Component, Path, PathBuf};

use gobby_core::admission::py_strip;
use gobby_sessions::approval_policy::{PlanConversation, is_provider_plan_file};

use super::task_requirement::{is_resolved_plan_artifact, resolve_plan_path};
use super::{PathHost, write_file_paths};
use crate::condition::helpers::{bind, bind_with};
use crate::condition::value::{Value, truthy};
use crate::condition::{Args, HelperError};
use crate::normalize::paths::normpath;
use crate::seams::{CheckoutFacts, CheckoutReads, NodeCheckoutBackend};

pub(in crate::condition::helpers) fn current_artifact(
    host: &PathHost,
    args: &Args,
) -> Result<Value, HelperError> {
    let [file, artifact] = bind(args, &["file_path", "artifact_path"])?;
    if !truthy(&file) || !truthy(&artifact) {
        return Ok(Value::Bool(false));
    }
    let (Value::Str(file), Value::Str(artifact)) = (file, artifact) else {
        return Err(HelperError::Exception);
    };
    Ok(Value::Bool(lexical_match(
        &file,
        &artifact,
        host.plan_project_path.as_deref(),
    )))
}

fn lexical_match(file: &str, artifact: &str, project: Option<&str>) -> bool {
    if file.is_empty() || artifact.is_empty() {
        return false;
    }
    let artifact = normalize_artifact(artifact);
    if Path::new(&artifact).is_absolute() {
        return false;
    }
    let file = normpath(py_strip(file));
    let mut relative = Path::new(&file);
    if relative.is_absolute() {
        let Some(project) = project.filter(|project| !project.is_empty()) else {
            return false;
        };
        let project = normpath(project);
        // POSIX commonpath emits a single leading slash, unlike normpath.
        if project.starts_with("//") {
            return false;
        }
        let Ok(path) = relative.strip_prefix(project) else {
            return false;
        };
        relative = path;
    }
    let relative = relative.to_str().unwrap_or_default();
    let relative = if relative.is_empty() { "." } else { relative };
    relative.replace('\\', "/") == artifact
}

fn normalize_artifact(artifact: &str) -> String {
    normpath(py_strip(artifact)).replace('\\', "/")
}

pub(in crate::condition::helpers) fn allowed<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    host: &PathHost,
    args: &Args,
) -> Result<Value, HelperError> {
    let [tool, provider, artifact, require_current, _plan_files] = bind_with(
        args,
        &[
            "tool_input",
            "provider",
            "artifact_path",
            "require_current_artifact",
            "plan_files",
        ],
        2,
    )?;
    let paths = write_file_paths(&tool, host.plan_canonical_file_path.as_deref());
    if paths.is_empty() {
        return Ok(Value::Bool(false));
    }
    let current_only = truthy(&require_current);
    let artifact = match artifact {
        Value::Str(artifact) => Some(artifact),
        other if current_only && truthy(&other) => return Err(HelperError::Exception),
        _ => None,
    };
    let provider = match provider {
        Value::Str(provider) => Some(py_strip(&provider).to_lowercase()),
        _ => None,
    };
    Ok(Value::Bool(
        check_targets(
            reads,
            host,
            &paths,
            provider.as_deref(),
            artifact.as_deref(),
            current_only,
        )
        .unwrap_or(false),
    ))
}

fn check_targets<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    host: &PathHost,
    paths: &[String],
    provider: Option<&str>,
    artifact: Option<&str>,
    current_only: bool,
) -> Option<bool> {
    let project_path = host.plan_project_path.as_deref();
    let project = match project_path
        .filter(|path| !path.is_empty() || (!reads.node_origin() && !current_only))
    {
        Some(path) => Some(resolve(reads, path, None)?),
        None => None,
    };
    let (remote, mut scratch) = if reads.node_origin() {
        let cwd = project.as_deref().and_then(Path::to_str);
        let facts = reads.path_facts(cwd, paths, None).ok()?;
        if facts.files.len() != paths.len() {
            return None;
        }
        // Python requires the complete node root read even for plan-only writes.
        let scratch = resolve_node_scratch(reads, host, &facts, cwd)?;
        (Some(facts), Some(scratch))
    } else {
        (None, None)
    };

    for (index, path) in paths.iter().enumerate() {
        let candidate = match &remote {
            Some(facts) => absolute(PathBuf::from(&facts.files[index].resolved))?,
            None => resolve_local_target(reads, host, path, project.as_deref())?,
        };
        if let Some(project) = project.as_deref() {
            let plan = if current_only {
                let hub_spelling = remote.is_none()
                    && artifact.is_some_and(|artifact| lexical_match(path, artifact, project_path));
                let resolved_match = artifact.is_some_and(|artifact| {
                    if remote.is_some() {
                        candidate
                            .to_str()
                            .is_some_and(|file| lexical_match(file, artifact, project.to_str()))
                    } else {
                        candidate.strip_prefix(project).is_ok_and(|relative| {
                            relative == Path::new(&normalize_artifact(artifact))
                        })
                    }
                });
                if hub_spelling && !resolved_match {
                    return Some(false);
                }
                resolved_match && (remote.is_some() || hub_spelling)
            } else {
                is_resolved_plan_artifact(&candidate, project, false)
            };
            if plan {
                continue;
            }
            if candidate.starts_with(project) && project_path.is_some_and(|path| !path.is_empty()) {
                return Some(false);
            }
        }

        // Hub scratch receives the original spelling, whereas the node policy receives
        // the resolved absolute target. Relative hub writes are never scratch.
        if remote.is_none() && !Path::new(path).is_absolute() && !home_relative(path) {
            return Some(false);
        }
        let provider = provider?;
        let (_, directory) = host
            .plan_provider_dirs
            .iter()
            .find(|(name, _)| name == provider)?;
        if scratch.is_none() {
            scratch = Some(resolve_hub_scratch(reads, host)?);
        }
        if !scratch.as_ref()?.contains(&candidate, provider, directory) {
            return Some(false);
        }
    }
    Some(true)
}

fn home_relative(path: &str) -> bool {
    path == "~" || path.starts_with("~/")
}

fn resolve_local_target<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    host: &PathHost,
    path: &str,
    project: Option<&Path>,
) -> Option<PathBuf> {
    if home_relative(path) && host.resolved_home.is_absolute() {
        let suffix = path
            .strip_prefix("~/")
            .unwrap_or_default()
            .trim_start_matches('/');
        let path = host.resolved_home.join(suffix);
        return resolve(reads, path.to_str()?, None);
    }
    // A relative tool path has no checkout to resolve against if the project is absent.
    if project.is_none() && !Path::new(path).is_absolute() && !home_relative(path) {
        return None;
    }
    resolve(reads, path, project)
}

fn absolute(path: PathBuf) -> Option<PathBuf> {
    (path.is_absolute() && !path.components().any(|part| part == Component::ParentDir))
        .then_some(path)
}

fn resolve<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    path: &str,
    base: Option<&Path>,
) -> Option<PathBuf> {
    absolute(resolve_plan_path(reads, path, base).ok().flatten()?)
}

struct ScratchRoots<'a> {
    home: PathBuf,
    providers: Vec<(&'a str, PathBuf)>,
    temp: Vec<PathBuf>,
}

impl ScratchRoots<'_> {
    /// Python admits the provider's whole directory, with the settings that name commands for
    /// other sessions. Here only the provider's own plan files count. The host carries no
    /// provider session id, so the conversation goes unchecked.
    fn contains(&self, candidate: &Path, provider: &str, directory: &str) -> bool {
        let Some((_, active)) = self.providers.iter().find(|(name, _)| *name == directory) else {
            return false;
        };
        if !active.starts_with(&self.home) {
            return false;
        }
        if let Some((_, root)) = self
            .providers
            .iter()
            .find(|(_, root)| candidate.starts_with(root))
        {
            let conversation = PlanConversation::Unchecked;
            return root == active
                && is_provider_plan_file(provider, active, candidate, conversation);
        }
        self.temp.iter().any(|root| candidate.starts_with(root))
    }
}

fn provider_directories(host: &PathHost) -> Option<Vec<&str>> {
    let mut directories = Vec::new();
    for (_, directory) in &host.plan_provider_dirs {
        if directories.contains(&directory.as_str()) {
            continue;
        }
        let path = Path::new(directory);
        if !matches!(path.components().next(), Some(Component::Normal(_)))
            || path.components().any(|part| part == Component::ParentDir)
        {
            return None;
        }
        directories.push(directory.as_str());
    }
    Some(directories)
}

fn resolve_hub_scratch<'a, B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    host: &'a PathHost,
) -> Option<ScratchRoots<'a>> {
    let home = resolve(
        reads,
        host.resolved_home
            .to_str()
            .filter(|home| home.starts_with('/'))?,
        None,
    )?;
    let providers = provider_directories(host)?
        .into_iter()
        .map(|directory| {
            Some((
                directory,
                resolve(reads, home.join(directory).to_str()?, None)?,
            ))
        })
        .collect::<Option<Vec<_>>>()?;
    let mut temp_roots = Vec::new();
    for root in [
        host.plan_temp_root.as_deref().and_then(Path::to_str),
        Some("/tmp"),
    ]
    .into_iter()
    .flatten()
    {
        if root.starts_with('/')
            && let Some(root) = resolve_plan_path(reads, root, None)
                .ok()?
                .and_then(absolute)
        {
            temp_roots.push(root);
        }
    }
    Some(ScratchRoots {
        home,
        providers,
        temp: temp_roots,
    })
}

fn resolve_node_scratch<'a, B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    host: &'a PathHost,
    facts: &CheckoutFacts,
    cwd: Option<&str>,
) -> Option<ScratchRoots<'a>> {
    let directories = provider_directories(host)?;
    let mut paths = vec![facts.home.clone(), facts.temp_dir.clone(), "/tmp".into()];
    for directory in &directories {
        let path = Path::new(&facts.home).join(directory);
        paths.push(path.into_os_string().into_string().ok()?);
    }
    let roots = reads.path_facts(cwd, &paths, None).ok()?;
    if roots.files.len() != paths.len() {
        return None;
    }
    let mut resolved = roots
        .files
        .into_iter()
        .map(|file| absolute(PathBuf::from(file.resolved)));
    let home = resolved.next()??;
    let temp = vec![resolved.next()??, resolved.next()??];
    let providers = directories
        .into_iter()
        .zip(resolved)
        .map(|(directory, path)| Some((directory, path?)))
        .collect::<Option<Vec<_>>>()?;
    Some(ScratchRoots {
        home,
        providers,
        temp,
    })
}
