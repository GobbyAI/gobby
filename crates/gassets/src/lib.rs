//! Bundled content for the Gobby daemon.

/// The Git-selected source assets captured when this crate was built.
pub static BUNDLED: AssetTree = AssetTree::new(include!(concat!(env!("OUT_DIR"), "/assets.rs")));

/// Optional project commands and prompts, keyed by provider and package-relative path.
pub static PROVIDER_CONTENT: AssetTree =
    AssetTree::new(include!(concat!(env!("OUT_DIR"), "/provider_assets.rs")));

/// Immutable assets indexed by portable keys relative to the bundle root.
pub struct AssetTree {
    entries: &'static [(&'static str, &'static [u8])],
}

impl AssetTree {
    pub const fn new(entries: &'static [(&'static str, &'static [u8])]) -> Self {
        Self { entries }
    }

    /// Read an exact bundle-relative key.
    pub fn get(&self, key: &str) -> Option<&'static [u8]> {
        self.entries
            .iter()
            .find_map(|&(name, bytes)| (name == key).then_some(bytes))
    }

    /// Iterate over files below a directory. An empty directory selects the entire tree.
    pub fn under(&self, directory: &str) -> impl Iterator<Item = (&'static str, &'static [u8])> {
        self.entries.iter().copied().filter(move |(name, _)| {
            directory.is_empty()
                || name
                    .strip_prefix(directory)
                    .is_some_and(|suffix| suffix.starts_with('/'))
        })
    }
}
