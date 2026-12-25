//! Codex observations for an admitted hook session.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use gobby_core::admission::py_strip;
use gobby_core::deployment::resolve_links;
use gobby_core::files_home::RelPath;
use gobby_core::hook_ledger::EpochScope;
use gobby_ingress::adapters::codex::{CodexObservations, CommandExecutionResult, PendingShell};
use gobby_sessions::execution_chain::{
    DIRECT_EXEC_NAMES, FUNCTIONS_EXEC_NAMES, functions_exec_shell_input,
    literal_shell_calls::{literal_exec_calls, literal_shell_calls},
    native_exec_failures::is_simple_native_exec_cell,
    pending_execution::PendingExecution,
};
use gobby_sessions::model::SessionRow;
use gobby_sessions::transcripts::{
    codex_items::normalize_command_execution,
    parser::{CliFormat, TranscriptParser, observed_reasoning_effort},
    protocol::TranscriptRecord,
    raw_read::{TranscriptRoots, read_transcript},
};
use serde::Deserialize;
use serde_json::{Map, Value};
use uuid::Uuid;

pub(crate) mod held_read;
use held_read::{HeldRead, ReadWindow, read_snapshot};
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
    pending_bytes: u64,
    tail_bytes: u64,
    /// Re-reads of a rollout whose pending record may still be mid-write (hooks_adapter.py:79-80).
    pending_record_retries: u64,
    pending_record_retry_interval_ms: u64,
}

impl Default for CodexObservationLimits {
    fn default() -> Self {
        Self {
            pending_bytes: 16 * 1024 * 1024,
            tail_bytes: 1024 * 1024,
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
            pending_bytes: positive("codex_hook_observations.pending_bytes")
                .unwrap_or(defaults.pending_bytes),
            tail_bytes: positive("codex_hook_observations.tail_bytes")
                .unwrap_or(defaults.tail_bytes),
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
        }
    }

    pub fn with_limits(mut self, limits: CodexObservationLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Share `proofs`, the process's verified rollout prefixes, with this delivery.
    pub fn with_shell_proofs(self, _proofs: std::sync::Arc<ShellProofCache>) -> Self {
        self
    }

    fn complete_records(&self) -> Snapshot {
        let Some(session) = &self.session else {
            return Snapshot::Refused;
        };
        match session.read_rollout(ReadWindow::Complete(self.limits.pending_bytes)) {
            Ok((bytes, _)) => match read_transcript(bytes.as_slice()) {
                Ok(transcript) if transcript.has_partial_tail => Snapshot::Changing,
                Ok(transcript) => Snapshot::Records(transcript.lines),
                Err(_) => Snapshot::Refused,
            },
            Err(HeldRead::Changing) => Snapshot::Changing,
            Err(HeldRead::Refused) => Snapshot::Refused,
        }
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

/// One complete read of the rollout: its records, a snapshot still being written (it changed
/// during the read, or its last record is incomplete), or a refusal that a re-read cannot
/// change (hooks_adapter.py:187, :191).
enum Snapshot {
    Records(Vec<String>),
    Changing,
    Refused,
}

impl LocalSession {
    fn read_rollout(&self, window: ReadWindow) -> Result<(Vec<u8>, u64), HeldRead> {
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
            Some((root, relative))
        });
        let (root, relative) = held.ok_or(HeldRead::Refused)?;
        read_snapshot(root, relative, window, false)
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
        self.session.as_ref()?;
        let refused = || PendingShell::Refused {
            reason: "rollout has no unique, proven pending workdir".into(),
        };
        // Python re-reads only a rollout that changed during the lookup, an incomplete record
        // and no matching pending call (hooks_adapter.py:187, :191, :268; loop :322-327). Every
        // other refusal answers at once; once the budget is spent the last answer stands.
        let mut retries = self.limits.pending_record_retries;
        loop {
            let unproven = match self.complete_records() {
                Snapshot::Records(lines) => match pending_shell(&lines, command) {
                    Some(Lookup::Settled(shell)) => return Some(shell),
                    None => return Some(refused()),
                    Some(Lookup::Unmatched) => Some(refused()),
                },
                Snapshot::Changing => None,
                Snapshot::Refused => return None,
            };
            if retries == 0 {
                return unproven;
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

/// One complete snapshot's answer. `None` from `pending_shell` refuses without a retry.
enum Lookup {
    Settled(PendingShell),
    /// No pending call runs the command yet; its record may still be unflushed.
    Unmatched,
}

fn pending_shell(lines: &[String], command: &str) -> Option<Lookup> {
    let mut parser = TranscriptParser::new(CliFormat::Codex, None, None, || {
        chrono::DateTime::UNIX_EPOCH
    });
    let mut inputs = HashMap::new();
    for (index, line) in lines.iter().enumerate() {
        let record: Map<String, Value> = serde_json::from_str(line).ok()?;
        let events = parser.parse_events(line, index);
        if record.get("type").and_then(Value::as_str) == Some("response_item")
            && let Some(payload) = record.get("payload").and_then(Value::as_object)
            && matches!(
                payload.get("type").and_then(Value::as_str),
                Some("function_call" | "custom_tool_call")
            )
            && let Some(id) = payload.get("call_id").and_then(Value::as_str)
            && let Some(name) = payload.get("name").and_then(Value::as_str)
            && (DIRECT_EXEC_NAMES.contains(&name) || FUNCTIONS_EXEC_NAMES.contains(&name))
        {
            let cwd = events
                .into_iter()
                .flat_map(|event| event.records)
                .find_map(|record| {
                    let TranscriptRecord::Message(mut message) = record else {
                        return None;
                    };
                    (message.tool_use_id.as_deref() == Some(id)).then_some(())?;
                    message
                        .tool_input
                        .as_mut()?
                        .remove("cwd")?
                        .as_str()
                        .map(str::to_owned)
                });
            let arguments = payload
                .get("input")
                .filter(|value| !value.is_null())
                .or_else(|| payload.get("arguments"))
                .cloned()
                .unwrap_or(Value::Null);
            inputs.insert(
                id.to_owned(),
                CallInput {
                    name: name.to_owned(),
                    arguments,
                    cwd,
                },
            );
        }
    }
    let chain: PendingSnapshot =
        serde_json::from_value(parser.snapshot_state()["execution_chain"].clone()).ok()?;
    if !chain.pending_complete || !chain.ambiguous_cells.is_empty() {
        return None;
    }

    let mut pending = HashMap::new();
    for entry in chain.calls.values().chain(chain.cells.values()) {
        if chain.sticky_unattributed.contains(&entry.outer_call_id) {
            return None;
        }
        if entry.session_id.is_none() {
            pending.insert(entry.outer_call_id.as_str(), entry);
        }
    }
    // An open session whose launch command is unreadable can still take typed input and run
    // it, so it blocks every proof as a pending call does. One a cell launched names the cell.
    let unreadable_sessions: Vec<_> = chain
        .sessions
        .values()
        .filter(|entry| entry.literal_command.is_none())
        .collect();
    let unreadable_cell = pending
        .values()
        .chain(&unreadable_sessions)
        .filter(|entry| entry.literal_command.is_none())
        .any(|entry| {
            inputs.get(&entry.outer_call_id).is_some_and(|input| {
                FUNCTIONS_EXEC_NAMES.contains(&input.name.as_str())
                    && !input
                        .arguments
                        .as_str()
                        .and_then(literal_exec_calls)
                        .is_some_and(|calls| calls.len() > 1)
            })
        });
    if unreadable_cell {
        return Some(Lookup::Settled(PendingShell::Refused {
            reason: UNREADABLE_CELL.into(),
        }));
    }
    if !unreadable_sessions.is_empty() {
        return None;
    }
    let mut matching = None;
    for (id, entry) in pending {
        let input = inputs.get(id)?;
        for (candidate, workdir) in pending_invocations(entry, input)? {
            if candidate != command {
                continue;
            }
            if matching.is_some() {
                return None;
            }
            let workdir = resolve_workdir(input.cwd.as_deref(), workdir.as_deref())?;
            let outer_call_id = (chain.calls.contains_key(id)
                && FUNCTIONS_EXEC_NAMES.contains(&input.name.as_str())
                && is_simple_native_exec_cell(&input.arguments))
            .then(|| id.to_owned());
            matching = Some(PendingShell::Proven {
                workdir,
                outer_call_id,
            });
        }
    }
    Some(matching.map_or(Lookup::Unmatched, Lookup::Settled))
}

fn pending_invocations(
    entry: &PendingExecution,
    input: &CallInput,
) -> Option<Vec<(String, Option<String>)>> {
    if DIRECT_EXEC_NAMES.contains(&input.name.as_str()) {
        return Some(vec![(
            entry.literal_command.clone()?,
            entry.workdir.clone(),
        )]);
    }
    let raw = &input.arguments;
    if raw
        .as_str()
        .and_then(literal_exec_calls)
        .is_some_and(|calls| calls.len() > 1)
    {
        return literal_shell_calls(raw)?
            .iter()
            .map(|call| {
                Some((
                    call.get("cmd")?.as_str()?.to_owned(),
                    call.get("workdir")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                ))
            })
            .collect();
    }
    functions_exec_shell_input(raw)?;
    Some(vec![(
        entry.literal_command.clone()?,
        entry.workdir.clone(),
    )])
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
