use std::collections::{BTreeSet, HashMap};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::sync::{Arc, LazyLock, Mutex};

use regex::Regex;
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::cell_shell_reach::static_code;
use super::rollout_prefix::{ROLLOUT_READER_MAX_ENTRIES, RolloutPrefix};

static FAILED_HEADER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\AScript failed\nWall time \d+(?:\.\d+)? seconds\nOutput:\n\z")
        .expect("valid failed header pattern")
});
static SIMPLE_CELL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\A[\s\x1c-\x1f]*text\([\s\x1c-\x1f]*await[\s\x1c-\x1f]+tools\.exec_command\([\s\x1c-\x1f]*\{[^{}()]*\}[\s\x1c-\x1f]*\)[\s\x1c-\x1f]*\)[\s\x1c-\x1f]*;?[\s\x1c-\x1f]*\z")
        .expect("valid simple cell pattern")
});

pub fn is_simple_native_exec_cell(arguments: &Value) -> bool {
    arguments
        .as_str()
        .and_then(static_code)
        .is_some_and(|code| SIMPLE_CELL.is_match(&code))
}

#[derive(Default)]
pub struct NativeFailureReceipts {
    prefix: Option<FailurePrefix>,
}

struct FailurePrefix {
    bytes: RolloutPrefix,
    receipts: HashMap<String, bool>,
}

impl FailurePrefix {
    fn empty() -> Self {
        Self {
            bytes: RolloutPrefix {
                size: 0,
                digest: [0; 32],
            },
            receipts: HashMap::new(),
        }
    }

    fn observe(&mut self, row: &Value) {
        let payload = &row["payload"];
        if row["type"] != "response_item" || payload["type"] != "custom_tool_call_output" {
            return;
        }
        if let Some(id) = payload["call_id"].as_str() {
            self.receipts
                .entry(id.into())
                .and_modify(|unique| *unique = false)
                .or_insert_with(|| startup_failure(&payload["output"]));
        }
    }
}

impl NativeFailureReceipts {
    pub fn failed_native_outer_calls(
        &mut self,
        reader: &mut (impl Read + Seek),
        candidates: &BTreeSet<String>,
    ) -> BTreeSet<String> {
        self.try_failed_native_outer_calls(reader, candidates)
            .unwrap_or_default()
    }

    /// Scan for proven failures, returning None when the transcript cannot prove a result.
    pub fn try_failed_native_outer_calls(
        &mut self,
        reader: &mut (impl Read + Seek),
        candidates: &BTreeSet<String>,
    ) -> Option<BTreeSet<String>> {
        if candidates.is_empty() {
            return Some(BTreeSet::new());
        }
        self.scan(reader, candidates)
    }

    fn scan(
        &mut self,
        reader: &mut (impl Read + Seek),
        candidates: &BTreeSet<String>,
    ) -> Option<BTreeSet<String>> {
        let size = reader.seek(SeekFrom::End(0)).ok()?;
        let mut prefix = self.prefix.take().unwrap_or_else(FailurePrefix::empty);
        let mut digest = match prefix.bytes.verified_hash(reader) {
            Some(digest) => digest,
            None => {
                reader.seek(SeekFrom::Start(0)).ok()?;
                prefix = FailurePrefix::empty();
                Sha256::new()
            }
        };
        let mut line = Vec::new();
        let mut stream =
            BufReader::new((&mut *reader).take(size.saturating_sub(prefix.bytes.size)));
        while prefix.bytes.size < size {
            line.clear();
            stream.read_until(b'\n', &mut line).ok()?;
            if !line.ends_with(b"\n") {
                prefix.bytes.digest = digest.finalize().into();
                self.prefix = Some(prefix);
                return None;
            }
            let row = serde_json::from_str(std::str::from_utf8(&line).ok()?).ok()?;
            prefix.observe(&row);
            digest.update(&line);
            prefix.bytes.size += line.len() as u64;
        }
        prefix.bytes.digest = digest.finalize().into();
        let matched = (reader.seek(SeekFrom::End(0)).ok()? == size).then(|| {
            candidates
                .iter()
                .filter(|id| prefix.receipts.get(*id) == Some(&true))
                .cloned()
                .collect()
        });
        self.prefix = Some(prefix);
        matched
    }
}

/// Verified rollout prefixes shared by every hook's native failure scan (Python
/// `native_exec_failures.py:72-74`, an `lru_cache` of per-path readers).
///
/// Lock order: the map lock is held only to find, insert or evict an entry and is released
/// before the entry's own lock is taken; a scan holds the entry lock only inside the caller's
/// blocking task and never across an await. An evicted entry that is still in use stays
/// alive through its `Arc`. A poisoned entry lock is treated as a fresh entry and rescans
/// from byte 0. The cache holds memory only: it never logs a path, content or receipt.
#[derive(Default)]
pub struct NativeFailureCache {
    entries: Mutex<CacheEntries>,
}

#[derive(Default)]
struct CacheEntries {
    tick: u64,
    map: HashMap<String, (u64, Arc<Mutex<NativeFailureReceipts>>)>,
}

impl NativeFailureCache {
    /// Scan `reader`, the already admitted handle for `path`, reusing the prefix verified by an
    /// earlier scan of that path. The prefix is reused only when its length and SHA-256 match
    /// the bytes read again through `reader`; any other result rescans from byte 0.
    pub fn try_failed_native_outer_calls(
        &self,
        path: &str,
        reader: &mut (impl Read + Seek),
        candidates: &BTreeSet<String>,
    ) -> Option<BTreeSet<String>> {
        if candidates.is_empty() {
            return Some(BTreeSet::new());
        }
        let entry = self.entry(path);
        let mut receipts = entry.lock().unwrap_or_else(|poisoned| {
            let mut receipts = poisoned.into_inner();
            *receipts = NativeFailureReceipts::default();
            entry.clear_poison();
            receipts
        });
        receipts.try_failed_native_outer_calls(reader, candidates)
    }

    /// Length of the prefix verified for `path`, without refreshing its recency. It releases
    /// the map lock before taking the entry lock, which it holds briefly with no I/O and no
    /// await. Only tests call it.
    pub fn verified_len(&self, path: &str) -> Option<u64> {
        let entry = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .map
            .get(path)
            .map(|(_, entry)| Arc::clone(entry))?;
        let receipts = entry.lock().ok()?;
        receipts.prefix.as_ref().map(|prefix| prefix.bytes.size)
    }

    fn entry(&self, path: &str) -> Arc<Mutex<NativeFailureReceipts>> {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        entries.tick += 1;
        let tick = entries.tick;
        let entry = Arc::clone(
            &entries
                .map
                .entry(path.into())
                .and_modify(|(used, _)| *used = tick)
                .or_insert_with(|| (tick, Arc::default()))
                .1,
        );
        if entries.map.len() > ROLLOUT_READER_MAX_ENTRIES {
            let oldest = entries
                .map
                .iter()
                .min_by_key(|(_, (used, _))| *used)
                .map(|(key, _)| key.clone());
            if let Some(oldest) = oldest {
                entries.map.remove(&oldest);
            }
        }
        entry
    }
}

fn startup_failure(output: &Value) -> bool {
    let Some([header, detail]) = output.as_array().map(Vec::as_slice) else {
        return false;
    };
    header["type"] == "input_text"
        && detail["type"] == "input_text"
        && header["text"]
            .as_str()
            .is_some_and(|text| FAILED_HEADER.is_match(text))
        && detail["text"].as_str().is_some_and(|text| {
            text.starts_with("Script error:\nexec_command failed: CreateProcess")
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Cursor;

    #[test]
    fn failed_header_requires_exact_output_boundary() {
        assert!(FAILED_HEADER.is_match("Script failed\nWall time ٣.٢ seconds\nOutput:\n"));
        assert!(!FAILED_HEADER.is_match("Script failed\nWall time 1 seconds\nOutput:\n\n"));
    }

    fn receipt(call_id: &str, failed: bool) -> String {
        let output = if failed {
            json!([
                {"type": "input_text", "text": "Script failed\nWall time 0.1 seconds\nOutput:\n"},
                {"type": "input_text", "text": "Script error:\nexec_command failed: CreateProcess"}
            ])
        } else {
            json!([{"type": "input_text", "text": "Script completed"}])
        };
        format!(
            "{}\n",
            json!({"type": "response_item", "payload": {
                "type": "custom_tool_call_output", "call_id": call_id, "output": output
            }})
        )
    }

    #[test]
    fn a_poisoned_entry_rescans_as_a_fresh_entry() {
        let cache = NativeFailureCache::default();
        let candidates = BTreeSet::from(["first".to_string(), "second".to_string()]);
        let mut rollout = receipt("first", true);
        let first =
            cache.try_failed_native_outer_calls("rollout", &mut Cursor::new(&rollout), &candidates);
        assert_eq!(first, Some(BTreeSet::from(["first".to_string()])));

        let entry = cache.entry("rollout");
        let poisoned = std::thread::spawn(move || {
            let _held = entry.lock();
            panic!("poison the entry lock");
        })
        .join();
        assert!(
            poisoned.is_err(),
            "the fixture thread must poison the entry"
        );

        rollout.push_str(&receipt("second", true));
        let cold = NativeFailureReceipts::default()
            .try_failed_native_outer_calls(&mut Cursor::new(&rollout), &candidates);
        let warm =
            cache.try_failed_native_outer_calls("rollout", &mut Cursor::new(&rollout), &candidates);
        assert_eq!(warm, cold, "a poisoned entry answers as a cold scan");
    }

    #[test]
    fn simple_cell_requires_only_awaited_print() {
        let cell = r#"text(await tools.exec_command({cmd:"λ"}));"#;
        assert!(is_simple_native_exec_cell(&json!(format!("{cell}\n"))));
        assert!(!is_simple_native_exec_cell(&json!(format!(
            "{cell} text(1);"
        ))));
    }
}
