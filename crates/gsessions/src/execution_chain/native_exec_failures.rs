use std::collections::{BTreeSet, HashMap};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::cell_shell_reach::static_code;
use super::rollout_prefix::RolloutPrefix;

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

    #[test]
    fn failed_header_requires_exact_output_boundary() {
        assert!(FAILED_HEADER.is_match("Script failed\nWall time ٣.٢ seconds\nOutput:\n"));
        assert!(!FAILED_HEADER.is_match("Script failed\nWall time 1 seconds\nOutput:\n\n"));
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
