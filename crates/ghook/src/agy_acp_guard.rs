//! Inner handoff for the managed AGY PreToolUse hook. Only a registered receipt asks.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::mpsc;
use std::time::Duration;

use gobby_core::agy_tools::ACP_FRAME_BYTES;
use serde_json::{Value, json};

pub(crate) fn run(receipt_socket: PathBuf, deadline_ms: u64) -> ExitCode {
    let deadline = Duration::from_millis(deadline_ms);
    if deadline.is_zero() || deadline > gobby_core::agy_tools::ACP_GUARD_MAX_DEADLINE {
        return answer(false);
    }
    let (send, done) = mpsc::sync_channel(1);
    // This CLI exits after printing its response, including if the OS or the peer blocks I/O.
    let worker = std::thread::Builder::new().spawn(move || {
        let _ = send.send(register(&receipt_socket).unwrap_or(false));
    });
    answer(worker.is_ok() && done.recv_timeout(deadline).unwrap_or(false))
}

pub(crate) fn answer(registered: bool) -> ExitCode {
    let response = if registered {
        r#"{"decision":"force_ask"}"#
    } else {
        r#"{"decision":"deny","reason":"Gobby could not register this tool request"}"#
    };
    if crate::output::stdout(format_args!("{response}\n")).is_ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn register(endpoint: &Path) -> io::Result<bool> {
    let limit = ACP_FRAME_BYTES as u64 + 1;
    let mut input = Vec::new();
    io::stdin().lock().take(limit).read_to_end(&mut input)?;
    if input.len() > ACP_FRAME_BYTES {
        return Ok(false);
    }
    let payload: Value = serde_json::from_slice(&input)?;
    if payload["hookEventName"] != "PreToolUse" || !payload["toolCall"]["args"].is_object() {
        return Ok(false);
    }
    let receipt = json!({
        "hookEventName": payload["hookEventName"],
        "rootConversationId": payload["rootConversationId"],
        "conversationId": payload["conversationId"],
        "toolCall": payload["toolCall"],
    });
    let mut stream = connect(endpoint)?;
    serde_json::to_writer(&mut stream, &receipt)?;
    stream.write_all(b"\n")?;
    stream.flush()?;
    let mut answer = Vec::new();
    BufReader::new(stream)
        .take(limit)
        .read_until(b'\n', &mut answer)?;
    if answer.len() > ACP_FRAME_BYTES || answer.last() != Some(&b'\n') {
        return Ok(false);
    }
    Ok(serde_json::from_slice::<Value>(&answer)? == json!({"registered": true}))
}

#[cfg(unix)]
fn connect(endpoint: &Path) -> io::Result<impl Read + Write> {
    std::os::unix::net::UnixStream::connect(endpoint)
}

#[cfg(windows)]
fn connect(endpoint: &Path) -> io::Result<impl Read + Write> {
    use std::os::windows::fs::OpenOptionsExt;
    if !endpoint
        .to_str()
        .and_then(|name| name.strip_prefix(r"\\.\pipe\gobby-agy-receipt-"))
        .is_some_and(|id| uuid::Uuid::try_parse(id).is_ok())
    {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        // An unexpected named pipe server cannot impersonate this client.
        .security_qos_flags(0)
        .open(endpoint)
}

#[cfg(not(any(unix, windows)))]
fn connect(_: &Path) -> io::Result<std::fs::File> {
    Err(io::Error::from(io::ErrorKind::Unsupported))
}
