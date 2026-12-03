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

use super::{DefinitionsUnavailable, RuleDefinitionBody, RuleDefinitionSource, RuleTriggerEvent};

/// A rule row whose body passed validation.
#[derive(Debug, Clone, PartialEq)]
pub struct LoadedRule {
    pub id: Uuid,
    pub project_id: Option<Uuid>,
    pub name: String,
    pub priority: i32,
    pub body: RuleDefinitionBody,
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
    /// Rows already warned about, by ID and revision.
    warned: Mutex<HashSet<(Uuid, i64)>>,
}

impl<S: RuleDefinitionSource> RuleDefinitionsCache<S> {
    pub fn new(source: S) -> Self {
        Self {
            source,
            entries: Mutex::default(),
            warned: Mutex::default(),
        }
    }

    /// The validated rules for `triggers` as `project_id` sees them.
    pub async fn get(
        &self,
        triggers: &[RuleTriggerEvent],
        project_id: Option<Uuid>,
    ) -> Result<Arc<RuleSnapshot>, DefinitionsUnavailable> {
        let revision = self.source.revision().await?;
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
            match RuleDefinitionBody::parse(&row.definition) {
                Ok(body) => rules.push(LoadedRule {
                    id: row.id,
                    project_id: row.project_id,
                    name: row.name,
                    priority: row.priority,
                    body,
                }),
                Err(error) => {
                    invalid_count += 1;
                    if self.first_warning(row.id, revision) {
                        tracing::warn!(
                            target: "gobby.workflows",
                            rule_id = %row.id,
                            revision,
                            kind = ?error.kind(),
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

    /// Records the warning for `id` at `revision`; true when none was recorded yet. Revisions only
    /// advance, so records for older revisions are dropped.
    fn first_warning(&self, id: Uuid, revision: i64) -> bool {
        let mut warned = lock(&self.warned);
        warned.retain(|&(_, seen)| seen >= revision);
        warned.insert((id, revision))
    }
}

/// The guarded maps hold no invariant a panicking holder could break, so a poisoned lock is used
/// as is.
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
