use std::path::{Component, Path, PathBuf};

use gobby_core::admission::py_strip;

use super::task_requirement::{is_resolved_plan_artifact, resolve_plan_path};
use super::{PathHost, PlanConversation, write_file_paths};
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

/// The answer of `plan_write_paths_allowed`.
#[derive(Default)]
pub(crate) struct PlanWriteCheck {
    pub(crate) allowed: bool,
    /// Where every write of the call lands, admitted or not. `None` without a valid list, or
    /// when a target cannot be resolved.
    pub(crate) targets: Option<Vec<PathBuf>>,
}

pub(in crate::condition::helpers) fn check<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    host: &PathHost,
    args: &Args,
) -> Result<PlanWriteCheck, HelperError> {
    let [tool, provider, artifact, require_current, plan_files] = bind_with(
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
        return Ok(PlanWriteCheck::default());
    }
    let current_only = truthy(&require_current);
    let artifact = match &artifact {
        Value::Str(artifact) => Some(artifact.as_ref()),
        other if current_only && truthy(other) => return Err(HelperError::Exception),
        _ => None,
    };
    let provider = match provider {
        Value::Str(provider) => Some(py_strip(&provider).to_lowercase()),
        _ => None,
    };
    let listed = !matches!(plan_files, Value::None);
    let plan_files = if listed {
        let Some(own) = plan_files_for(&plan_files, provider.as_deref(), host) else {
            return Ok(PlanWriteCheck::default());
        };
        own
    } else {
        Vec::new()
    };
    let admits = Admits {
        provider: provider.as_deref(),
        artifact,
        current_only,
        plan_files: &plan_files,
    };
    let mut targets = Vec::new();
    let allowed = check_targets(reads, host, &paths, &admits, &mut targets).unwrap_or(false);
    let resolved = listed && targets.len() == paths.len();
    Ok(PlanWriteCheck {
        allowed,
        targets: resolved.then_some(targets),
    })
}

/// What the rule's arguments let through.
struct Admits<'a> {
    provider: Option<&'a str>,
    artifact: Option<&'a str>,
    current_only: bool,
    plan_files: &'a [PlanFile],
}

fn check_targets<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    host: &PathHost,
    paths: &[String],
    admits: &Admits<'_>,
    targets: &mut Vec<PathBuf>,
) -> Option<bool> {
    let &Admits {
        provider,
        artifact,
        current_only,
        plan_files,
    } = admits;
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
        targets.push(match &remote {
            Some(facts) => absolute(PathBuf::from(&facts.files[index].resolved))?,
            None => resolve_local_target(reads, host, path, project.as_deref())?,
        });
    }

    for (path, candidate) in paths.iter().zip(targets.iter()) {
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
                is_resolved_plan_artifact(candidate, project, false)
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
        if !scratch
            .as_ref()?
            .contains(candidate, directory, plan_files, &host.plan_conversation)
        {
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

/// One entry of the rule's `plan_files`, as path parts below the provider's directory.
struct PlanFile(Vec<PlanPart>);

enum PlanPart {
    Name(String),
    /// `*`
    AnyName,
    /// `*.md`, the last part only.
    AnyMarkdown,
    /// `{conversation}`
    Conversation,
}

impl PlanFile {
    /// `None` when the entry is not `~/<directory>/`, then whole parts, then a file ending in
    /// `.md`. A provider reads its settings and hooks from other files, so no entry names them.
    fn parse(entry: &str, directory: &str) -> Option<Self> {
        let below = entry
            .strip_prefix("~/")?
            .strip_prefix(directory)?
            .strip_prefix('/')?;
        let (folders, file) = below.rsplit_once('/').unwrap_or(("", below));
        let mut parts = Vec::new();
        if below.contains('/') {
            for part in folders.split('/') {
                parts.push(match part {
                    "*" => PlanPart::AnyName,
                    "{conversation}" => PlanPart::Conversation,
                    name => PlanPart::Name(plain_name(name)?),
                });
            }
        }
        parts.push(match file.strip_suffix(".md")? {
            "*" => PlanPart::AnyMarkdown,
            stem => {
                plain_name(stem)?;
                PlanPart::Name(file.to_owned())
            }
        });
        Some(Self(parts))
    }

    /// Whether the resolved `file`, relative to the provider's directory, is this plan file.
    fn matches(&self, file: &Path, conversation: &PlanConversation) -> bool {
        let names: Option<Vec<&str>> = file
            .components()
            .map(|part| match part {
                Component::Normal(name) => name.to_str(),
                _ => None,
            })
            .collect();
        names.is_some_and(|names| {
            names.len() == self.0.len()
                && self.0.iter().zip(names).all(|(part, name)| match part {
                    PlanPart::Name(own) => own == name,
                    PlanPart::AnyName => true,
                    PlanPart::AnyMarkdown => name
                        .strip_suffix(".md")
                        .is_some_and(|stem| !stem.is_empty()),
                    PlanPart::Conversation => match conversation {
                        PlanConversation::Unchecked => true,
                        PlanConversation::Own(own) => own == name,
                        PlanConversation::Unknown => false,
                    },
                })
        })
    }
}

/// A name that stands for itself alone.
fn plain_name(name: &str) -> Option<String> {
    let plain = !matches!(name, "" | "." | "..")
        && !name.contains(['*', '?', '[', ']', '{', '}', '\\', '\0']);
    plain.then(|| name.to_owned())
}

/// The rule's plan files for `provider`. One bad entry, for any provider, makes the whole list
/// bad (`None`), so that a typing error is noticed.
fn plan_files_for(list: &Value, provider: Option<&str>, host: &PathHost) -> Option<Vec<PlanFile>> {
    let list = list.to_json();
    let mut own = Vec::new();
    for (name, entries) in list.as_object()? {
        let (_, directory) = host
            .plan_provider_dirs
            .iter()
            .find(|(known, _)| known == name)?;
        let files = entries
            .as_array()?
            .iter()
            .map(|entry| PlanFile::parse(entry.as_str()?, directory))
            .collect::<Option<Vec<_>>>()?;
        if provider == Some(name) {
            own = files;
        }
    }
    Some(own)
}

struct ScratchRoots<'a> {
    home: PathBuf,
    providers: Vec<(&'a str, PathBuf)>,
    temp: Vec<PathBuf>,
}

impl ScratchRoots<'_> {
    /// A provider directory also holds the settings that name commands for other sessions, so
    /// only the rule's plan files count there, and only in the active provider's directory.
    fn contains(
        &self,
        candidate: &Path,
        directory: &str,
        plan_files: &[PlanFile],
        conversation: &PlanConversation,
    ) -> bool {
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
            return root == active
                && candidate.strip_prefix(root).is_ok_and(|file| {
                    plan_files
                        .iter()
                        .any(|plan| plan.matches(file, conversation))
                });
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
