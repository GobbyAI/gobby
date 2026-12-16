//! Dormant skill source selection and GitHub snapshot acquisition.
//!
//! Nothing here is wired to a route: a GitHub snapshot is taken only by a caller that passes
//! [`github_checkout`] (or a fixture) to [`acquire_github_snapshot`]. No checkout is cached or
//! reused; every acquisition clones into a fresh private stage that is always removed.

use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::git_child::{GitChildError, GitExit, GitHubRepository, clone_github};

use crate::parser::{MAX_SKILL_MD_BYTES, ParsedSkill, parse_skill};

/// How long a GitHub checkout may run.
pub const CHECKOUT_DEADLINE: Duration = Duration::from_secs(120);

const ENTRY: &str = "SKILL.md";
const CHECKOUT: &str = "checkout";

#[derive(Debug, PartialEq, Eq)]
pub enum SkillSource {
    Local(PathBuf),
    Zip(PathBuf),
    GitHub(GitHubSource),
}

#[derive(Debug, PartialEq, Eq)]
pub struct GitHubSource {
    remote: GitHubRepository,
    path: Option<PathBuf>,
}

impl GitHubSource {
    /// Parse `owner/repo[#ref]`, `github:owner/repo[#ref]` or
    /// `https://github.com/owner/repo[/tree/ref[/path]]`. Errors never echo the input.
    pub fn parse(input: &str) -> Result<Self, DomainError> {
        let input = input.trim();
        let full = input
            .strip_prefix("https://github.com/")
            .or_else(|| input.strip_prefix("http://github.com/"));
        let (owner, repository, reference, path) = match full {
            Some(rest) => parse_url_path(rest)?,
            None => {
                let short = input.strip_prefix("github:").unwrap_or(input);
                let (short, reference) = match short.rsplit_once('#') {
                    Some((short, reference)) => (short, Some(reference)),
                    None => (short, None),
                };
                let (owner, repository) = owner_repository(short)?;
                (owner, repository, reference, None)
            }
        };
        let repository = repository.strip_suffix(".git").unwrap_or(repository);
        let remote = GitHubRepository::new(owner, repository, reference)
            .ok_or_else(|| invalid("Invalid GitHub repository reference"))?;
        Ok(Self { remote, path })
    }

    pub fn owner(&self) -> &str {
        self.remote.owner()
    }

    pub fn repository(&self) -> &str {
        self.remote.repository()
    }

    pub fn reference(&self) -> Option<&str> {
        self.remote.reference()
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }
}

type UrlParts<'a> = (&'a str, &'a str, Option<&'a str>, Option<PathBuf>);

fn parse_url_path(rest: &str) -> Result<UrlParts<'_>, DomainError> {
    let rest = rest.trim_end_matches('/');
    let rest = rest.strip_suffix(".git").unwrap_or(rest);
    let mut parts = rest.split('/');
    let (Some(owner), Some(repository)) = (parts.next(), parts.next()) else {
        return Err(invalid("Invalid GitHub repository reference"));
    };
    let (reference, path) = match parts.next() {
        None => (None, None),
        Some("tree") => {
            let reference = parts
                .next()
                .ok_or_else(|| invalid("Invalid GitHub repository reference"))?;
            let segments: Vec<&str> = parts.collect();
            let path = (!segments.is_empty())
                .then(|| relative_path(&segments))
                .transpose()?;
            (Some(reference), path)
        }
        Some(_) => return Err(invalid("Unsupported GitHub URL form")),
    };
    Ok((owner, repository, reference, path))
}

fn owner_repository(short: &str) -> Result<(&str, &str), DomainError> {
    match short.split_once('/') {
        Some((owner, repository)) if !repository.contains('/') => Ok((owner, repository)),
        _ => Err(invalid("Invalid GitHub repository reference")),
    }
}

fn relative_path(segments: &[&str]) -> Result<PathBuf, DomainError> {
    let path: PathBuf = segments.iter().collect();
    let normal = path
        .components()
        .all(|component| matches!(component, Component::Normal(_)));
    let safe = segments
        .iter()
        .all(|segment| !matches!(*segment, "" | "." | "..") && !segment.contains(['\\', '\0']));
    if normal && safe && path.components().count() == segments.len() {
        Ok(path)
    } else {
        Err(invalid("Invalid GitHub skill path"))
    }
}

#[derive(Debug)]
pub struct GitHubSnapshot {
    pub skill: ParsedSkill,
    pub source: GitHubSource,
}

/// Classify an install source. Explicit GitHub forms are always GitHub; a bare
/// `owner/repo[#ref]` is GitHub only when no such path exists under `working_directory`; any
/// other URL is refused; a `.zip` suffix is a ZIP file; everything else is a local path.
pub fn classify_source(working_directory: &Path, input: &str) -> Result<SkillSource, DomainError> {
    let input = input.trim();
    let explicit = ["github:", "https://github.com/", "http://github.com/"]
        .iter()
        .any(|prefix| input.starts_with(prefix));
    if explicit || (is_bare_github(input) && !working_directory.join(input).exists()) {
        return GitHubSource::parse(input).map(SkillSource::GitHub);
    }
    if input.starts_with("http://") || input.starts_with("https://") {
        return Err(invalid("Unsupported skill source URL"));
    }
    let path = working_directory.join(input);
    Ok(if input.ends_with(".zip") {
        SkillSource::Zip(path)
    } else {
        SkillSource::Local(path)
    })
}

fn is_bare_github(input: &str) -> bool {
    let short = input.split_once('#').map_or(input, |(short, _)| short);
    owner_repository(short)
        .is_ok_and(|(owner, repository)| GitHubRepository::new(owner, repository, None).is_some())
}

/// Check out `source` into a fresh private stage under `stage_parent` and parse its selected
/// skill. The stage is removed on every outcome. A checkout failure or a cancellation
/// observed before publication returns an error and publishes nothing; cancellation does not
/// interrupt a running checkout.
pub fn acquire_github_snapshot(
    stage_parent: &Path,
    source: GitHubSource,
    cancelled: impl Fn() -> bool,
    checkout: impl FnOnce(&Path, &GitHubSource, Duration) -> Result<(), DomainError>,
) -> Result<GitHubSnapshot, DomainError> {
    if cancelled() {
        return Err(cancellation());
    }
    let stage = Stage::create(stage_parent)?;
    let root = stage.0.join(CHECKOUT);
    checkout(&root, &source, CHECKOUT_DEADLINE)?;
    let skill = read_selected(&root, source.path())?;
    if cancelled() {
        return Err(cancellation());
    }
    Ok(GitHubSnapshot { skill, source })
}

fn cancellation() -> DomainError {
    unavailable("GitHub acquisition cancelled")
}

/// The production checkout for [`acquire_github_snapshot`]: a shallow clone through the shared
/// Git runner under its isolated GitHub policy. `checkout` must be absolute. Diagnostics are
/// fixed text and never carry Git's output.
pub fn github_checkout(
    checkout: &Path,
    source: &GitHubSource,
    deadline: Duration,
) -> Result<(), DomainError> {
    let stage = checkout
        .parent()
        .ok_or_else(|| invalid("Invalid GitHub checkout path"))?;
    match clone_github(&source.remote, stage, checkout, deadline) {
        Ok(output) if output.status == GitExit::Code(0) => Ok(()),
        Ok(_) => Err(unavailable("GitHub checkout failed")),
        Err(GitChildError::TimedOut) => Err(unavailable("GitHub checkout timed out")),
        Err(GitChildError::SpawnFailed) => Err(unavailable("GitHub checkout could not run")),
    }
}

struct Stage(PathBuf);

impl Stage {
    /// A new owner-only directory; an existing name is never reused.
    #[cfg(unix)]
    fn create(parent: &Path) -> Result<Self, DomainError> {
        use std::os::unix::fs::DirBuilderExt;

        let path = parent.join(format!(".skill-stage-{}", uuid::Uuid::new_v4()));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .map_err(DomainError::internal)?;
        Ok(Self(path))
    }

    /// No verified owner-only stage exists on this platform yet, so acquisition fails closed.
    #[cfg(not(unix))]
    fn create(_parent: &Path) -> Result<Self, DomainError> {
        Err(unavailable("GitHub acquisition needs a private stage"))
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Every component from the checkout root to the selected directory must be a real
/// directory, never a link, and the document must resolve inside the checkout.
fn read_selected(root: &Path, relative: Option<&Path>) -> Result<ParsedSkill, DomainError> {
    let mut directory = root.to_path_buf();
    real_directory(&directory)?;
    for component in relative.into_iter().flat_map(Path::components) {
        let Component::Normal(name) = component else {
            return Err(unconfined());
        };
        directory.push(name);
        real_directory(&directory)?;
    }
    let document = directory.join(ENTRY);
    match fs::symlink_metadata(&document) {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => return Err(unconfined()),
        Err(_) => {
            return Err(DomainError::new(
                DomainErrorClass::Missing,
                "GitHub skill document not found",
            ));
        }
    }
    let real_root = fs::canonicalize(root).map_err(DomainError::internal)?;
    let real_document = fs::canonicalize(&document).map_err(DomainError::internal)?;
    if !real_document.starts_with(&real_root) {
        return Err(unconfined());
    }
    let mut bytes = Vec::new();
    fs::File::open(&real_document)
        .and_then(|file| {
            file.take(MAX_SKILL_MD_BYTES as u64 + 1)
                .read_to_end(&mut bytes)
        })
        .map_err(DomainError::internal)?;
    parse_skill(&bytes).map_err(|_| invalid("Invalid GitHub skill document"))
}

fn real_directory(path: &Path) -> Result<(), DomainError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => Ok(()),
        _ => Err(unconfined()),
    }
}

fn unconfined() -> DomainError {
    DomainError::new(
        DomainErrorClass::Forbidden,
        "GitHub skill path is not confined to the checkout",
    )
}

fn invalid(message: &'static str) -> DomainError {
    DomainError::new(DomainErrorClass::Validation, message)
}

fn unavailable(message: &'static str) -> DomainError {
    DomainError::new(DomainErrorClass::Unavailable, message)
}
