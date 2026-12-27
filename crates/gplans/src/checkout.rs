//! Registered checkout selection and plan path validation.

use std::io;
use std::path::{Component, Path, PathBuf};

#[derive(Debug, thiserror::Error)]
pub enum PlanPathError {
    #[error("no registered checkout applies to the plan path")]
    MissingCheckout,
    #[error("checkout root cannot be resolved: {path}")]
    Checkout { path: PathBuf, source: io::Error },
    #[error("plan path escapes project root: {0}")]
    Escape(PathBuf),
    #[error("symlinked plan paths are forbidden: {0}")]
    Symlink(PathBuf),
    #[error("plan path cannot be resolved: {path}")]
    Unresolvable { path: PathBuf, source: io::Error },
    #[error("plan path is not a regular file: {0}")]
    NotRegularFile(PathBuf),
}

/// Select a root from the checkouts authorized for the plan's project and machine.
/// Absolute paths use their nearest registered ancestor. Relative paths use the
/// caller's workspace. If neither selects an overlay, use the primary checkout.
pub fn select_plan_root(
    plan_path: &Path,
    caller_workspace: Option<&Path>,
    overlays: &[&Path],
    primary: Option<&Path>,
) -> Result<PathBuf, PlanPathError> {
    canonical_checkout_root(select_registered_plan_root(
        plan_path,
        caller_workspace,
        overlays,
        primary,
    )?)
}

/// Return the registry's spelling so callers can open the root without following a final link.
pub fn select_registered_plan_root<'a>(
    plan_path: &Path,
    caller_workspace: Option<&Path>,
    overlays: &[&'a Path],
    primary: Option<&'a Path>,
) -> Result<&'a Path, PlanPathError> {
    let start = if plan_path.is_absolute() {
        collapse_dot_segments(plan_path)
            .parent()
            .map(Path::to_path_buf)
    } else {
        caller_workspace
            .filter(|workspace| workspace.is_absolute())
            .map(collapse_dot_segments)
    };
    if let Some(start) = start
        && !overlays.is_empty()
    {
        for ancestor in start.ancestors() {
            let registered = registered_overlay(ancestor, overlays).or_else(|| {
                let canonical = ancestor.canonicalize().ok()?;
                registered_overlay(&canonical, overlays)
            });
            if let Some(root) = registered {
                return Ok(root);
            }
        }
    }
    primary.ok_or(PlanPathError::MissingCheckout)
}

fn registered_overlay<'a>(candidate: &Path, overlays: &[&'a Path]) -> Option<&'a Path> {
    #[cfg(windows)]
    let candidate = dos_spelling(candidate);
    overlays.iter().copied().find(|root| {
        #[cfg(windows)]
        let root = &dos_spelling(root);
        *root == candidate
    })
}

fn canonical_checkout_root(root: &Path) -> Result<PathBuf, PlanPathError> {
    let checkout_error = |source| PlanPathError::Checkout {
        path: root.to_path_buf(),
        source,
    };
    let canonical = root.canonicalize().map_err(checkout_error)?;
    if !canonical.metadata().map_err(checkout_error)?.is_dir() {
        return Err(checkout_error(io::Error::from(
            io::ErrorKind::NotADirectory,
        )));
    }
    Ok(canonical)
}

/// Resolve an existing regular plan file within the already selected checkout.
/// Relative paths are rooted at the checkout. Symlink components of the plan
/// path are refused even when their targets are inside that checkout.
pub fn normalize_plan_path(root: &Path, plan_path: &Path) -> Result<PathBuf, PlanPathError> {
    let root = root
        .canonicalize()
        .map_err(|source| PlanPathError::Checkout {
            path: root.to_path_buf(),
            source,
        })?;
    let lexical = collapse_dot_segments(&root.join(plan_path));
    // Windows canonicalization returns a verbatim prefix. Compare ordinary
    // absolute input against that same checkout without following the input.
    #[cfg(windows)]
    let (comparison_path, comparison_root) = (dos_spelling(&lexical), dos_spelling(&root));
    #[cfg(not(windows))]
    let (comparison_path, comparison_root) = (&lexical, &root);
    let relative = comparison_path
        .strip_prefix(comparison_root)
        .map_err(|_| PlanPathError::Escape(plan_path.to_path_buf()))?;
    let mut current = root.clone();
    for component in relative {
        current.push(component);
        if current.is_symlink() {
            return Err(PlanPathError::Symlink(plan_path.to_path_buf()));
        }
    }

    let resolved = current
        .canonicalize()
        .map_err(|source| PlanPathError::Unresolvable {
            path: plan_path.to_path_buf(),
            source,
        })?;
    if !resolved.starts_with(root) {
        return Err(PlanPathError::Escape(plan_path.to_path_buf()));
    }
    if !resolved.is_file() {
        return Err(PlanPathError::NotRegularFile(plan_path.to_path_buf()));
    }
    Ok(resolved)
}

// This runs on an absolute path before touching its components, like abspath.
fn collapse_dot_segments(path: &Path) -> PathBuf {
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                result.pop();
            }
            _ => result.push(component.as_os_str()),
        }
    }
    result
}

#[cfg(windows)]
fn dos_spelling(path: &Path) -> PathBuf {
    use std::ffi::OsString;
    use std::path::Prefix;

    let mut components = path.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return path.to_path_buf();
    };
    let mut spelling = match prefix.kind() {
        Prefix::VerbatimDisk(drive) => OsString::from(format!("{}:", char::from(drive))),
        Prefix::VerbatimUNC(server, share) => {
            let mut unc = OsString::from("\\\\");
            unc.push(server);
            unc.push("\\");
            unc.push(share);
            unc
        }
        _ => return path.to_path_buf(),
    };
    spelling.push(components.as_path());
    spelling.into()
}
