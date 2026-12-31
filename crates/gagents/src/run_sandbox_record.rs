//! The `sandbox` summary of a listed run, Python's `sandbox_list_record`
//! (src/gobby/storage/agents/_sandbox_records.py:29-69).
//!
//! An active run counts the nonblank lines of its violation log, read only from a trusted
//! path under the daemon home (`_trusted_path` and `trusted_live_violation_path`, :130-159);
//! every other run lists the count frozen into its metadata. Python resumes each log's count
//! where its last poll stopped (:237-282); this count reads the log from its start on every
//! listing and reaches the same answer for an append-only log.
//!
//! A trusted log is opened beneath its held root (`gobby_core::files_home`): every component
//! without following a symlink, and the leaf only as a regular file with one link, opened
//! without blocking. A log that cannot be opened that way is not trusted, so the run falls
//! back as Python's does when no trusted path exists.

use std::{
    fs::File,
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Take},
    path::{Component, Path, PathBuf},
};

use gobby_core::files_home::{Admitted, ReadOnlyFilesHome, RelPath};
use serde_json::{Map, Value};

use crate::termination::SandboxViolations;

/// Python's `_MAX_COUNTED_VIOLATIONS`: a log's count stops here.
const MAX_COUNTED_VIOLATIONS: usize = 10_000;
/// The read buffer. A long line is scanned through it and never held whole.
const READ_BUFFER_BYTES: usize = 64 * 1024;
/// Log bytes one listing reads in total, so a poll's cost stays bounded however large its runs'
/// logs grow; Python bounds a single event tail at 16 MiB, and this allows four such reads.
pub(crate) const LISTING_READ_BUDGET_BYTES: u64 = 64 * 1024 * 1024;
const MAX_EVENT_TAIL_BYTES: u64 = 16 * 1024 * 1024;
const MAX_EXPOSED_VIOLATIONS: usize = 100;
const MAX_EXPOSED_COMMAND_CHARS: usize = 2048;

/// The summary for one run: `raw` is its stored `resume_metadata_json -> 'sandbox'`, and
/// `active` says its status is queued, pending or running. A log read spends `budget`; a count
/// the budget cut short is marked truncated.
pub(crate) fn sandbox_list_record(
    raw: Option<&Value>,
    active: bool,
    gobby_home: &Path,
    budget: &mut u64,
) -> Value {
    let Some(Value::Object(raw)) = raw else {
        return Value::Null;
    };
    let mut record = Map::new();
    let stored = |key: &str| raw.get(key).cloned().unwrap_or(Value::Null);
    record.insert("backend".into(), stored("backend"));
    record.insert(
        "enforced".into(),
        Value::Bool(raw.get("enforced").is_some_and(truthy)),
    );
    record.insert("runtime_version".into(), stored("runtime_version"));
    record.insert("policy_hash".into(), stored("policy_hash"));
    let log = active.then(|| violation_log(raw, gobby_home)).flatten();
    let (count, truncated) = match log {
        Some((_, log)) => {
            let (count, truncated) = count_violation_lines(log.get(), budget);
            (Value::from(count), truncated)
        }
        None => match raw.get("violation_count").and_then(Value::as_u64) {
            Some(count) => (
                Value::from(count),
                raw.get("violation_count_truncated") == Some(&Value::Bool(true)),
            ),
            // Historical terminal rows may predate frozen counts; unknown is honest.
            None if active => (Value::from(0), false),
            None => (Value::Null, false),
        },
    };
    record.insert("violation_count".into(), count);
    if truncated {
        record.insert("violation_count_truncated".into(), Value::Bool(true));
    }
    Value::Object(record)
}

/// A trusted violation file: its resolved path and the file opened beneath its held root.
type TrustedLog = (PathBuf, Admitted<File>);

/// The `sandbox` record of a run's full projection, Python's `sandbox_record` without its
/// event bodies (src/gobby/storage/agents/_sandbox_records.py:72-127): the summary's four
/// stored keys, each trusted retained file and live log named by its resolved path, and the
/// nonblank lines of the live log, else of the retained log, else the frozen count, else zero.
/// `raw` is the run's stored `resume_metadata_json -> 'sandbox'`; a log read spends `budget`.
pub(crate) fn sandbox_detail_record(
    raw: Option<&Value>,
    gobby_home: &Path,
    budget: &mut u64,
    include_events: bool,
) -> Value {
    let Some(Value::Object(raw)) = raw else {
        return Value::Null;
    };
    let mut record = Map::new();
    let stored = |key: &str| raw.get(key).cloned().unwrap_or(Value::Null);
    record.insert("backend".into(), stored("backend"));
    record.insert(
        "enforced".into(),
        Value::Bool(raw.get("enforced").is_some_and(truthy)),
    );
    record.insert("runtime_version".into(), stored("runtime_version"));
    record.insert("policy_hash".into(), stored("policy_hash"));
    let retention = resolve(&gobby_home.join("logs").join("sandbox-violations"));
    let retained_log = trusted_log(raw.get("retained_violation_path"), &retention, |_| true);
    let retained_settings = trusted_log(raw.get("retained_settings_path"), &retention, |_| true);
    let live_log = trusted_live_violation_log(raw.get("violation_path"), gobby_home);
    for (key, trusted) in [
        ("retained_violation_path", &retained_log),
        ("retained_settings_path", &retained_settings),
        ("violation_path", &live_log),
    ] {
        if let Some((path, _)) = trusted {
            let path = path.to_string_lossy().into_owned();
            record.insert(key.into(), Value::String(path));
        }
    }
    let violation_log = live_log.or(retained_log);
    let (count, truncated) = match &violation_log {
        Some((_, log)) => {
            let (count, truncated) = count_violation_lines(log.get(), budget);
            (Value::from(count), truncated)
        }
        // The terminal transition freezes the count before retention replaces the live log.
        None => match raw.get("violation_count").and_then(Value::as_u64) {
            Some(count) => (
                Value::from(count),
                raw.get("violation_count_truncated") == Some(&Value::Bool(true)),
            ),
            None => (Value::from(0), false),
        },
    };
    record.insert("violation_count".into(), count);
    if truncated {
        record.insert("violation_count_truncated".into(), Value::Bool(true));
    }
    if include_events {
        let events = match violation_log {
            Some((_, log)) => recent_violations(log.get()).unwrap_or_default(),
            None => stored_violations(raw),
        };
        record.insert("violations".into(), Value::Array(events));
    }
    Value::Object(record)
}

fn recent_violations(mut file: &File) -> io::Result<Vec<Value>> {
    let length = file.metadata()?.len();
    let start = length.saturating_sub(MAX_EVENT_TAIL_BYTES);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.take(length - start).read_to_end(&mut bytes)?;
    let tail = if start == 0 {
        bytes.as_slice()
    } else if let Some(first_newline) = bytes.iter().position(|byte| *byte == b'\n') {
        // The first line at the tail boundary may have started before it.
        &bytes[first_newline + 1..]
    } else {
        return Ok(Vec::new());
    };
    let mut events: Vec<_> = tail
        .rsplit(|byte| *byte == b'\n')
        .filter_map(|line| serde_json::from_str(&String::from_utf8_lossy(line)).ok())
        .take(MAX_EXPOSED_VIOLATIONS)
        .map(bounded_command)
        .collect();
    events.reverse();
    Ok(events)
}

fn stored_violations(raw: &Map<String, Value>) -> Vec<Value> {
    let Some(events) = raw.get("recent_violations").and_then(Value::as_array) else {
        return Vec::new();
    };
    let start = events.len().saturating_sub(MAX_EXPOSED_VIOLATIONS);
    events[start..]
        .iter()
        .cloned()
        .map(bounded_command)
        .collect()
}

fn bounded_command(mut event: Value) -> Value {
    let Some(fields) = event.as_object_mut() else {
        return event;
    };
    let Some(command) = fields.get("command").and_then(Value::as_str) else {
        return event;
    };
    let mut characters = command.char_indices();
    let Some((end, _)) = characters.nth(MAX_EXPOSED_COMMAND_CHARS) else {
        return event;
    };
    let length = MAX_EXPOSED_COMMAND_CHARS + 1 + characters.count();
    let prefix = command[..end].to_owned();
    fields.insert("command".into(), Value::String(prefix));
    fields.insert("command_length".into(), Value::from(length));
    fields.insert("command_truncated".into(), Value::Bool(true));
    event
}

/// Python's `bool()` of a decoded JSON value.
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(number) => number.as_f64().is_some_and(|number| number != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(fields) => !fields.is_empty(),
    }
}

/// `trusted_live_violation_path`: `<run>/logs/violations.jsonl` under the managed-execution
/// root, or under the legacy sandbox root, which also accepts `<run>/violations.jsonl`.
fn trusted_live_violation_log(raw: Option<&Value>, gobby_home: &Path) -> Option<TrustedLog> {
    let roots = [
        (gobby_home.join("runtime").join("managed-executions"), false),
        (gobby_home.join("run").join("sandbox"), true),
    ];
    roots.into_iter().find_map(|(root, legacy)| {
        trusted_log(raw, &resolve(&root), |parts| match parts {
            [_, logs, name] => *logs == "logs" && *name == "violations.jsonl",
            [_, name] => legacy && *name == "violations.jsonl",
            _ => false,
        })
    })
}

/// `_trusted_path`: a nonempty string path that resolves to a regular file under `root`
/// (already resolved) and is not itself a symlink, whose components below `root` satisfy
/// `shape`. The file is then opened beneath the held root, and returned with its resolved path.
fn trusted_log(
    raw: Option<&Value>,
    root: &Path,
    shape: impl Fn(&[&str]) -> bool,
) -> Option<TrustedLog> {
    let Some(Value::String(raw)) = raw else {
        return None;
    };
    if raw.is_empty() {
        return None;
    }
    let path = expand_user(raw);
    let resolved = std::fs::canonicalize(&path).ok()?;
    let symlink = std::fs::symlink_metadata(&path).is_ok_and(|link| link.file_type().is_symlink());
    if symlink || !resolved.is_file() {
        return None;
    }
    let parts = resolved
        .strip_prefix(root)
        .ok()?
        .components()
        .map(|part| match part {
            Component::Normal(name) => name.to_str(),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()?;
    if !shape(&parts) {
        return None;
    }
    let held = ReadOnlyFilesHome::hold_readable(root).ok()?;
    let file = held.open_read(&RelPath::new(&parts.join("/")).ok()?).ok()?;
    Some((resolved, file))
}

/// `Path.expanduser` for `~` and `~/...`; any other path is taken as written.
fn expand_user(raw: &str) -> PathBuf {
    let home = || std::env::var_os("HOME").map(PathBuf::from);
    match raw.strip_prefix('~') {
        Some("") => home().unwrap_or_else(|| PathBuf::from(raw)),
        Some(rest) if rest.starts_with('/') => match home() {
            Some(home) => home.join(rest.trim_start_matches('/')),
            None => PathBuf::from(raw),
        },
        _ => PathBuf::from(raw),
    }
}

/// `Path.resolve(strict=False)`: the longest existing ancestor resolved, the rest appended.
fn resolve(path: &Path) -> PathBuf {
    let mut rest = Vec::new();
    let mut current = path;
    loop {
        if let Ok(resolved) = std::fs::canonicalize(current) {
            return rest
                .iter()
                .rev()
                .fold(resolved, |path, name| path.join(name));
        }
        match (current.parent(), current.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name);
                current = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

/// `_count_violation_lines`: nonblank lines, an unterminated last line included, stopping at
/// the cap or where `budget` runs out; truncated when any byte follows the stop. A log that
/// cannot be read counts 0. The bytes read are taken from `budget`.
fn count_violation_lines(file: &File, budget: &mut u64) -> (usize, bool) {
    let mut reader = BufReader::with_capacity(READ_BUFFER_BYTES, file.take(*budget));
    let (mut lines, mut nonblank) = (0, false);
    let counted = loop {
        let Ok(buffer) = reader.fill_buf() else {
            break None;
        };
        if buffer.is_empty() {
            break Some((lines + usize::from(nonblank), more_unread(&mut reader)));
        }
        let read = buffer.len();
        let mut used = read;
        for (index, byte) in buffer.iter().enumerate() {
            if *byte == b'\n' {
                lines += usize::from(nonblank);
                nonblank = false;
                if lines >= MAX_COUNTED_VIOLATIONS {
                    used = index + 1;
                    break;
                }
            } else if !blank(*byte) {
                nonblank = true;
            }
        }
        reader.consume(used);
        if lines >= MAX_COUNTED_VIOLATIONS {
            break Some((lines, more_unread(&mut reader)));
        }
    };
    *budget = reader.get_ref().limit();
    counted.unwrap_or((0, false))
}

/// Whether the log holds a byte past what `reader` has consumed, past the budget included.
fn more_unread(reader: &mut BufReader<Take<&File>>) -> bool {
    match reader.fill_buf().map(|rest| !rest.is_empty()) {
        Ok(true) => true,
        Ok(false) if reader.get_ref().limit() == 0 => {
            let mut probe = [0_u8; 1];
            reader
                .get_mut()
                .get_mut()
                .read(&mut probe)
                .is_ok_and(|read| read > 0)
        }
        _ => false,
    }
}

/// The bytes Python's `bytes.strip()` removes: ASCII whitespace with the vertical tab.
fn blank(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}

/// The count `record_sandbox_retention` (src/gobby/agents/sandbox_reaper.py:379-402) writes
/// beside a reaped run's retained violation log: the log's nonblank lines under the
/// 10,000-line cap when `retained_path` is trusted under `<gobby_home>/logs/sandbox-violations`,
/// else zero, as Python's `sandbox_record` reports with no trusted log and no frozen count.
pub fn retained_violation_count(gobby_home: &Path, retained_path: &str) -> SandboxViolations {
    let root = resolve(&gobby_home.join("logs").join("sandbox-violations"));
    let raw = Value::String(retained_path.to_owned());
    let mut budget = LISTING_READ_BUDGET_BYTES;
    let (count, truncated) = trusted_log(Some(&raw), &root, |_| true)
        .map_or((0, false), |(_, log)| {
            count_violation_lines(log.get(), &mut budget)
        });
    SandboxViolations {
        count: u32::try_from(count).unwrap_or(u32::MAX),
        truncated,
    }
}

/// The trusted log a run's count comes from: the live one, else the retained one.
fn violation_log(raw: &Map<String, Value>, gobby_home: &Path) -> Option<TrustedLog> {
    trusted_live_violation_log(raw.get("violation_path"), gobby_home).or_else(|| {
        let root = gobby_home.join("logs").join("sandbox-violations");
        trusted_log(raw.get("retained_violation_path"), &resolve(&root), |_| {
            true
        })
    })
}

/// The count an ending run stores, from its stored `resume_metadata_json -> 'sandbox'`. `None`
/// without a trusted log, which leaves the stored count to the ending.
pub fn ending_violation_count(gobby_home: &Path, raw: Option<&Value>) -> Option<SandboxViolations> {
    let (_, log) = violation_log(raw?.as_object()?, gobby_home)?;
    let mut budget = LISTING_READ_BUDGET_BYTES;
    let (count, truncated) = count_violation_lines(log.get(), &mut budget);
    Some(SandboxViolations {
        count: u32::try_from(count).unwrap_or(u32::MAX),
        truncated,
    })
}

#[cfg(test)]
#[path = "run_sandbox_record/tests.rs"]
mod tests;
