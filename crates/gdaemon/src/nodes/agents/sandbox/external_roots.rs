//! Accept-time checks for the external write roots a hub forwards with `agent.spawn`. The node
//! is the enforcement point: each root must resolve on this node's own disk, and the run is
//! refused before it is accepted when one does not.

use super::paths;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

/// Refuses a root this node cannot grant. The `Err` text is the message the hub reports.
/// `hub` holds the credential authorities the hub names.
pub fn validate_external_write_roots(
    roots: &[String],
    gobby: &Path,
    home: &Path,
    env: &BTreeMap<String, String>,
    hub: &[PathBuf],
    operator_bootstrap: Option<&Path>,
) -> Result<(), String> {
    roots.iter().try_for_each(|root| {
        validate_root(root, gobby, home, env, hub, operator_bootstrap).map(drop)
    })
}

/// The check for Python's hub, which sends the requested roots among the operator's own paths.
/// A path meets the rule of the policy compiler here, before the run is accepted.
#[cfg(unix)]
pub(crate) fn validate_unmarked_write_paths(
    write_paths: &[String],
    gobby: &Path,
    home: &Path,
    env: &BTreeMap<String, String>,
    hub: &[PathBuf],
    operator_bootstrap: Option<&Path>,
) -> Result<(), String> {
    for path in write_paths {
        let allowed = [paths::text(&resolve_root(path, home)?)];
        paths::assert_sensitive_path_contract(
            &[allowed.as_slice()],
            gobby,
            home,
            env,
            hub,
            operator_bootstrap,
        )
        .map_err(|error| {
            format!("External write root overlaps a protected root: {path} ({error})")
        })?;
    }
    Ok(())
}

/// Returns the same canonical paths checked by the node's accept-time validator.
pub(crate) fn canonical_external_write_roots(
    roots: &[String],
    gobby: &Path,
    home: &Path,
    env: &BTreeMap<String, String>,
    hub: &[PathBuf],
    operator_bootstrap: Option<&Path>,
) -> Result<Vec<String>, String> {
    roots
        .iter()
        .map(|root| {
            validate_root(root, gobby, home, env, hub, operator_bootstrap)?
                .into_os_string()
                .into_string()
                .map_err(|_| format!("External write root is not valid UTF-8: {root}"))
        })
        .collect()
}

/// The existing directory `root` names on this node, other than a filesystem or home root.
fn resolve_root(root: &str, home: &Path) -> Result<PathBuf, String> {
    if !Path::new(root).is_absolute() {
        return Err(format!("External write root must be absolute: {root}"));
    }
    let canonical = fs::canonicalize(root)
        .map_err(|_| format!("Target node cannot resolve external write root: {root}"))?;
    if !canonical.is_dir() {
        return Err(format!(
            "External write root must be an existing directory: {root}"
        ));
    }
    let home_canonical = fs::canonicalize(home).ok();
    if canonical.parent().is_none() || home_canonical.as_deref() == Some(canonical.as_path()) {
        return Err(format!(
            "Filesystem and home roots cannot be granted: {root}"
        ));
    }
    Ok(canonical)
}

fn validate_root(
    root: &str,
    gobby: &Path,
    home: &Path,
    env: &BTreeMap<String, String>,
    hub: &[PathBuf],
    operator_bootstrap: Option<&Path>,
) -> Result<PathBuf, String> {
    let canonical = resolve_root(root, home)?;
    // Stricter than the policy compiler: a root inside a protected one is refused as well.
    let mut protected = paths::sensitive_roots(gobby, home, env, hub, operator_bootstrap);
    protected.extend(paths::sensitive_write_roots(
        gobby,
        home,
        env,
        hub,
        operator_bootstrap,
    ));
    if protected.iter().any(|path| {
        let path = paths::resolve_nonstrict(Path::new(path));
        canonical.starts_with(&path) || path.starts_with(&canonical)
    }) {
        return Err(format!(
            "External write root overlaps a protected root: {root}"
        ));
    }
    Ok(canonical)
}

#[cfg(test)]
#[path = "external_roots/tests.rs"]
mod tests;
