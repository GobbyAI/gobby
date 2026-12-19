use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use gobby_sessions::transcript_service::HubTranscripts;
use serde_json::{Value, json};

const MAX_BYTES: u64 = 256 * 1024;

pub(super) async fn capture(
    path: Option<Option<&str>>,
    lines: i64,
    _transcripts: Option<HubTranscripts>,
) -> Result<Value, String> {
    let path = path.ok_or("session_not_found")?;
    let path = path
        .filter(|path| !path.is_empty())
        .ok_or("missing_transcript_path")?;
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || {
        let file = Path::new(&path);
        if !file.is_file() {
            return Err("transcript_not_found".into());
        }
        let output = read_tail(file, lines.max(1) as usize)
            .map_err(|error| format!("transcript_read_failed: {error}"))?;
        Ok(json!({
            "success": true,
            "output": output,
            "via": "transcript",
            "transcript_path": path,
            "note": "No live pane was capturable; returned transcript tail instead.",
        }))
    })
    .await
    .map_err(|error| format!("transcript_read_failed: {error}"))?
}

fn read_tail(path: &Path, lines: usize) -> std::io::Result<String> {
    let mut file = File::open(path)?;
    let size = file.seek(SeekFrom::End(0))?;
    let start = size.saturating_sub(MAX_BYTES);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.take(MAX_BYTES).read_to_end(&mut bytes)?;
    let text = String::from_utf8_lossy(&bytes).replace("\r\n", "\n");
    // Python's splitlines also recognizes Unicode separators and a few ASCII controls.
    let tail: Vec<_> = text
        .split_terminator([
            '\n', '\r', '\x0b', '\x0c', '\x1c', '\x1d', '\x1e', '\u{85}', '\u{2028}', '\u{2029}',
        ])
        .collect();
    let first = usize::from(start > 0 && tail.len() > 1);
    Ok(tail[first.max(tail.len().saturating_sub(lines))..].join("\n"))
}
