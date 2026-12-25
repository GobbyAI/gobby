//! Pending shell workdir proof over a cached, verified rollout prefix (Python
//! `hooks_adapter._ShellProofReader`, `_read_shell_proof` and `_match_pending_shell`,
//! hooks_adapter.py:117-281).
//!
//! Each rollout keeps its verified prefix and parser state. A lookup re-hashes the prefix and
//! parses only the records appended since; a prefix whose length or SHA-256 no longer matches
//! is dropped and the rollout parses again from byte 0. The cache holds memory only: it never
//! logs a path, content or command, and every refusal names its reason without echoing them.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use gobby_ingress::adapters::codex::PendingShell;
use gobby_sessions::execution_chain::{
    DIRECT_EXEC_NAMES, FUNCTIONS_EXEC_NAMES, functions_exec_shell_input,
    literal_shell_calls::{literal_exec_calls, literal_shell_calls},
    native_exec_failures::is_simple_native_exec_cell,
    pending_execution::PendingExecution,
    rollout_prefix::RolloutPrefix,
};
use gobby_sessions::transcripts::{
    parser::{CliFormat, TranscriptParser},
    protocol::TranscriptRecord,
};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use super::held_read::{Appended, HeldRead};
use super::{CallInput, PendingSnapshot, UNREADABLE_CELL, resolve_workdir};

const UNATTRIBUTED: &str = "unattributed pending call blocks every proof";
const UNREADABLE: &str = "rollout unreadable or malformed";
const CHANGED: &str = "rollout changed during lookup";

/// One answer of the matcher: the proof or the refusal, and whether a re-read may change it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Answer {
    pub(super) shell: PendingShell,
    pub(super) retryable: bool,
}

fn refused(reason: impl Into<String>, retryable: bool) -> Answer {
    Answer {
        shell: PendingShell::Refused {
            reason: reason.into(),
        },
        retryable,
    }
}

/// The parsed state of one rollout's verified prefix.
struct ShellProofPrefix {
    bytes: RolloutPrefix,
    records: u64,
    parser: TranscriptParser,
    calls: HashMap<String, CallInput>,
}

impl ShellProofPrefix {
    fn empty() -> Self {
        Self {
            bytes: RolloutPrefix {
                size: 0,
                digest: [0; 32],
            },
            records: 0,
            parser: TranscriptParser::new(CliFormat::Codex, None, None, || {
                chrono::DateTime::UNIX_EPOCH
            }),
            calls: HashMap::new(),
        }
    }

    /// Parse one complete record, `line` with its terminator. `None` when it is not one JSON
    /// object in UTF-8.
    fn advance(&mut self, line: &[u8]) -> Option<()> {
        let text = std::str::from_utf8(line).ok()?;
        let record: Map<String, Value> = serde_json::from_str(text).ok()?;
        let index = usize::try_from(self.records).ok()?;
        let events = self.parser.parse_events(text.trim_end_matches('\n'), index);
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
            self.calls.insert(
                id.to_owned(),
                CallInput {
                    name: name.to_owned(),
                    arguments,
                    cwd,
                },
            );
        }
        self.bytes.size += line.len() as u64;
        self.records += 1;
        Some(())
    }

    /// The parser's execution chain, keeping only the calls it still holds open.
    fn chain(&mut self) -> Option<PendingSnapshot> {
        let chain: PendingSnapshot =
            serde_json::from_value(self.parser.snapshot_state()["execution_chain"].clone()).ok()?;
        let open: HashSet<&str> = chain
            .calls
            .values()
            .chain(chain.cells.values())
            .chain(chain.sessions.values())
            .map(|entry| entry.outer_call_id.as_str())
            .collect();
        self.calls.retain(|id, _| open.contains(id.as_str()));
        Some(chain)
    }
}

type Slot = Arc<Mutex<Option<ShellProofPrefix>>>;

/// Verified rollout prefixes shared by every Codex delivery of this process, least recently
/// used first out once more than the configured bound are held.
///
/// Lock order: the map lock is held only to find, insert or evict an entry and is released
/// before the entry's own lock is taken. A lookup holds its entry lock across the rollout read,
/// so lookups of one rollout run one at a time, as Python's per-reader lock does. An evicted
/// entry still in use stays alive through its `Arc`. A poisoned entry is treated as empty.
#[derive(Default)]
pub struct ShellProofCache {
    entries: Mutex<CacheEntries>,
}

#[derive(Default)]
struct CacheEntries {
    tick: u64,
    map: HashMap<PathBuf, (u64, Slot)>,
}

impl ShellProofCache {
    /// Length of the prefix verified for `path`, without refreshing its recency.
    pub fn verified_len(&self, path: &Path) -> Option<u64> {
        self.peek(path, |prefix| prefix.bytes.size)
    }

    /// Records parsed into the entry for `path` since it was created.
    pub fn parsed_records(&self, path: &Path) -> Option<u64> {
        self.peek(path, |prefix| prefix.records)
    }

    fn peek(&self, path: &Path, read: impl FnOnce(&ShellProofPrefix) -> u64) -> Option<u64> {
        let slot = self
            .entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .map
            .get(path)
            .map(|(_, slot)| Arc::clone(slot))?;
        let prefix = slot.lock().ok()?;
        prefix.as_ref().map(read)
    }

    fn entry(&self, path: &Path, bound: usize) -> Slot {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        entries.tick += 1;
        let tick = entries.tick;
        let slot = Arc::clone(
            &entries
                .map
                .entry(path.to_path_buf())
                .and_modify(|(used, _)| *used = tick)
                .or_insert_with(|| (tick, Arc::default()))
                .1,
        );
        while entries.map.len() > bound.max(1) {
            let oldest = entries
                .map
                .iter()
                .min_by_key(|(_, (used, _))| *used)
                .map(|(key, _)| key.clone());
            match oldest {
                Some(oldest) => entries.map.remove(&oldest),
                None => break,
            };
        }
        slot
    }

    /// Prove `command` against the rollout at `path`. `read` returns the bytes after the
    /// verified part of the saved prefix it is given, or the whole rollout when it cannot
    /// verify it.
    pub(super) fn lookup(
        &self,
        bound: usize,
        path: &Path,
        read: impl FnOnce(Option<&RolloutPrefix>) -> Result<Appended, HeldRead>,
        command: &str,
    ) -> Answer {
        let slot = self.entry(path, bound);
        let mut held = slot.lock().unwrap_or_else(|poisoned| {
            let mut held = poisoned.into_inner();
            *held = None;
            slot.clear_poison();
            held
        });
        // Publish only after the whole read succeeds (hooks_adapter.py:140-141).
        let saved = held.take();
        let appended = match read(saved.as_ref().map(|prefix| &prefix.bytes)) {
            Ok(appended) => appended,
            Err(HeldRead::Changing) => {
                *held = saved;
                return refused(CHANGED, true);
            }
            Err(HeldRead::Refused) => return refused(UNREADABLE, false),
        };
        let (mut prefix, mut hash) = match (saved, appended.hash) {
            (Some(prefix), Some(hash)) => (prefix, hash),
            _ => (ShellProofPrefix::empty(), Sha256::new()),
        };
        let mut rest = appended.bytes.as_slice();
        let mut incomplete = false;
        while !rest.is_empty() {
            let Some(end) = rest.iter().position(|byte| *byte == b'\n') else {
                incomplete = true;
                break;
            };
            let (line, tail) = rest.split_at(end + 1);
            if prefix.advance(line).is_none() {
                return refused(UNREADABLE, false);
            }
            hash.update(line);
            rest = tail;
        }
        prefix.bytes.digest = hash.finalize().into();
        let Some(chain) = prefix.chain() else {
            return refused(UNREADABLE, false);
        };
        let answer = if incomplete {
            refused(
                format!("incomplete provider record at line {}", prefix.records),
                true,
            )
        } else {
            match_pending(&chain, &prefix.calls, command)
        };
        *held = Some(prefix);
        answer
    }
}

/// Refuse while a typed latch's cell is live, naming each cell and the action that clears it
/// (Python `_held_cell_refusal`).
fn held_cell_refusal(chain: &PendingSnapshot) -> Option<String> {
    let held: Vec<&PendingExecution> = chain
        .calls
        .values()
        .chain(chain.cells.values())
        .filter(|entry| chain.sticky_unattributed.contains(&entry.outer_call_id))
        .collect();
    if held.is_empty() {
        return None;
    }
    let mut cells: Vec<&str> = held
        .iter()
        .filter_map(|entry| entry.cell_id.as_deref())
        .filter(|cell| !cell.is_empty())
        .collect();
    cells.sort_unstable();
    cells.dedup();
    let latched = "typed input reached an unmapped session; a pending cell is unattributed";
    if cells.is_empty() {
        return Some(latched.to_owned());
    }
    let actions: Vec<String> = cells
        .iter()
        .map(|cell| format!("wait on cell {cell} until it exits"))
        .collect();
    Some(format!(
        "{latched} (held by cell {}): {}, or end it",
        cells.join(", "),
        actions.join(" and ")
    ))
}

/// Match `command` against the pending calls of `chain` (Python `_match_pending_shell`).
pub(super) fn match_pending(
    chain: &PendingSnapshot,
    calls: &HashMap<String, CallInput>,
    command: &str,
) -> Answer {
    // Process IDs describe commands that already started; unresolved calls, yielded cells and
    // sessions that can still be typed into stay fail closed through `pending_complete`.
    if !chain.pending_complete || !chain.ambiguous_cells.is_empty() {
        return refused("pending calls overflowed or are ambiguous", false);
    }
    if let Some(held) = held_cell_refusal(chain) {
        return refused(held, false);
    }
    let mut pending: HashMap<&str, &PendingExecution> = chain
        .calls
        .values()
        .chain(chain.cells.values())
        .filter(|entry| entry.session_id.is_none())
        .map(|entry| (entry.outer_call_id.as_str(), entry))
        .collect();
    // An open session whose launch command is unreadable can still take typed input and run
    // it, so it blocks every proof. An attributed session names its command and stays out.
    pending.extend(
        chain
            .sessions
            .values()
            .filter(|entry| entry.literal_command.is_none())
            .map(|entry| (entry.outer_call_id.as_str(), entry)),
    );

    let mut validated: HashMap<&str, Option<&str>> = HashMap::new();
    let mut batches: HashMap<&str, Vec<Map<String, Value>>> = HashMap::new();
    let mut simple_cells: HashSet<&str> = HashSet::new();
    for &outer in pending.keys() {
        let Some(input) = calls.get(outer) else {
            continue;
        };
        if FUNCTIONS_EXEC_NAMES.contains(&input.name.as_str()) {
            let raw = &input.arguments;
            if is_simple_native_exec_cell(raw) {
                simple_cells.insert(outer);
            }
            match raw.as_str().and_then(literal_exec_calls) {
                Some(batch) if batch.len() > 1 => {
                    batches.insert(outer, batch);
                    if literal_shell_calls(raw).is_none() {
                        continue;
                    }
                }
                _ if functions_exec_shell_input(raw).is_none() => continue,
                _ => {}
            }
        }
        validated.insert(outer, input.cwd.as_deref());
    }

    let text = |value: Option<&Value>| value.and_then(Value::as_str).map(str::to_owned);
    let invocations: Vec<(&str, Option<String>, Option<String>)> = pending
        .values()
        .flat_map(|entry| {
            let outer = entry.outer_call_id.as_str();
            match batches.get(outer) {
                Some(batch) => batch
                    .iter()
                    .map(|call| (outer, text(call.get("cmd")), text(call.get("workdir"))))
                    .collect(),
                None => vec![(outer, entry.literal_command.clone(), entry.workdir.clone())],
            }
        })
        .collect();
    let unreadable: Vec<&str> = invocations
        .iter()
        .filter(|(_, literal, _)| literal.is_none())
        .map(|(outer, _, _)| *outer)
        .collect();
    if !unreadable.is_empty() {
        let cell = unreadable.iter().any(|outer| {
            calls
                .get(*outer)
                .is_some_and(|input| FUNCTIONS_EXEC_NAMES.contains(&input.name.as_str()))
        });
        return refused(if cell { UNREADABLE_CELL } else { UNATTRIBUTED }, false);
    }
    let matches: Vec<_> = invocations
        .iter()
        .filter(|(_, literal, _)| literal.as_deref() == Some(command))
        .collect();
    let [(outer, _, workdir)] = matches.as_slice() else {
        return refused(
            format!("{} pending calls match the command", matches.len()),
            matches.is_empty(),
        );
    };
    let Some(cwd) = validated.get(outer) else {
        return refused("matched call is not a validated shell call", false);
    };
    let Some(workdir) = resolve_workdir(*cwd, workdir.as_deref()) else {
        return refused("matched call has no proven cwd", false);
    };
    // A yielded or multi-command cell can no longer vouch for one inner invocation.
    let outer_call_id = (chain.calls.contains_key(*outer) && simple_cells.contains(outer))
        .then(|| (*outer).to_owned());
    Answer {
        shell: PendingShell::Proven {
            workdir,
            outer_call_id,
        },
        retryable: false,
    }
}
