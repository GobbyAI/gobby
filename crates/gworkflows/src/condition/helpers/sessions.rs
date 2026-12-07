//! Session scope, launch authority and capability helpers
//! (`condition_helpers_sessions.py`, `agent_resolver.py:47-65`, `agent_models.py:31-45,431-449`).

use std::collections::{HashMap, HashSet};

use gobby_core::capabilities::holds_capability;

use super::posix_glob::full_match;
use crate::condition::HelperError;
use crate::condition::rule_queries::{
    AgentDefinitions, DefinitionRecord, SessionQueries, SessionRecord,
};

/// The capability that lets a definition commit declared paths straight to the integration
/// branch (`agent_models.py:29`).
pub const DIRECT_INTEGRATION_COMMIT: &str = "direct_integration_commit";

/// Pipeline sessions crossed before the launcher must be found, inclusive of the last
/// (`condition_helpers_sessions.py:188,203`).
pub const PIPELINE_LAUNCHER_MAX_HOPS: usize = 5;

/// One delivery's reads. Answers are memoized for the delivery; failures are not.
pub struct Reads<'q, Q: ?Sized> {
    queries: &'q mut Q,
    session_memo: HashMap<(String, Option<String>), Option<SessionRecord>>,
    definition_memo: HashMap<String, Option<DefinitionRecord>>,
}

/// The reads one delivery's helpers need.
pub trait HelperQueries: SessionQueries + AgentDefinitions {}

impl<T: SessionQueries + AgentDefinitions + ?Sized> HelperQueries for T {}

impl<'q, Q: HelperQueries + ?Sized> Reads<'q, Q> {
    pub fn new(queries: &'q mut Q) -> Self {
        Self {
            queries,
            session_memo: HashMap::new(),
            definition_memo: HashMap::new(),
        }
    }

    /// The underlying reads, for answers that are never memoized.
    pub fn queries(&mut self) -> &mut Q {
        self.queries
    }

    /// The session `reference` names, within `project_id` when given.
    pub async fn session(
        &mut self,
        reference: &str,
        project_id: Option<&str>,
    ) -> Result<Option<SessionRecord>, HelperError> {
        let key = (reference.to_owned(), project_id.map(str::to_owned));
        if let Some(found) = self.session_memo.get(&key) {
            return Ok(found.clone());
        }
        let found = self.queries.session(reference, project_id).await?;
        if let Some(record) = &found {
            // A record read through any reference is also the answer for its id.
            self.session_memo
                .insert((record.id.clone(), None), found.clone());
        }
        self.session_memo.insert(key, found.clone());
        Ok(found)
    }

    /// The session's enabled definition; a disabled or unknown one reads as `None`
    /// (`agent_resolver.py:22-44`).
    pub async fn definition(
        &mut self,
        session_id: &str,
    ) -> Result<Option<DefinitionRecord>, HelperError> {
        if let Some(found) = self.definition_memo.get(session_id) {
            return Ok(found.clone());
        }
        let found = self
            .queries
            .session_definition(session_id)
            .await?
            .filter(|definition| definition.enabled);
        self.definition_memo
            .insert(session_id.to_owned(), found.clone());
        Ok(found)
    }

    /// Whether `ancestor` is in `descendant`'s parent chain; a session is not its own ancestor
    /// and a cycle ends the walk (`_lineage_discovery.py:107-135`).
    async fn is_ancestor(&mut self, ancestor: &str, descendant: &str) -> Result<bool, HelperError> {
        let mut current = descendant.to_owned();
        let mut seen = HashSet::new();
        loop {
            let Some(parent) = self
                .session(&current, None)
                .await?
                .and_then(|record| record.parent_id)
            else {
                return Ok(false);
            };
            if parent == ancestor {
                return Ok(true);
            }
            if !seen.insert(parent.clone()) {
                return Ok(false);
            }
            current = parent;
        }
    }
}

/// False only when a resolvable caller provably cannot reach the target: its own session, its
/// project and its agent tree in either direction are in scope. A missing or unresolvable
/// caller or target passes, for the tool to refuse itself (`condition_helpers_sessions.py:90-128`).
pub async fn send_keys_target_in_scope(
    reads: &mut Reads<'_, impl HelperQueries + ?Sized>,
    caller: Option<&str>,
    target: Option<&str>,
) -> Result<bool, HelperError> {
    let (Some(caller), Some(target)) = (
        caller.filter(|c| !c.is_empty()),
        target.filter(|t| !t.is_empty()),
    ) else {
        return Ok(true);
    };
    let Some(caller) = reads.session(caller, None).await? else {
        return Ok(true);
    };
    let Some(target) = reads.session(target, caller.project_id.as_deref()).await? else {
        return Ok(true);
    };
    if target.project_id == caller.project_id || target.id == caller.id {
        return Ok(true);
    }
    Ok(reads.is_ancestor(&caller.id, &target.id).await?
        || reads.is_ancestor(&target.id, &caller.id).await?)
}

/// Why a launch authority could not be found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LaunchError {
    /// No caller, or a session in the chain does not exist.
    Missing,
    /// A pipeline session without a launching session.
    Orphan,
    Cycle,
    /// More than [`PIPELINE_LAUNCHER_MAX_HOPS`] pipeline sessions.
    Depth,
    Read(HelperError),
}

impl From<HelperError> for LaunchError {
    fn from(error: HelperError) -> Self {
        Self::Read(error)
    }
}

/// The session whose spawn authority `caller` exercises: a pipeline executor acts for its first
/// non-pipeline ancestor, any other session for itself (`condition_helpers_sessions.py:191-214`).
pub async fn spawn_authority_session(
    reads: &mut Reads<'_, impl HelperQueries + ?Sized>,
    caller: Option<&str>,
) -> Result<String, LaunchError> {
    let mut reference = caller
        .filter(|c| !c.is_empty())
        .ok_or(LaunchError::Missing)?
        .to_owned();
    let mut crossed = HashSet::new();
    for _ in 0..=PIPELINE_LAUNCHER_MAX_HOPS {
        let session = reads
            .session(&reference, None)
            .await?
            .ok_or(LaunchError::Missing)?;
        if session.source.as_deref() != Some("pipeline") || session.agent_run_id.is_some() {
            return Ok(session.id);
        }
        if !crossed.insert(session.id.clone()) {
            return Err(LaunchError::Cycle);
        }
        reference = session
            .parent_id
            .filter(|parent| !parent.is_empty())
            .ok_or(LaunchError::Orphan)?;
    }
    Err(LaunchError::Depth)
}

/// Whether the session's definition passes a restriction check; the wildcard passes every one.
pub async fn session_has_capability(
    reads: &mut Reads<'_, impl HelperQueries + ?Sized>,
    session_id: &str,
    capability: &str,
) -> Result<bool, HelperError> {
    Ok(reads
        .definition(session_id)
        .await?
        .is_some_and(|definition| holds_capability(&definition.capabilities, capability)))
}

/// Whether the session's definition names a behavior switch literally; the wildcard never does.
pub async fn session_declares_capability(
    reads: &mut Reads<'_, impl HelperQueries + ?Sized>,
    session_id: &str,
    capability: &str,
) -> Result<bool, HelperError> {
    Ok(reads
        .definition(session_id)
        .await?
        .is_some_and(|definition| {
            definition
                .capabilities
                .iter()
                .any(|held| held == capability)
        }))
}

/// Whether the session's direct-commit grant covers every path: the capability, a nonempty glob
/// list and at least one path, each matching a glob whose `*` stops at `/`.
pub async fn session_declared_paths_cover(
    reads: &mut Reads<'_, impl HelperQueries + ?Sized>,
    session_id: &str,
    paths: &[String],
) -> Result<bool, HelperError> {
    let Some(definition) = reads.definition(session_id).await? else {
        return Ok(false);
    };
    let globs = &definition.direct_integration_commit_paths;
    if !holds_capability(&definition.capabilities, DIRECT_INTEGRATION_COMMIT)
        || globs.is_empty()
        || paths.is_empty()
    {
        return Ok(false);
    }
    Ok(paths
        .iter()
        .all(|path| globs.iter().any(|glob| full_match(path, glob))))
}
