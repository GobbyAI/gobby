use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use gobby_sessions::transcript_service::HubTranscripts;
use serde_json::{Value, json};
use uuid::Uuid;

const MAX_BYTES: u64 = 256 * 1024;

/// A session's transcript as its row stores it.
pub(super) struct Stored<'a> {
    pub(super) machine: Uuid,
    pub(super) source: &'a str,
    pub(super) path: Option<&'a str>,
}

/// The tail of the session's transcript. It is read only for a row of this hub's machine and
/// inside its source's own folder; every refusal is the same `transcript_not_found`.
pub(super) async fn capture(
    stored: Option<Stored<'_>>,
    lines: i64,
    transcripts: Option<HubTranscripts>,
) -> Result<Value, String> {
    let stored = stored.ok_or("session_not_found")?;
    let path = stored
        .path
        .filter(|path| !path.is_empty())
        .ok_or("missing_transcript_path")?
        .to_owned();
    let transcripts = transcripts.ok_or("transcript_not_found")?;
    let (machine, source) = (stored.machine, stored.source.to_owned());
    tokio::task::spawn_blocking(move || {
        let file = transcripts
            .open(machine, &source, Path::new(&path))
            .map_err(|_| "transcript_not_found".to_owned())?;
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

fn read_tail(mut file: File, lines: usize) -> std::io::Result<String> {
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
