//! Bundled content for the Gobby daemon.

/// Immutable assets indexed by portable keys relative to the bundle root.
pub struct AssetTree {
    entries: &'static [(&'static str, &'static [u8])],
}

impl AssetTree {
    pub const fn new(entries: &'static [(&'static str, &'static [u8])]) -> Self {
        Self { entries }
    }

    pub fn get(&self, _key: &str) -> Option<&'static [u8]> {
        let _ = self.entries;
        None
    }

    pub fn under(&self, _directory: &str) -> impl Iterator<Item = (&'static str, &'static [u8])> {
        std::iter::empty()
    }
}
