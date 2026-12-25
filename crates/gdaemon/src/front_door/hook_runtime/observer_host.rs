//! Host-side reads for dormant native observers.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gobby_core::family::ConfigEpoch;
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_core::session_variables::{SessionVariableError, SessionVariableMutation, mutate_in};
use gobby_sessions::execution_chain::native_exec_failures::NativeFailureCache;
use gobby_sessions::model::SessionRow;
use gobby_sessions::store::{RowLock, SessionSelector, session_rows};
use gobby_sessions::transcripts::paths::TranscriptFolders;
use gobby_sessions::transcripts::raw_read::{
    TranscriptReference, TranscriptReferenceError, TranscriptRoots,
};
use gobby_sessions::variables::full_layered_variables;
use gobby_workflows::engine::observers::task_bindings::{
    native_completion_abandoned, native_failure_candidates, retire_native_failures,
};
use gobby_workflows::engine::observers::{
    ClaimRepair, ContextConfig, HubObserverReads, ObserverRead, ObserverReads,
    SessionRow as ObserverSession, TaskLink, TaskRow, VariableMutator,
    normalize_task_checkout_root, tdd_skill_from_config,
};
use gobby_workflows::event::{HookEvent, HookEventType};
use serde_json::{Map, Value};
use tokio::sync::{Semaphore, watch};
use uuid::Uuid;

/// Hub-owned transcript roots and the shared limit for blocking transcript reads.
pub struct ObserverTranscripts<'a> {
    pub local_machine: Uuid,
    pub roots: TranscriptRoots<'a>,
    pub user_home: &'a Path,
    pub permits: &'a Arc<Semaphore>,
}

impl ObserverTranscripts<'_> {
    /// Read the primary transcript of the already admitted session. The supplied path may
    /// identify the stored transcript, but never selects a different file to open.
    pub async fn read(
        &self,
        row: &SessionRow,
        session_id: Uuid,
        path: &str,
        tail: Option<u64>,
    ) -> ObserverRead<String> {
        self.read_primary(row, session_id, path, tail.is_some(), move |file| {
            transcript_lines(file, tail)
        })
        .await
    }

    async fn read_primary<T: Send + 'static>(
        &self,
        row: &SessionRow,
        session_id: Uuid,
        path: &str,
        expand_tilde: bool,
        read: impl FnOnce(File) -> io::Result<T> + Send + 'static,
    ) -> ObserverRead<T> {
        if row.id != session_id
            || self.local_machine.is_nil()
            || row.machine_id != self.local_machine
        {
            return ObserverRead::Unavailable;
        }
        let Some(stored) = row
            .transcript_path
            .as_deref()
            .filter(|path| !path.is_empty())
        else {
            return ObserverRead::Missing;
        };
        let (requested, stored) = if expand_tilde {
            (
                expand_home(path, self.user_home),
                expand_home(stored, self.user_home),
            )
        } else {
            (
                Cow::Borrowed(Path::new(path)),
                Cow::Borrowed(Path::new(stored)),
            )
        };
        if path.trim().is_empty()
            || !stored.is_absolute()
            || requested.as_os_str() != stored.as_os_str()
        {
            return ObserverRead::Unavailable;
        }
        let Some(stored) = stored.to_str() else {
            return ObserverRead::Unavailable;
        };
        let Ok(permit) = Arc::clone(self.permits).acquire_owned().await else {
            return ObserverRead::Unavailable;
        };
        let mut row = row.clone();
        row.transcript_path = Some(stored.to_owned());
        let local_machine = self.local_machine;
        let transcript_roots = self.roots.transcript_roots.to_vec();
        let archive_dir = self.roots.archive_dir.to_path_buf();
        let result = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let roots = TranscriptRoots {
                transcript_roots: &transcript_roots,
                archive_dir: &archive_dir,
            };
            let file = TranscriptReference::from_session_row(&row, local_machine, &roots)?
                .open_primary()?;
            read(file).map_err(TranscriptReferenceError::Unreadable)
        })
        .await;
        match result {
            Ok(Ok(text)) => ObserverRead::Available(text),
            Ok(Err(TranscriptReferenceError::Missing | TranscriptReferenceError::NoTranscript)) => {
                ObserverRead::Missing
            }
            _ => ObserverRead::Unavailable,
        }
    }
}

fn expand_home<'a>(path: &'a str, home: &Path) -> Cow<'a, Path> {
    if path == "~" {
        return Cow::Owned(home.to_path_buf());
    }
    match path.strip_prefix("~/") {
        Some(path) => Cow::Owned(home.join(path.trim_start_matches('/'))),
        None => Cow::Borrowed(Path::new(path)),
    }
}

fn transcript_lines(mut file: File, tail: Option<u64>) -> io::Result<String> {
    let (start, reader) = match tail {
        Some(bytes) => {
            let end = file.seek(SeekFrom::End(0))?;
            let start = end.saturating_sub(bytes);
            file.seek(SeekFrom::Start(start))?;
            (start, file.take(end - start))
        }
        None => (0, file.take(u64::MAX)),
    };
    let mut reader = BufReader::new(reader);
    let mut line = Vec::new();
    if start > 0 {
        reader.read_until(b'\n', &mut line)?;
        line.clear();
    }
    let mut text = String::new();
    while reader.read_until(b'\n', &mut line)? != 0 {
        if let Ok(decoded) = std::str::from_utf8(&line) {
            text.push_str(decoded);
        }
        line.clear();
    }
    Ok(text)
}

/// Use the shared read-only terminal resolver for the admitted session row.
#[cfg(unix)]
pub async fn terminal_live(pool: &Pool, row: &SessionRow) -> ObserverRead<bool> {
    let result = crate::terminal_tools::terminal_for_session(
        pool,
        &row.id.to_string(),
        Some(row.project_id),
        &row.session_type,
        row.terminal_context.as_ref(),
        true,
    )
    .await;
    match result {
        Ok(terminal) => ObserverRead::Available(terminal.is_some()),
        Err(error) => match error.downcast_ref::<TransactionError>() {
            Some(TransactionError::Server(error))
                if error.code().is_some_and(|code| code.code() == "57014") =>
            {
                ObserverRead::Deadline
            }
            _ => ObserverRead::Unavailable,
        },
    }
}

#[cfg(windows)]
pub async fn terminal_live(_pool: &Pool, _row: &SessionRow) -> ObserverRead<bool> {
    ObserverRead::Unavailable
}

pub async fn checkout_root(raw: &str) -> ObserverRead<String> {
    let raw = raw.to_owned();
    tokio::task::spawn_blocking(move || match normalize_task_checkout_root(&raw) {
        Some(root) => ObserverRead::Available(root),
        None if (raw == "~" || raw.starts_with("~/")) && std::env::home_dir().is_none() => {
            ObserverRead::Unavailable
        }
        None => ObserverRead::Missing,
    })
    .await
    .unwrap_or(ObserverRead::Unavailable)
}

pub fn context_config(active_values: &Map<String, Value>) -> Option<ContextConfig> {
    let int = |key| active_values.get(key).and_then(Value::as_i64);
    let ratio = |key| active_values.get(key).and_then(Value::as_f64);
    let config = ContextConfig {
        warn_tokens: int("context_handoff.warn_tokens"),
        block_tokens: int("context_handoff.block_tokens"),
        small_window_tokens: int("context_handoff.small_window_tokens"),
        small_window_warn_ratio: ratio("context_handoff.small_window_warn_ratio"),
        small_window_block_ratio: ratio("context_handoff.small_window_block_ratio"),
        extended_window_tokens: int("context_handoff.extended_window_tokens"),
        extended_warn_tokens: int("context_handoff.extended_warn_tokens"),
        extended_block_tokens: int("context_handoff.extended_block_tokens"),
        warn_every_tool_calls: int("context_handoff.warn_every_tool_calls"),
    };
    (config != ContextConfig::default()).then_some(config)
}

/// The transcript archive `epoch` configures, else `fallback`. Read per pass, so a published
/// change applies to the next read.
pub(crate) fn archive_dir(fallback: &Path, epoch: &ConfigEpoch) -> PathBuf {
    gobby_sessions::transcript_service::configured_archive_dir(Some(epoch))
        .unwrap_or_else(|| fallback.to_path_buf())
}

/// Host inputs supplied by the daemon when building its dormant rule pass.
#[derive(Clone)]
pub struct ObserverHost {
    pub user_home: PathBuf,
    /// The transcript archive while the published epoch configures none.
    pub archive_dir: PathBuf,
    pub transcript_permits: Arc<Semaphore>,
    pub config: watch::Receiver<ConfigEpoch>,
    /// Verified rollout prefixes shared by every hook's native failure scan. Its entry lock is
    /// taken only inside the blocking read, after the cache's map lock is released.
    pub native_failures: Arc<NativeFailureCache>,
}

/// Hub-backed observer reads and local transcript access for dormant hooks.
pub struct ComposedObserverReads {
    pool: Arc<Pool>,
    hub: HubObserverReads,
    local_machine: Uuid,
    host: ObserverHost,
    retirement_transcript: Option<SessionRow>,
}

impl ComposedObserverReads {
    pub fn new(pool: Arc<Pool>, local_machine: Uuid, host: ObserverHost) -> Self {
        Self {
            hub: HubObserverReads::new(Arc::clone(&pool)),
            pool,
            local_machine,
            host,
            retirement_transcript: None,
        }
    }

    fn transcript_reader<'a>(
        &'a self,
        roots: &'a [PathBuf],
        archive_dir: &'a Path,
    ) -> ObserverTranscripts<'a> {
        ObserverTranscripts {
            local_machine: self.local_machine,
            roots: TranscriptRoots {
                transcript_roots: roots,
                archive_dir,
            },
            user_home: &self.host.user_home,
            permits: &self.host.transcript_permits,
        }
    }

    pub(crate) async fn reconcile_native_bindings(
        &self,
        session_id: Uuid,
        event: &HookEvent,
    ) -> Option<bool> {
        let cache = Arc::clone(&self.host.native_failures);
        let path = event
            .data
            .get("transcript_path")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        // The scan runs inside read_primary's blocking task, on the admitted file, after the
        // stored transcript path has been matched exactly against `path`. An absent path never
        // reaches the scan, so the empty fallback is never a cache key.
        self.reconcile_native_bindings_with(session_id, event, move |mut file, candidates| {
            cache
                .try_failed_native_outer_calls(&path, &mut file, candidates)
                .ok_or_else(|| {
                    io::Error::other("native failure scan could not verify the transcript")
                })
        })
        .await
    }

    pub(crate) async fn reconcile_native_bindings_with(
        &self,
        session_id: Uuid,
        event: &HookEvent,
        scan: impl FnOnce(File, &BTreeSet<String>) -> io::Result<BTreeSet<String>> + Send + 'static,
    ) -> Option<bool> {
        let (row, mut variables) = self.native_binding_snapshot(session_id, event).await?;
        let after_tool = event.event_type == HookEventType::AfterTool;
        let Some(path) = event.data.get("transcript_path").and_then(Value::as_str) else {
            return Some(after_tool && native_completion_abandoned(&variables, event));
        };
        let candidates = native_failure_candidates(&variables, event);
        if candidates.is_empty() {
            return Some(after_tool && native_completion_abandoned(&variables, event));
        }
        let epoch = self.host.config.borrow().clone();
        let roots = TranscriptFolders::new(&self.host.user_home, Some(&epoch)).roots();
        let archive = archive_dir(&self.host.archive_dir, &epoch);
        let ObserverRead::Available(failures) = self
            .transcript_reader(&roots, &archive)
            .read_primary(&row, session_id, path, false, move |file| {
                scan(file, &candidates)
            })
            .await
        else {
            return None;
        };
        if !failures.is_empty() {
            let guarded = Self {
                retirement_transcript: Some(row),
                ..Self::new(
                    Arc::clone(&self.pool),
                    self.local_machine,
                    self.host.clone(),
                )
            };
            if retire_native_failures(&guarded, session_id, event, &failures).await
                != ObserverRead::Available(())
            {
                return None;
            }
        }
        if after_tool {
            // The scan can overlap a binding update. Check the current scoped state.
            (_, variables) = self.native_binding_snapshot(session_id, event).await?;
        }
        Some(after_tool && native_completion_abandoned(&variables, event))
    }

    async fn native_binding_snapshot(
        &self,
        session_id: Uuid,
        event: &HookEvent,
    ) -> Option<(SessionRow, Map<String, Value>)> {
        let project = Uuid::parse_str(event.project_id.as_deref()?).ok()?;
        if self.local_machine.is_nil() {
            return None;
        }
        self.pool
            .read_snapshot(async |tx| -> Result<_, SessionVariableError> {
                let row = session_rows(
                    tx,
                    SessionSelector::SessionIds(&[session_id]),
                    RowLock::None,
                )
                .await?
                .into_iter()
                .find(|row| {
                    row.project_id == project
                        && row.machine_id == self.local_machine
                        && row.source == event.source.as_str()
                });
                let Some(row) = row else {
                    return Ok(None);
                };
                let variables = full_layered_variables(tx, session_id).await?;
                Ok(Some((row, variables)))
            })
            .await
            .ok()
            .flatten()
    }
}

impl ObserverReads for ComposedObserverReads {
    fn session(&self, session_id: Uuid) -> BoxFut<'_, ObserverRead<ObserverSession>> {
        Box::pin(self.hub.session(session_id))
    }

    fn terminal_live(&self, session_id: Uuid) -> BoxFut<'_, ObserverRead<bool>> {
        Box::pin(async move {
            match self.hub.session_row(session_id).await {
                ObserverRead::Available(row) => terminal_live(&self.pool, &row).await,
                ObserverRead::Missing => ObserverRead::Missing,
                ObserverRead::Unavailable => ObserverRead::Unavailable,
                ObserverRead::Deadline => ObserverRead::Deadline,
            }
        })
    }

    fn transcript<'a>(
        &'a self,
        session_id: Uuid,
        path: &'a str,
        tail: Option<u64>,
    ) -> BoxFut<'a, ObserverRead<String>> {
        Box::pin(async move {
            let row = match self.hub.session_row(session_id).await {
                ObserverRead::Available(row) => row,
                ObserverRead::Missing => return ObserverRead::Missing,
                ObserverRead::Unavailable => return ObserverRead::Unavailable,
                ObserverRead::Deadline => return ObserverRead::Deadline,
            };
            let epoch = self.host.config.borrow().clone();
            let roots = TranscriptFolders::new(&self.host.user_home, Some(&epoch)).roots();
            let archive = archive_dir(&self.host.archive_dir, &epoch);
            self.transcript_reader(&roots, &archive)
                .read(&row, session_id, path, tail)
                .await
        })
    }

    fn context_config(&self) -> Option<ContextConfig> {
        context_config(&self.host.config.borrow().active_values)
    }

    fn tdd_skill(&self) -> Option<String> {
        tdd_skill_from_config(&self.host.config.borrow().active_values)
    }

    fn mutate_variables<'a>(
        &'a self,
        session_id: Uuid,
        keys: &'a [&'a str],
        mutator: VariableMutator<'a>,
    ) -> BoxFut<'a, ObserverRead<()>> {
        let Some(proof) = &self.retirement_transcript else {
            return Box::pin(self.hub.mutate_variables(session_id, keys, mutator));
        };
        Box::pin(async move {
            // Status writers also take the variable advisory lock before the session row.
            let lock = SessionVariableMutation { session_id };
            let result = self
                .pool
                .transaction(Some(&lock), async move |tx| {
                    let rows = session_rows(
                        tx,
                        SessionSelector::SessionIds(&[session_id]),
                        RowLock::ForUpdate,
                    )
                    .await?;
                    let same_transcript = rows.first().is_some_and(|current| {
                        current.id == proof.id
                            && current.machine_id == proof.machine_id
                            && current.project_id == proof.project_id
                            && current.source == proof.source
                            && current.external_id == proof.external_id
                            && current.transcript_path == proof.transcript_path
                    });
                    if !same_transcript {
                        return Ok(ObserverRead::Unavailable);
                    }
                    mutate_in(tx, session_id, keys, false, |variables| {
                        ((), mutator(variables))
                    })
                    .await?;
                    Ok(ObserverRead::Available(()))
                })
                .await;
            match result {
                Ok(outcome) => outcome,
                Err(SessionVariableError::Transaction(TransactionError::Server(error)))
                    if error.code().is_some_and(|code| code.code() == "57014") =>
                {
                    ObserverRead::Deadline
                }
                Err(_) => ObserverRead::Unavailable,
            }
        })
    }

    fn variable_subset<'a>(
        &'a self,
        session_id: Uuid,
        keys: &'a [&'a str],
    ) -> BoxFut<'a, ObserverRead<Map<String, Value>>> {
        Box::pin(self.hub.variable_subset(session_id, keys))
    }

    fn task<'a>(&'a self, task_id: &'a str) -> BoxFut<'a, ObserverRead<TaskRow>> {
        Box::pin(self.hub.task(task_id))
    }

    fn task_by_ref<'a>(
        &'a self,
        project_id: Option<&'a str>,
        task_ref: &'a str,
    ) -> BoxFut<'a, ObserverRead<TaskRow>> {
        Box::pin(self.hub.task_by_ref(project_id, task_ref))
    }

    fn checkout_root<'a>(&'a self, raw: &'a str) -> BoxFut<'a, ObserverRead<String>> {
        Box::pin(checkout_root(raw))
    }

    fn claimed_tasks_of(&self, session_id: Uuid) -> BoxFut<'_, ObserverRead<Vec<TaskRow>>> {
        Box::pin(self.hub.claimed_tasks_of(session_id))
    }

    fn session_task_links(&self, session_id: Uuid) -> BoxFut<'_, ObserverRead<Vec<TaskLink>>> {
        Box::pin(self.hub.session_task_links(session_id))
    }

    fn is_ancestor(&self, ancestor: Uuid, descendant: Uuid) -> BoxFut<'_, ObserverRead<bool>> {
        Box::pin(self.hub.is_ancestor(ancestor, descendant))
    }

    fn claim_task<'a>(
        &'a self,
        task_id: &'a str,
        session_id: Uuid,
        expected_owner: Uuid,
    ) -> BoxFut<'a, ObserverRead<ClaimRepair>> {
        Box::pin(self.hub.claim_task(task_id, session_id, expected_owner))
    }

    fn link_task<'a>(
        &'a self,
        session_id: Uuid,
        task_id: &'a str,
        action: &'a str,
    ) -> BoxFut<'a, ObserverRead<()>> {
        Box::pin(self.hub.link_task(session_id, task_id, action))
    }
}

#[cfg(test)]
mod archive_dir_tests {
    use super::*;

    /// A configured archive applies to the next read; unset, the fallback stands.
    #[test]
    fn the_archive_follows_the_published_epoch() {
        let fallback = Path::new("/fallback/session_transcripts");
        assert_eq!(archive_dir(fallback, &ConfigEpoch::unpublished()), fallback);
        let mut values = Map::new();
        values.insert(
            "session_lifecycle.transcript_archive_dir".to_owned(),
            Value::from("/configured/archive"),
        );
        let published = ConfigEpoch {
            revision: 1,
            active_values: Arc::new(values),
        };
        assert_eq!(
            archive_dir(fallback, &published),
            Path::new("/configured/archive")
        );
    }
}
