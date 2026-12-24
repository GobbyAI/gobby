//! Codex observations for an admitted hook session.

use std::collections::HashMap;
use std::fs::Metadata;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use gobby_core::admission::py_strip;
use gobby_core::deployment::resolve_links;
use gobby_core::files_home::{FilesHomeError, ReadOnlyFilesHome, RelPath, Untrusted};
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

    fn complete_records(&self) -> Option<Vec<String>> {
        let (bytes, _) = self
            .session
            .as_ref()?
            .read_rollout(ReadWindow::Complete(self.limits.pending_bytes))?;
        let transcript = read_transcript(bytes.as_slice()).ok()?;
        (!transcript.has_partial_tail).then_some(transcript.lines)
    }

    fn tail(&self) -> Option<Vec<u8>> {
        let (mut bytes, offset) = self
            .session
            .as_ref()?
            .read_rollout(ReadWindow::Tail(self.limits.tail_bytes))?;
        let end = bytes.iter().rposition(|byte| *byte == b'\n')? + 1;
        bytes.truncate(end);
        if offset > 0 {
            let first_break = bytes.iter().position(|byte| *byte == b'\n')? + 1;
            bytes.drain(..first_break);
        }
        Some(bytes)
    }
}

pub(crate) enum ReadWindow {
    Complete(u64),
    Tail(u64),
}

impl LocalSession {
    fn read_rollout(&self, window: ReadWindow) -> Option<(Vec<u8>, u64)> {
        let (root, relative) = self.transcript_roots.iter().find_map(|root| {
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
        })?;
        read_held(root, relative, window, false)
    }
}

/// The `window` of the file at `relative` below the held `root`, and its start offset in the
/// file. No part may be a link; the file must be regular with one link and must not change
/// during the read. A `readable` root may be open to group and other reads and is held in
/// place; a private one may climb to its private parent.
pub(crate) fn read_held(
    root: &Path,
    relative: RelPath,
    window: ReadWindow,
    readable: bool,
) -> Option<(Vec<u8>, u64)> {
    let (home, relative) = if readable {
        (ReadOnlyFilesHome::hold_readable(root).ok()?, relative)
    } else {
        hold_rollout_root(root, relative)?
    };
    let file = home.open_read(&relative).ok()?;
    let before = file.get().metadata().ok()?;
    let length = file.len();
    if before.len() != length {
        return None;
    }
    let offset = match window {
        ReadWindow::Complete(limit) if length <= limit => 0,
        ReadWindow::Complete(_) => return None,
        ReadWindow::Tail(limit) => length.saturating_sub(limit),
    };
    let mut bytes = Vec::new();
    home.read_range(&file, offset..length, &mut bytes).ok()?;
    let after = home.open_read(&relative).ok()?;
    if file.identity() != after.identity() || !same_snapshot(&before, &after.get().metadata().ok()?)
    {
        return None;
    }
    Some((bytes, offset))
}

fn hold_rollout_root(root: &Path, relative: RelPath) -> Option<(ReadOnlyFilesHome, RelPath)> {
    match ReadOnlyFilesHome::hold(root) {
        Ok(home) => Some((home, relative)),
        // Codex can make its sessions directory readable inside a private home.
        // Keep that directory as the first component of every admitted read.
        Err(FilesHomeError::Untrusted(Untrusted::RootMode)) => {
            let name = root.file_name()?.to_str()?;
            let relative = RelPath::new(&format!("{name}/{}", relative.as_str())).ok()?;
            Some((ReadOnlyFilesHome::hold(root.parent()?).ok()?, relative))
        }
        Err(_) => None,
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
        // hooks_adapter.py:322-327: only an unreadable or changing rollout, an incomplete
        // record, and no matching pending call re-read; the last answer stands once spent.
        let mut retries = self.limits.pending_record_retries;
        loop {
            let unproven = match self
                .complete_records()
                .map(|lines| pending_shell(&lines, command))
            {
                Some(Some(Lookup::Settled(shell))) => return Some(shell),
                Some(None) => return Some(refused()),
                Some(Some(Lookup::Unmatched)) => Some(refused()),
                None => None,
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

fn same_snapshot(before: &Metadata, after: &Metadata) -> bool {
    if before.len() != after.len()
        || before
            .modified()
            .ok()
            .zip(after.modified().ok())
            .is_none_or(|(left, right)| left != right)
    {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (
            before.dev(),
            before.ino(),
            before.ctime(),
            before.ctime_nsec(),
        ) == (after.dev(), after.ino(), after.ctime(), after.ctime_nsec())
    }
    #[cfg(not(unix))]
    {
        before
            .created()
            .ok()
            .zip(after.created().ok())
            .is_some_and(|(left, right)| left == right)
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
mod tests {
    use super::*;
    use chrono::DateTime;
    use std::io::Write;
    use std::path::Path;

    const MACHINE: Uuid = Uuid::from_u128(1);

    #[path = "retry_tests.rs"]
    mod retry_tests;

    fn private_directory() -> std::io::Result<tempfile::TempDir> {
        let directory = tempfile::tempdir()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700))?;
        }
        Ok(directory)
    }

    fn session(transcript_path: &Path) -> SessionRow {
        SessionRow {
            id: Uuid::from_u128(2),
            external_id: "fixture-session".into(),
            machine_id: MACHINE,
            source: "codex".into(),
            project_id: Uuid::from_u128(3),
            status: None,
            transcript_path: Some(transcript_path.to_string_lossy().into_owned()),
            summary_path: None,
            summary_markdown: None,
            handoff_markdown: None,
            summary_source_context_hash: None,
            summary_generation_mode: None,
            summary_generated_at: None,
            git_branch: None,
            parent_session_id: None,
            transcript_processed: None,
            transcript_processing_failure_count: 0,
            transcript_processing_last_error_code: None,
            transcript_processing_last_error: None,
            transcript_processing_last_failed_at: None,
            reasoning_effort: None,
            agent_depth: None,
            spawned_by_agent_id: None,
            workflow_name: None,
            agent_run_id: None,
            context_injected: None,
            original_prompt: None,
            usage_input_tokens: None,
            usage_output_tokens: None,
            usage_cache_creation_tokens: None,
            usage_cache_read_tokens: None,
            context_window: None,
            context_used_tokens: None,
            context_usage_ratio: None,
            context_usage_source: None,
            context_usage_confidence: None,
            context_usage_updated_at: None,
            last_prompt_input_tokens: None,
            last_prompt_uncached_input_tokens: None,
            last_prompt_cache_read_tokens: None,
            last_prompt_cache_creation_tokens: None,
            last_completion_output_tokens: None,
            terminal_context: None,
            seq_num: None,
            model: None,
            is_local: true,
            had_edits: None,
            chat_mode: None,
            message_count: None,
            turn_count: None,
            tool_call_count: None,
            last_assistant_content: None,
            approved_tools_json: None,
            session_type: "terminal".into(),
            sandbox_enabled: None,
            sandbox_policy_hash: None,
            created_at: DateTime::UNIX_EPOCH,
            updated_at: DateTime::UNIX_EPOCH,
            last_activity: DateTime::UNIX_EPOCH,
            workspace_path: None,
            workspace_generation: 0,
            startup_claim_generation: 0,
            startup_claim_owner: None,
            startup_claim_state: String::new(),
            status_line: None,
            project_name: None,
        }
    }

    #[test]
    fn reads_reasoning_effort_from_admitted_rollout() -> std::io::Result<()> {
        let directory = private_directory()?;
        let path = directory.path().join("session.jsonl");
        std::fs::write(
            &path,
            "{\"type\":\"turn_context\",\"payload\":{\"effort\":\"high\"}}\n",
        )?;
        let roots = TranscriptRoots {
            transcript_roots: &[directory.path().to_path_buf()],
            archive_dir: directory.path(),
        };
        let row = session(&path);
        let observations =
            SessionCodexObservations::from_session(EpochScope::Local, MACHINE, Some(&row), &roots);
        assert_eq!(
            observations
                .observed_reasoning_effort(&Map::new())
                .as_deref(),
            Some("high")
        );
        Ok(())
    }

    #[test]
    fn reads_matching_completed_command_from_admitted_rollout() -> std::io::Result<()> {
        let directory = private_directory()?;
        let path = directory.path().join("session.jsonl");
        let completed = serde_json::json!({
            "type": "event_msg",
            "payload": {
                "type": "item_completed",
                "item": {
                    "id": "command-1",
                    "type": "CommandExecution",
                    "command": ["printf", "hello"],
                    "cwd": "file:///tmp/fixture",
                    "exit_code": 0,
                    "aggregated_output": "hello"
                }
            }
        });
        std::fs::write(&path, format!("{completed}\n"))?;
        let roots = TranscriptRoots {
            transcript_roots: &[directory.path().to_path_buf()],
            archive_dir: directory.path(),
        };
        let row = session(&path);
        let observations =
            SessionCodexObservations::from_session(EpochScope::Local, MACHINE, Some(&row), &roots);
        let data = Map::from_iter([("tool_use_id".into(), Value::from("command-1"))]);
        assert_eq!(
            observations.command_execution_result(&data),
            Some(CommandExecutionResult {
                command: "printf hello".into(),
                cwd: Some("/tmp/fixture".into()),
                exit_code: 0,
                success: true,
                output: "hello".into(),
            })
        );
        Ok(())
    }

    #[test]
    fn reads_workdir_for_matching_pending_call() -> std::io::Result<()> {
        let directory = private_directory()?;
        let path = directory.path().join("session.jsonl");
        let workdir = directory.path().canonicalize()?;
        let call = serde_json::json!({
            "type": "response_item",
            "payload": {
                "type": "function_call",
                "name": "exec_command",
                "call_id": "pending-1",
                "arguments": serde_json::json!({"cmd": "printf hello", "workdir": workdir}).to_string()
            }
        });
        std::fs::write(&path, format!("{call}\n"))?;
        let roots = TranscriptRoots {
            transcript_roots: &[directory.path().to_path_buf()],
            archive_dir: directory.path(),
        };
        let row = session(&path);
        let observations =
            SessionCodexObservations::from_session(EpochScope::Local, MACHINE, Some(&row), &roots);
        assert_eq!(
            observations.pending_shell_call(&Map::new(), "printf hello"),
            Some(PendingShell::Proven {
                workdir: workdir.to_string_lossy().into_owned(),
                outer_call_id: None,
            })
        );
        Ok(())
    }

    #[test]
    fn unreadable_pending_cell_names_why_it_blocks_the_proof() -> std::io::Result<()> {
        let directory = private_directory()?;
        let path = directory.path().join("session.jsonl");
        let call = serde_json::json!({
            "type": "response_item",
            "payload": {
                "type": "custom_tool_call",
                "name": "exec",
                "call_id": "computed-1",
                "input": "const c = \"pwd\"; text(await tools.exec_command({cmd:c,workdir:\"/repo\"}));"
            }
        });
        std::fs::write(&path, format!("{call}\n"))?;
        let roots = TranscriptRoots {
            transcript_roots: &[directory.path().to_path_buf()],
            archive_dir: directory.path(),
        };
        let row = session(&path);
        let observations =
            SessionCodexObservations::from_session(EpochScope::Local, MACHINE, Some(&row), &roots);
        assert_eq!(
            observations.pending_shell_call(&Map::new(), "printf hello"),
            Some(PendingShell::Refused {
                reason: "unattributed pending call blocks every proof: a pending functions.exec \
                         cell's exec_command is not statically readable (computed, repeated in a \
                         loop or callback, or built by a template substitution)"
                    .into(),
            })
        );
        Ok(())
    }

    #[test]
    fn running_session_from_unreadable_cell_names_why_it_blocks_the_proof() -> std::io::Result<()> {
        let directory = private_directory()?;
        let path = directory.path().join("session.jsonl");
        let records = [
            serde_json::json!({"type": "response_item", "payload": {
                "type": "custom_tool_call", "name": "exec", "call_id": "launch",
                "input": "const run = tools[\"exec_\" + \"command\"]; const r = await run({cmd:\"pytest\",workdir:\"/repo\",tty:true,yield_time_ms:1000}); text(r);"
            }}),
            serde_json::json!({"type": "response_item", "payload": {
                "type": "custom_tool_call_output", "call_id": "launch",
                "output": "Script running with cell ID cell-0\nWall time 31.2 seconds\nOutput:\n"
            }}),
            serde_json::json!({"type": "response_item", "payload": {
                "type": "function_call", "name": "wait", "call_id": "wait-0",
                "arguments": "{\"cell_id\": \"cell-0\", \"yield_time_ms\": 30000}"
            }}),
            serde_json::json!({"type": "response_item", "payload": {
                "type": "function_call_output", "call_id": "wait-0",
                "output": [{"type": "input_text", "text": "{\"session_id\": 801, \"output\": \"still running\"}"}]
            }}),
        ];
        let text: String = records.iter().map(|record| format!("{record}\n")).collect();
        std::fs::write(&path, text)?;
        let roots = TranscriptRoots {
            transcript_roots: &[directory.path().to_path_buf()],
            archive_dir: directory.path(),
        };
        let row = session(&path);
        let observations =
            SessionCodexObservations::from_session(EpochScope::Local, MACHINE, Some(&row), &roots);
        assert_eq!(
            observations.pending_shell_call(&Map::new(), "printf hello"),
            Some(PendingShell::Refused {
                reason: UNREADABLE_CELL.into(),
            })
        );
        Ok(())
    }

    #[test]
    fn missing_session_or_rollout_declines_observations() -> std::io::Result<()> {
        let directory = private_directory()?;
        let row = session(&directory.path().join("unavailable.jsonl"));
        let roots = TranscriptRoots {
            transcript_roots: &[directory.path().to_path_buf()],
            archive_dir: directory.path(),
        };
        for row in [None, Some(&row)] {
            let observations =
                SessionCodexObservations::from_session(EpochScope::Local, MACHINE, row, &roots);
            let data = Map::from_iter([("tool_use_id".into(), Value::from("command-1"))]);
            assert_eq!(observations.observed_reasoning_effort(&data), None);
            assert_eq!(observations.command_execution_result(&data), None);
            assert_eq!(observations.pending_shell_call(&data, "printf hello"), None);
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_checkout_path_refuses_pending_workdir() -> std::io::Result<()> {
        let directory = private_directory()?;
        let path = directory.path().join("session.jsonl");
        let workdir = directory.path().join("checkout");
        std::os::unix::fs::symlink("checkout", &workdir)?;
        let call = serde_json::json!({
            "type": "response_item",
            "payload": {
                "type": "function_call",
                "name": "exec_command",
                "call_id": "pending-1",
                "arguments": serde_json::json!({"cmd": "printf hello", "workdir": workdir}).to_string()
            }
        });
        std::fs::write(&path, format!("{call}\n"))?;
        let roots = TranscriptRoots {
            transcript_roots: &[directory.path().to_path_buf()],
            archive_dir: directory.path(),
        };
        let row = session(&path);
        let observations =
            SessionCodexObservations::from_session(EpochScope::Local, MACHINE, Some(&row), &roots);
        assert!(matches!(
            observations.pending_shell_call(&Map::new(), "printf hello"),
            Some(PendingShell::Refused { .. })
        ));
        Ok(())
    }

    #[test]
    fn node_delivery_has_no_local_observations() -> std::io::Result<()> {
        let directory = private_directory()?;
        let path = directory.path().join("session.jsonl");
        std::fs::write(
            &path,
            "{\"type\":\"turn_context\",\"payload\":{\"effort\":\"high\"}}\n",
        )?;
        let roots = TranscriptRoots {
            transcript_roots: &[directory.path().to_path_buf()],
            archive_dir: directory.path(),
        };
        let node = Uuid::from_u128(4);
        let mut row = session(&path);
        row.machine_id = node;
        let observations = SessionCodexObservations::from_session(
            EpochScope::Remote(node),
            MACHINE,
            Some(&row),
            &roots,
        );
        let data = Map::from_iter([("tool_use_id".into(), Value::from("command-1"))]);
        assert_eq!(observations.observed_reasoning_effort(&data), None);
        assert_eq!(observations.command_execution_result(&data), None);
        assert_eq!(observations.pending_shell_call(&data, "printf hello"), None);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn directory_link_declines_rollout_before_parsing() -> std::io::Result<()> {
        let trusted = private_directory()?;
        let outside = private_directory()?;
        let rollout = "{\"type\":\"turn_context\",\"payload\":{\"effort\":\"high\"}}\n";
        std::fs::write(trusted.path().join("control.jsonl"), rollout)?;
        std::fs::write(outside.path().join("session.jsonl"), rollout)?;
        let linked = trusted.path().join("linked");
        std::os::unix::fs::symlink(outside.path(), &linked)?;
        let roots = TranscriptRoots {
            transcript_roots: &[trusted.path().to_path_buf()],
            archive_dir: trusted.path(),
        };
        let control = session(&trusted.path().join("control.jsonl"));
        let linked = session(&linked.join("session.jsonl"));
        let observations = |row| {
            SessionCodexObservations::from_session(EpochScope::Local, MACHINE, Some(row), &roots)
        };
        assert!(observations(&control).tail().is_some());
        assert!(observations(&linked).tail().is_none());
        assert!(observations(&linked).complete_records().is_none());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn reads_provider_sessions_directory_inside_private_home() -> std::io::Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let home = private_directory()?;
        let root = home.path().join("sessions");
        std::fs::create_dir(&root)?;
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755))?;
        let path = root.join("session.jsonl");
        std::fs::write(
            &path,
            "{\"type\":\"turn_context\",\"payload\":{\"effort\":\"high\"}}\n",
        )?;
        let roots = TranscriptRoots {
            transcript_roots: &[root],
            archive_dir: home.path(),
        };
        let row = session(&path);
        let observations =
            SessionCodexObservations::from_session(EpochScope::Local, MACHINE, Some(&row), &roots);
        assert_eq!(
            observations.observed_reasoning_effort(&Map::new()),
            Some("high".into())
        );
        Ok(())
    }

    #[test]
    fn large_rollout_keeps_completed_and_reasoning_tail_observations() -> std::io::Result<()> {
        let directory = private_directory()?;
        let path = directory.path().join("session.jsonl");
        let mut rollout = std::io::BufWriter::new(std::fs::File::create(&path)?);
        let padding = serde_json::json!({"type": "fixture_padding", "payload": "a".repeat(16_384)});
        let padding = format!("{padding}\n");
        for _ in 0..1024 {
            rollout.write_all(padding.as_bytes())?;
        }
        writeln!(
            rollout,
            "{}",
            serde_json::json!({"type": "turn_context", "payload": {"effort": "medium"}})
        )?;
        writeln!(
            rollout,
            "{}",
            serde_json::json!({
                "type": "event_msg",
                "payload": {"type": "item_completed", "item": {
                    "id": "tail-command",
                    "type": "CommandExecution",
                    "command": ["printf", "tail"],
                    "exit_code": 0,
                    "aggregated_output": "tail"
                }}
            })
        )?;
        rollout.write_all(b"{")?;
        rollout.flush()?;
        assert!(rollout.get_ref().metadata()?.len() > 16 * 1024 * 1024);

        let roots = TranscriptRoots {
            transcript_roots: &[directory.path().to_path_buf()],
            archive_dir: directory.path(),
        };
        let row = session(&path);
        let values = Map::from_iter([
            (
                "codex_hook_observations.pending_bytes".into(),
                Value::from(4096),
            ),
            (
                "codex_hook_observations.tail_bytes".into(),
                Value::from(4096),
            ),
        ]);
        let observations =
            SessionCodexObservations::from_session(EpochScope::Local, MACHINE, Some(&row), &roots)
                .with_limits(CodexObservationLimits::from_values(&values));
        assert!(observations.complete_records().is_none());
        let data = Map::from_iter([("tool_use_id".into(), Value::from("tail-command"))]);
        let result = observations.command_execution_result(&data);
        let effort = observations.observed_reasoning_effort(&Map::new());
        assert_eq!(
            (result, effort),
            (
                Some(CommandExecutionResult {
                    command: "printf tail".into(),
                    cwd: None,
                    exit_code: 0,
                    success: true,
                    output: "tail".into(),
                }),
                Some("medium".into()),
            )
        );
        Ok(())
    }
}
