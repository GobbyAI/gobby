use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use gobby_core::files_home::{ReadOnlyFilesHome, RelPath};
use serde_json::Value;

const MAX_HEADER: u64 = 64 * 1024;
const MAX_APPEND: u64 = 2 * 1024 * 1024;

pub(super) struct Transcript {
    file: File,
    offset: u64,
}

impl Transcript {
    pub(super) async fn capture(root: PathBuf, path: PathBuf, thread_id: String) -> Option<Self> {
        tokio::task::spawn_blocking(move || Self::open(&root, &path, &thread_id))
            .await
            .ok()?
    }

    fn open(root: &Path, path: &Path, thread_id: &str) -> Option<Self> {
        if !root.is_absolute() || !path.is_absolute() || path.extension()?.to_str()? != "jsonl" {
            return None;
        }
        let canonical_root = root.canonicalize().ok()?;
        let rel = path
            .strip_prefix(root)
            .or_else(|_| path.strip_prefix(&canonical_root))
            .ok()?;
        let home = ReadOnlyFilesHome::hold_readable(&canonical_root).ok()?;
        let entry = home.open_read(&RelPath::new(rel.to_str()?).ok()?).ok()?;
        let mut file = entry.get().try_clone().ok()?;
        let mut header = Vec::new();
        BufReader::new((&mut file).take(MAX_HEADER + 1))
            .read_until(b'\n', &mut header)
            .ok()?;
        if header.len() as u64 > MAX_HEADER || header.last() != Some(&b'\n') {
            return None;
        }
        let header: Value = serde_json::from_slice(&header).ok()?;
        if header["type"] != "session_meta"
            || header["payload"]["id"].as_str() != Some(thread_id)
            || header["payload"]["originator"]
                .as_str()
                .is_none_or(str::is_empty)
        {
            return None;
        }
        let offset = entry.len();
        file.seek(SeekFrom::Start(offset.checked_sub(1)?)).ok()?;
        let mut last = [0];
        file.read_exact(&mut last).ok()?;
        (last == [b'\n']).then_some(Self { file, offset })
    }

    pub(super) async fn appended(self, turn_id: String) -> Vec<Value> {
        tokio::task::spawn_blocking(move || self.read_append(&turn_id))
            .await
            .ok()
            .flatten()
            .unwrap_or_default()
    }

    fn read_append(mut self, turn_id: &str) -> Option<Vec<Value>> {
        let size = self.file.metadata().ok()?.len();
        let length = size.checked_sub(self.offset)?;
        if length > MAX_APPEND {
            return None;
        }
        self.file.seek(SeekFrom::Start(self.offset)).ok()?;
        let mut bytes = Vec::new();
        self.file.take(length).read_to_end(&mut bytes).ok()?;
        let mut active = false;
        let mut records = Vec::new();
        for line in bytes.split_inclusive(|byte| *byte == b'\n') {
            if line.last() != Some(&b'\n') {
                break;
            }
            let record: Value = serde_json::from_slice(line).ok()?;
            let payload = &record["payload"];
            if record["type"] == "event_msg" {
                match payload["type"].as_str() {
                    Some("task_started") if active => break,
                    Some("task_started") => {
                        active = payload["turn_id"].as_str() == Some(turn_id);
                    }
                    Some("task_complete" | "turn_aborted") if active => break,
                    _ => {}
                }
            }
            if active {
                records.push(record);
            }
        }
        Some(records)
    }
}
