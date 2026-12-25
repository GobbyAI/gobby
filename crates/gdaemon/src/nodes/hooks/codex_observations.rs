//! Codex observations for an admitted hook session.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use gobby_core::admission::py_strip;
use gobby_core::deployment::resolve_links;
use gobby_core::files_home::RelPath;
use gobby_core::hook_ledger::EpochScope;
use gobby_ingress::adapters::codex::{CodexObservations, CommandExecutionResult, PendingShell};
use gobby_sessions::execution_chain::{
    pending_execution::PendingExecution, rollout_prefix::ROLLOUT_READER_MAX_ENTRIES,
};
use gobby_sessions::model::SessionRow;
use gobby_sessions::transcripts::{
    codex_items::normalize_command_execution, parser::observed_reasoning_effort,
    raw_read::TranscriptRoots,
};
use serde::Deserialize;
use serde_json::{Map, Value};
use uuid::Uuid;

pub(crate) mod held_read;
use held_read::{HeldRead, ReadWindow, read_appended, read_snapshot};
pub mod shell_proof;
pub use shell_proof::ShellProofCache;

/// Names why a cell blocks the proof without echoing its command text (Python
/// `hooks_adapter._UNREADABLE_CELL`).
const UNREADABLE_CELL: &str = "unattributed pending call blocks every proof: a pending \
     functions.exec cell's exec_command is not statically readable (computed, repeated in a \
     loop or callback, or built by a template substitution)";

/// Read budgets from the active Gobby configuration.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CodexObservationLimits {
    tail_bytes: u64,
    /// Rollouts whose verified prefix stays cached (Python `ROLLOUT_READER_MAX_ENTRIES`).
    rollout_reader_max_entries: u64,
    /// Re-reads of a rollout whose pending record may still be mid-write (hooks_adapter.py:79-80).
    pending_record_retries: u64,
    pending_record_retry_interval_ms: u64,
}

impl Default for CodexObservationLimits {
    fn default() -> Self {
        Self {
            tail_bytes: 1024 * 1024,
            rollout_reader_max_entries: ROLLOUT_READER_MAX_ENTRIES as u64,
            pending_record_retries: 2,
            pending_record_retry_interval_ms: 200,
        }
    }
}

impl CodexObservationLimits {
    pub fn from_values(values: &Map<String, Value>) -> Self {
        let defaults = Self::default();
        let positive = |key| {
            values
                .get(key)
                .and_then(Value::as_u64)
                .filter(|value| *value > 0)
        };
        let capped = |key, cap: u64| {
            values
                .get(key)
                .and_then(Value::as_u64)
                .filter(|value| *value <= cap)
        };
        Self {
            tail_bytes: positive("codex_hook_observations.tail_bytes")
                .unwrap_or(defaults.tail_bytes),
            rollout_reader_max_entries: positive(
                "codex_hook_observations.rollout_reader_max_entries",
            )
            .unwrap_or(defaults.rollout_reader_max_entries),
            pending_record_retries: capped("codex_hook_observations.pending_record_retries", 5)
                .unwrap_or(defaults.pending_record_retries),
            pending_record_retry_interval_ms: capped(
                "codex_hook_observations.pending_record_retry_interval_ms",
                1000,
            )
            .unwrap_or(defaults.pending_record_retry_interval_ms),
        }
    }
}

/// Per-delivery observations. Construction performs no filesystem I/O.
pub struct SessionCodexObservations {
    session: Option<LocalSession>,
    limits: CodexObservationLimits,
    proofs: Arc<ShellProofCache>,
}

struct LocalSession {
    transcript_path: PathBuf,
    transcript_roots: Vec<PathBuf>,
}

impl SessionCodexObservations {
    /// Bind the already checked row and caller-owned local transcript roots.
    /// Call the observation methods from a blocking context.
    pub fn from_session(
        scope: EpochScope,
        local_machine_id: Uuid,
        row: Option<&SessionRow>,
        roots: &TranscriptRoots<'_>,
    ) -> Self {
        Self {
            session: row
                .filter(|row| {
                    scope == EpochScope::Local
                        && !local_machine_id.is_nil()
                        && row.machine_id == local_machine_id
                        && row.source == "codex"
                })
                .and_then(|row| row.transcript_path.as_deref())
                .map(Path::new)
                .filter(|path| path.is_absolute())
                .map(|path| LocalSession {
                    transcript_path: path.to_path_buf(),
                    transcript_roots: roots.transcript_roots.to_vec(),
                }),
            limits: CodexObservationLimits::default(),
            proofs: Arc::default(),
        }
    }

    pub fn with_limits(mut self, limits: CodexObservationLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Share `proofs`, the process's verified rollout prefixes, with this delivery.
    pub fn with_shell_proofs(mut self, proofs: Arc<ShellProofCache>) -> Self {
        self.proofs = proofs;
        self
    }

    fn tail(&self) -> Option<Vec<u8>> {
        let (mut bytes, offset) = self
            .session
            .as_ref()?
            .read_rollout(ReadWindow::Tail(self.limits.tail_bytes))
            .ok()?;
        let end = bytes.iter().rposition(|byte| *byte == b'\n')? + 1;
        bytes.truncate(end);
        if offset > 0 {
            let first_break = bytes.iter().position(|byte| *byte == b'\n')? + 1;
            bytes.drain(..first_break);
        }
        Some(bytes)
    }
}

impl LocalSession {
    fn read_rollout(&self, window: ReadWindow) -> Result<(Vec<u8>, u64), HeldRead> {
        let (root, relative) = self.held()?;
        read_snapshot(root, relative, window, false)
    }

    /// The trusted root that holds the rollout, and the rollout's path below it.
    fn held(&self) -> Result<(&Path, RelPath), HeldRead> {
        let held = self.transcript_roots.iter().find_map(|root| {
            if !root.is_absolute() {
                return None;
            }
            let suffix = self.transcript_path.strip_prefix(root).ok()?;
            let parts: Vec<_> = suffix
                .components()
                .map(|part| match part {
                    Component::Normal(name) => name.to_str(),
                    _ => None,
                })
                .collect::<Option<_>>()?;
            let relative = RelPath::new(&parts.join("/")).ok()?;
            Some((root.as_path(), relative))
        });
        held.ok_or(HeldRead::Refused)
    }
}

impl CodexObservations for SessionCodexObservations {
    fn observed_reasoning_effort(&self, _data: &Map<String, Value>) -> Option<String> {
        self.tail()?.rsplit(|byte| *byte == b'\n').find_map(|line| {
            let record: Map<String, Value> = serde_json::from_slice(line).ok()?;
            observed_reasoning_effort(&record)
        })
    }

    fn pending_shell_call(
        &self,
        _data: &Map<String, Value>,
        command: &str,
    ) -> Option<PendingShell> {
        let session = self.session.as_ref()?;
        let bound = usize::try_from(self.limits.rollout_reader_max_entries).unwrap_or(usize::MAX);
        let lookup = || {
            self.proofs.lookup(
                bound,
                &session.transcript_path,
                |prefix| {
                    let (root, relative) = session.held()?;
                    read_appended(root, relative, prefix)
                },
                command,
            )
        };
        // Python re-reads only a rollout that changed during the lookup, an incomplete record
        // and no matching pending call (hooks_adapter.py:187, :191, :268; loop :322-327). Every
        // other refusal answers at once; once the budget is spent the last answer stands.
        let mut retries = self.limits.pending_record_retries;
        loop {
            let answer = lookup();
            if !answer.retryable || retries == 0 {
                return Some(answer.shell);
            }
            retries -= 1;
            std::thread::sleep(Duration::from_millis(
                self.limits.pending_record_retry_interval_ms,
            ));
        }
    }

    fn command_execution_result(
        &self,
        data: &Map<String, Value>,
    ) -> Option<CommandExecutionResult> {
        let tool_use_id = data
            .get("tool_use_id")?
            .as_str()
            .filter(|id| !id.is_empty())?;
        self.tail()?.rsplit(|byte| *byte == b'\n').find_map(|line| {
            let record: Value = serde_json::from_slice(line).ok()?;
            if record.get("type")?.as_str()? != "event_msg" {
                return None;
            }
            let payload = record.get("payload")?;
            let item = payload.get("item")?;
            if payload.get("type")?.as_str()? != "item_completed"
                || item.get("id")?.as_str()? != tool_use_id
            {
                return None;
            }
            let outcome = normalize_command_execution(item)?;
            Some(CommandExecutionResult {
                command: outcome.command,
                cwd: outcome.cwd,
                exit_code: outcome.exit_code?,
                success: outcome.success?,
                output: outcome.output,
            })
        })
    }
}

#[derive(Deserialize)]
struct PendingSnapshot {
    calls: HashMap<String, PendingExecution>,
    cells: HashMap<String, PendingExecution>,
    sessions: HashMap<String, PendingExecution>,
    ambiguous_cells: Vec<String>,
    sticky_unattributed: Vec<String>,
    pending_complete: bool,
}

struct CallInput {
    name: String,
    arguments: Value,
    cwd: Option<String>,
}

fn resolve_workdir(cwd: Option<&str>, workdir: Option<&str>) -> Option<String> {
    let base = cwd.filter(|cwd| !py_strip(cwd).is_empty()).map(Path::new);
    let base = match base.filter(|path| path.is_absolute()) {
        Some(path) => Some(resolve_links(path).ok()?),
        None => None,
    };
    let path = match workdir
        .filter(|workdir| !py_strip(workdir).is_empty())
        .map(Path::new)
    {
        Some(path) if path.is_absolute() => resolve_links(path).ok()?,
        Some(path) => resolve_links(&base?.join(path)).ok()?,
        None => base?,
    };
    path.into_os_string().into_string().ok()
}

#[cfg(test)]
#[path = "codex_observations/tests.rs"]
mod tests;
