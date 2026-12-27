//! The private watchdog channel shared by every platform: the dispatch marker, the fixed refusal
//! status, and the bounded framing of the launch request and its reply.
//!
//! A request is an eight-byte big-endian length followed by a JSON body; a reply is one JSON line.
//! Both are bounded at [`FRAME_LIMIT`], the bound of Python's worker channel
//! (`src/gobby/worker/channel.py:37-38, 148-149`) and the ACP transport (`acp/transport.rs:14-15`).
//! A request header over the bound is refused before any body byte is read or allocated.

use std::io::{self, Read, Write};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::run::{ChildError, StopLadder};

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

/// The only protocol version this build speaks.
pub(super) const WIRE_VERSION: u32 = 1;

/// The version field alone, decoded before anything else so an unknown version is refused
/// without reading the rest of the body.
#[derive(Deserialize)]
struct VersionProbe {
    v: u32,
}

/// One v1 launch request. `U` is the native string unit: bytes on Unix, UTF-16 code units on
/// Windows. The owner is never a request field: it comes from the watchdog's admission.
#[derive(Serialize, Deserialize)]
pub(super) struct LaunchRequest<U> {
    pub(super) v: u32,
    /// The program first; never empty.
    pub(super) argv: Vec<Vec<U>>,
    pub(super) env: Vec<(Vec<U>, Vec<U>)>,
    pub(super) cwd: Vec<U>,
    /// Standard input, output and error, in that order.
    pub(super) stdio: [StdioMode; 3],
    pub(super) ladder: WireLadder,
    /// Windows only: a `.bat` or `.cmd` program runs through `cmd.exe` with std's batch quoting.
    #[serde(default)]
    pub(super) batch_file: bool,
}

/// How one provider stream is wired. The owner installs the real stream as the watchdog's own;
/// the wire never carries a path or a handle.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum StdioMode {
    Pipe,
    Inherit,
    Null,
    File,
}

/// A stop ladder: its preset and explicit durations, in milliseconds.
#[derive(Clone, Copy, Serialize, Deserialize)]
pub(super) enum WireLadder {
    ImmediateForce { reap_ms: u64 },
    Graceful { term_ms: u64, force_ms: u64 },
}

impl From<StopLadder> for WireLadder {
    fn from(ladder: StopLadder) -> Self {
        let millis = |duration: Duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
        match ladder.term_grace {
            None => Self::ImmediateForce {
                reap_ms: millis(ladder.force_grace),
            },
            Some(term_grace) => Self::Graceful {
                term_ms: millis(term_grace),
                force_ms: millis(ladder.force_grace),
            },
        }
    }
}

impl From<WireLadder> for StopLadder {
    fn from(ladder: WireLadder) -> Self {
        match ladder {
            WireLadder::ImmediateForce { reap_ms } => {
                Self::immediate_force(Duration::from_millis(reap_ms))
            }
            WireLadder::Graceful { term_ms, force_ms } => Self::graceful(
                Duration::from_millis(term_ms),
                Duration::from_millis(force_ms),
            ),
        }
    }
}

/// Why a provider was not started: a fixed class, never raw text.
#[derive(Clone, Copy, Serialize, Deserialize)]
pub(super) enum FailClass {
    InvalidSpec,
    ExecutableNotFound,
    CwdNotFound,
    LaunchFailed,
}

impl From<FailClass> for ChildError {
    fn from(class: FailClass) -> Self {
        match class {
            FailClass::InvalidSpec => Self::InvalidSpec,
            FailClass::ExecutableNotFound => Self::ExecutableNotFound,
            FailClass::CwdNotFound => Self::CwdNotFound,
            FailClass::LaunchFailed => Self::LaunchFailed,
        }
    }
}

impl From<ChildError> for FailClass {
    fn from(error: ChildError) -> Self {
        match error {
            ChildError::InvalidSpec => Self::InvalidSpec,
            ChildError::ExecutableNotFound => Self::ExecutableNotFound,
            ChildError::CwdNotFound => Self::CwdNotFound,
            _ => Self::LaunchFailed,
        }
    }
}

impl FailClass {
    /// The class of a failed provider spawn.
    #[cfg(unix)]
    pub(super) fn of(error: &io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::NotFound => Self::ExecutableNotFound,
            io::ErrorKind::InvalidInput => Self::InvalidSpec,
            _ => Self::LaunchFailed,
        }
    }
}

/// A frame from the owner after the launch: stop the tree with this ladder.
#[derive(Serialize, Deserialize)]
pub(super) struct StopRequest {
    pub(super) ladder: WireLadder,
}

#[derive(Serialize, Deserialize)]
pub(super) enum LaunchReply {
    Spawned {
        pid: i32,
    },
    Failed {
        class: FailClass,
        /// The OS error number of the failed step, when it had one.
        #[serde(default)]
        os: Option<i32>,
    },
    /// The stop ladder's outcome, or later confirmation that the whole tree is gone.
    Stopped {
        confirmed: bool,
    },
}

/// Decodes a request body: `None` for a missing or unknown version, checked before any other
/// field, and for a malformed body.
pub(super) fn decode_request<U: serde::de::DeserializeOwned>(
    body: &[u8],
) -> Option<LaunchRequest<U>> {
    let probe: VersionProbe = serde_json::from_slice(body).ok()?;
    if probe.v != WIRE_VERSION {
        return None;
    }
    let request: LaunchRequest<U> = serde_json::from_slice(body).ok()?;
    (!request.argv.is_empty() && !request.argv[0].is_empty()).then_some(request)
}

/// Why a request frame was not read.
#[derive(Debug)]
pub(super) enum FrameError {
    /// The header names a body over the applicable limit; no body byte was read.
    TooLarge,
    /// The channel failed; a refusal reports nothing, so the cause is not kept.
    Io,
}

#[cfg(any(windows, test))]
pub(super) const STOP_PIPE_BUFFER_BYTES: u32 = 4096;

/// A synchronous pipe can read a stop frame only when the whole frame is buffered.
#[cfg(any(windows, test))]
pub(super) fn stop_frame_ready(header: &[u8], available: u32) -> Result<bool, FrameError> {
    let Ok(header) = <[u8; 8]>::try_from(header) else {
        return Ok(false);
    };
    let body_length = u64::from_be_bytes(header);
    let header_length = header.len() as u64;
    if body_length > u64::from(STOP_PIPE_BUFFER_BYTES) - header_length {
        return Err(FrameError::TooLarge);
    }
    Ok(u64::from(available) >= header_length + body_length)
}

#[cfg(test)]
#[test]
fn stop_frame_must_fit_in_the_pipe_and_be_fully_buffered() {
    let body_limit = u64::from(STOP_PIPE_BUFFER_BYTES) - 8;
    let header = body_limit.to_be_bytes();
    assert!(stop_frame_ready(&header, STOP_PIPE_BUFFER_BYTES).unwrap());
    assert!(!stop_frame_ready(&header, STOP_PIPE_BUFFER_BYTES - 1).unwrap());
    assert!(!stop_frame_ready(&header[..7], 7).unwrap());
    assert!(matches!(
        stop_frame_ready(&(body_limit + 1).to_be_bytes(), 8),
        Err(FrameError::TooLarge)
    ));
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
#[cfg(any(windows, test))]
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
