//! Revision-fenced cache of validated rules.
//!
//! Successful lookups follow `_cached_rules` and `_load_rules_into_cache`
//! (src/gobby/workflows/engine/core.py:829-842): read the revision first, serve the entry when
//! its revision matches, otherwise load and tag the result with the revision read before the
//! load, so a write that commits during the load forces a reload on the next lookup. Python's
//! counter is in-process and cannot fail (revisions.py:57-61). Here the revision is a database
//! read on every lookup, and under DR7 a failed revision or row read returns
//! `DefinitionsUnavailable` and serves no cached rules.
//!
//! A body that fails validation is skipped and counted, as `_load_rules` does
//! (rule_selection.py:51-53). Its warning names the row ID, the revision and the error kind only,
//! once per row and revision across every cache key (DR7, L10). The row name, the body and the
//! error path stay out of the log, because each can carry user-written text.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};

use uuid::Uuid;

use super::{
    DefinitionsUnavailable, ErrorKind, RuleDefinitionBody, RuleDefinitionSource, RuleTriggerEvent,
};

/// A rule row whose body passed validation.
#[derive(Debug, Clone, PartialEq)]
pub struct LoadedRule {
    pub id: Uuid,
    pub project_id: Option<Uuid>,
    pub name: String,
    pub priority: i32,
    pub body: RuleDefinitionBody,
    /// The row's stored tags.
    pub tags: Vec<String>,
}

/// The validated rules for one trigger list and scope, at one revision.
#[derive(Debug, PartialEq)]
pub struct RuleSnapshot {
    pub revision: i64,
    pub rules: Vec<LoadedRule>,
    /// Rows skipped because their body failed validation.
    pub invalid_count: usize,
}

/// The ordered trigger list and the scope; `None` is the distinct global-only scope.
type CacheKey = (Vec<RuleTriggerEvent>, Option<Uuid>);

pub struct RuleDefinitionsCache<S> {
    source: S,
    entries: Mutex<HashMap<CacheKey, Arc<RuleSnapshot>>>,
    warnings: Mutex<Warnings>,
}

/// Rows already warned about, by ID and revision, and the lookups still running. A record is
/// dropped only once no running lookup can still warn at its revision.
#[derive(Default)]
struct Warnings {
    warned: HashSet<(Uuid, i64)>,
    /// Each running lookup's revision, or until its revision read returns, the newest revision
    /// any read had returned when it began. Revisions only advance, so that is a lower bound.
    running: HashMap<u64, i64>,
    next_lookup: u64,
    newest: i64,
}

/// A running lookup's registration, removed when the lookup ends or is dropped.
struct Lookup<'a> {
    warnings: &'a Mutex<Warnings>,
    id: u64,
}

impl Lookup<'_> {
    fn read(&self, revision: i64) {
        let mut warnings = lock(self.warnings);
        warnings.running.insert(self.id, revision);
        warnings.newest = warnings.newest.max(revision);
    }
}

impl Drop for Lookup<'_> {
    /// The floor can only rise when a lookup ends, so records below it are dropped here, once per
    /// lookup rather than once per warning.
    fn drop(&mut self) {
        let mut warnings = lock(self.warnings);
        warnings.running.remove(&self.id);
        let floor = warnings
            .running
            .values()
            .copied()
            .min()
            .unwrap_or(warnings.newest);
        warnings.warned.retain(|&(_, seen)| seen >= floor);
    }
}

impl<S: RuleDefinitionSource> RuleDefinitionsCache<S> {
    pub fn new(source: S) -> Self {
        Self {
            source,
            entries: Mutex::default(),
            warnings: Mutex::default(),
        }
    }

    /// The validated rules for `triggers` as `project_id` sees them.
    pub async fn get(
        &self,
        triggers: &[RuleTriggerEvent],
        project_id: Option<Uuid>,
    ) -> Result<Arc<RuleSnapshot>, DefinitionsUnavailable> {
        let lookup = self.begin();
        let revision = self.source.revision().await?;
        lookup.read(revision);
        let key = (triggers.to_vec(), project_id);
        if let Some(entry) = lock(&self.entries).get(&key)
            && entry.revision == revision
        {
            return Ok(Arc::clone(entry));
        }
        let rows = self.source.load(triggers, project_id).await?;
        let mut rules = Vec::with_capacity(rows.len());
        let mut invalid_count = 0;
        for row in rows {
            let parsed = match &row.definition {
                Some(definition) => {
                    RuleDefinitionBody::parse(definition).map_err(|error| error.kind().clone())
                }
                None => Err(ErrorKind::Undecodable),
            };
            match parsed {
                Ok(body) => rules.push(LoadedRule {
                    id: row.id,
                    project_id: row.project_id,
                    name: row.name,
                    priority: row.priority,
                    body,
                    tags: row.tags,
                }),
                Err(kind) => {
                    invalid_count += 1;
                    if self.first_warning(row.id, revision) {
                        tracing::warn!(
                            target: "gobby.workflows",
                            rule_id = %row.id,
                            revision,
                            kind = ?kind,
                            "skipping a rule definition whose body is invalid"
                        );
                    }
                }
            }
        }
        let snapshot = Arc::new(RuleSnapshot {
            revision,
            rules,
            invalid_count,
        });
        lock(&self.entries).insert(key, Arc::clone(&snapshot));
        Ok(snapshot)
    }

    fn begin(&self) -> Lookup<'_> {
        let mut warnings = lock(&self.warnings);
        let id = warnings.next_lookup;
        warnings.next_lookup += 1;
        let floor = warnings.newest;
        warnings.running.insert(id, floor);
        Lookup {
            warnings: &self.warnings,
            id,
        }
    }

    /// Records the warning for `id` at `revision`; true when none was recorded yet.
    fn first_warning(&self, id: Uuid, revision: i64) -> bool {
        lock(&self.warnings).warned.insert((id, revision))
    }
}

/// The guarded maps hold no invariant a panicking holder could break, so a poisoned lock is used
/// as is.
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
