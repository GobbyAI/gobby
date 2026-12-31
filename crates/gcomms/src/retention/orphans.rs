//! Aged attachment files that no message row names. The reference rule is shared; each
//! platform reaches the files its own way.

use std::collections::HashSet;
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

#[cfg(any(not(unix), test))]
mod portable;
#[cfg(unix)]
mod unix;

#[cfg(not(unix))]
pub use portable::sweep_orphan_files;
#[cfg(unix)]
pub use unix::sweep_orphan_files;

struct References {
    paths: HashSet<PathBuf>,
    fallback_names: HashSet<OsString>,
}

impl References {
    fn collect(paths: Vec<String>, storage: &Path, canonical_root: &Path) -> Self {
        let mut references = Self {
            paths: HashSet::new(),
            fallback_names: HashSet::new(),
        };
        let home = std::env::var_os("HOME").map(PathBuf::from);
        for raw in paths {
            let path = Path::new(&raw);
            let expanded = super::expand_user(&raw, home.as_deref());
            let locator = expanded.as_deref().unwrap_or(path);
            let managed_relative = locator
                .strip_prefix(storage)
                .or_else(|_| locator.strip_prefix(canonical_root))
                .ok()
                .filter(|relative| {
                    relative
                        .components()
                        .all(|part| matches!(part, Component::Normal(_)))
                });
            // Preserve the locator that the writer recorded even if the configured path moves.
            if let Some(relative) = managed_relative {
                references.paths.insert(canonical_root.join(relative));
            }
            let alternate_spelling = managed_relative.is_none();
            let normalized = expanded.and_then(|path| std::fs::canonicalize(path).ok());
            // A writer records the actual file name. Preserve it when an alternate spelling
            // resolves through an ancestor that can move during normalization.
            if (alternate_spelling || normalized.is_none())
                && let Some(name) = path.file_name()
            {
                references.fallback_names.insert(name.to_owned());
            }
            references
                .paths
                .insert(normalized.unwrap_or_else(|| path.to_owned()));
        }
        references
    }

    fn contains(&self, path: &Path) -> bool {
        self.paths.contains(path)
            || path
                .file_name()
                .is_some_and(|name| self.fallback_names.contains(name))
    }
}

#[cfg(test)]
mod tests;
