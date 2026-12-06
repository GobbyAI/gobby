//! The private watchdog channel shared by every platform: the dispatch marker, the fixed refusal
//! status, and the bounded framing of the launch request and its reply.
//!
//! A request is an eight-byte big-endian length followed by a JSON body; a reply is one JSON line.
//! Both are bounded at [`FRAME_LIMIT`], the bound of Python's worker channel
//! (`src/gobby/worker/channel.py:37-38, 148-149`) and the ACP transport (`acp/transport.rs:14-15`).
//! A request header over the bound is refused before any body byte is read or allocated.

use std::io::{self, Read, Write};

use serde::{Deserialize, Serialize};

/// The argument that selects the private watchdog dispatch in the host binary.
pub const WATCHDOG_ARG: &str = "--child-watchdog";

/// The inclusive bound on a request body and on a reply line, in bytes.
pub const FRAME_LIMIT: u64 = 16 * 1024 * 1024;

/// The exit status of every refused watchdog invocation: a malformed endpoint, a peer that is not
/// the launching parent, or a malformed, oversized or foreign request. A refusal launches nothing
/// and writes no output.
pub const WATCHDOG_REFUSED: i32 = 64;

/// Runs the private watchdog when the process was started as `<host> --child-watchdog <endpoint>`
/// and returns its exit status; returns `None` for every other command line, which the host then
/// parses as usual. The host calls this first, before it reads or changes its environment, starts
/// logging or parses its own arguments.
#[must_use]
pub fn dispatch_watchdog() -> Option<i32> {
    let mut args = std::env::args_os().skip(1);
    if args.next()? != WATCHDOG_ARG {
        return None;
    }
    Some(match (args.next(), args.next()) {
        (Some(endpoint), None) => super::watchdog_main(&endpoint),
        _ => WATCHDOG_REFUSED,
    })
}

/// One launch request. `U` is the native string unit: bytes on Unix, UTF-16 code units on
/// Windows.
#[derive(Serialize, Deserialize)]
pub(super) struct LaunchRequest<U> {
    pub(super) owner: u32,
    pub(super) argv: Vec<Vec<U>>,
    pub(super) env: Vec<(Vec<U>, Vec<U>)>,
    pub(super) cwd: Vec<U>,
}

#[derive(Serialize, Deserialize)]
pub(super) enum LaunchReply {
    Spawned { pid: i32 },
    Failed { error: String },
}

/// Why a request frame was not read.
#[derive(Debug)]
pub(super) enum FrameError {
    /// The header names a body over [`FRAME_LIMIT`]; no body byte was read.
    TooLarge,
    /// The channel failed; a refusal reports nothing, so the cause is not kept.
    Io,
}

/// Reads one request body. `Ok(None)` is an abrupt end of the channel before a whole frame. The
/// header is checked against [`FRAME_LIMIT`] before the body is read, and the body buffer grows
/// only with bytes actually received.
pub(super) fn read_frame(channel: &mut impl Read) -> Result<Option<Vec<u8>>, FrameError> {
    let mut header = [0_u8; 8];
    match channel.read_exact(&mut header) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(_) => return Err(FrameError::Io),
    }
    let length = u64::from_be_bytes(header);
    if length > FRAME_LIMIT {
        return Err(FrameError::TooLarge);
    }
    let mut body = Vec::new();
    channel
        .take(length)
        .read_to_end(&mut body)
        .map_err(|_| FrameError::Io)?;
    Ok((body.len() as u64 == length).then_some(body))
}

/// Writes one request frame; a body over [`FRAME_LIMIT`] is refused unsent.
pub(super) fn write_frame(channel: &mut impl Write, body: &[u8]) -> io::Result<()> {
    let length = u64::try_from(body.len()).map_err(|_| io::ErrorKind::InvalidInput)?;
    if length > FRAME_LIMIT {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    channel.write_all(&length.to_be_bytes())?;
    channel.write_all(body)
}

/// Reads one reply line, without its newline, up to the end of the channel. A line longer than
/// [`FRAME_LIMIT`] is refused once the bound is passed, without reading further.
pub(super) fn read_reply(channel: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut reply = Vec::new();
    let mut byte = [0_u8; 1];
    loop {
        match channel.read(&mut byte) {
            Ok(0) => return Ok(reply),
            Ok(_) if byte[0] == b'\n' => return Ok(reply),
            Ok(_) if reply.len() as u64 >= FRAME_LIMIT => {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok(_) => reply.push(byte[0]),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

pub(super) fn write_reply(channel: &mut impl Write, message: &LaunchReply) {
    if let Ok(mut line) = serde_json::to_vec(message) {
        line.push(b'\n');
        let _ = channel.write_all(&line);
    }
}

#[cfg(test)]
#[path = "watchdog/tests.rs"]
mod tests;
