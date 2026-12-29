//! The names of the services and families that run degraded.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Mutex, MutexGuard, PoisonError};

type CausesByService = BTreeMap<String, BTreeSet<Option<&'static str>>>;

/// The set of degraded names: a family's own name after an ordinary hook error, or a
/// service name such as `database_pool` or `gterm_host`.
#[derive(Debug, Default)]
pub struct DegradedServices {
    names: Mutex<CausesByService>,
}

impl DegradedServices {
    fn lock(&self) -> MutexGuard<'_, CausesByService> {
        self.names.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Marks `name` degraded.
    pub fn mark(&self, name: &str) {
        self.mark_with(name, None);
    }

    /// Clears the mark made by [`Self::mark`]. Named causes are independent.
    pub fn clear(&self, name: &str) {
        self.clear_with(name, None);
    }

    /// Marks a service degraded for one independently recoverable cause.
    pub fn mark_cause(&self, name: &str, cause: &'static str) {
        self.mark_with(name, Some(cause));
    }

    /// Clears one cause while preserving any other degradation of the service.
    pub fn clear_cause(&self, name: &str, cause: &'static str) {
        self.clear_with(name, Some(cause));
    }

    fn mark_with(&self, name: &str, cause: Option<&'static str>) {
        self.lock()
            .entry(name.to_owned())
            .or_default()
            .insert(cause);
    }

    fn clear_with(&self, name: &str, cause: Option<&'static str>) {
        let mut names = self.lock();
        if let Some(causes) = names.get_mut(name) {
            causes.remove(&cause);
            if causes.is_empty() {
                names.remove(name);
            }
        }
    }

    /// Every marked name, sorted.
    pub fn names(&self) -> Vec<String> {
        self.lock().keys().cloned().collect()
    }

    /// Whether `name` is marked.
    pub fn contains(&self, name: &str) -> bool {
        self.lock().contains_key(name)
    }
}
