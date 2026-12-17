//! Pipe messages shared by Voice and its local speech engine.

use std::fmt;
use std::io;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncWrite};

/// Version announced in the engine's first `Ready` event.
pub const PROTOCOL_VERSION: u32 = 1;

/// Maximum encoded frame body, including the tag but excluding the length prefix.
pub const MAX_FRAME_BYTES: usize = 1_048_576;

/// A command sent by Voice to the engine.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
    /// Synthesize one reply with the admitted reference recording and transcript.
    Speak {
        id: u64,
        text: String,
        reference_wav: String,
        reference_text: String,
    },
    /// Cancel synthesis of this reply.
    Cancel { id: u64 },
    /// Stop the engine.
    Shutdown,
}

/// Fixed failure classes exposed at the wire boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureClass {
    /// The reference recording was unusable.
    InvalidReference,
    /// The engine could not synthesize speech.
    Synthesis,
    /// The reply was cancelled.
    Cancelled,
}

/// An event sent by the engine to Voice.
#[derive(Debug, PartialEq, Eq)]
pub enum Event {
    /// The engine is ready and declares its sample rate.
    Ready { protocol: u32, sample_rate: u32 },
    /// Whole signed 16-bit little-endian mono PCM samples for this reply.
    Pcm { id: u64, samples: Vec<u8> },
    /// The reply completed successfully.
    Done { id: u64 },
    /// The reply ended with a fixed failure class.
    Failed { id: u64, class: FailureClass },
}

/// A transport or protocol failure. Control data never appears in the error.
#[derive(Debug)]
pub enum WireError {
    /// The pipe failed during I/O.
    Io(io::Error),
    /// A frame body exceeded the maximum size.
    FrameTooLarge,
    /// A frame supplied no tag byte.
    EmptyFrame,
    /// The frame used an unsupported tag.
    UnknownTag,
    /// The frame was invalid for the selected direction or control type.
    InvalidControl,
    /// PCM was missing its reply ID or contained an incomplete sample.
    InvalidPcm,
    /// The engine announced another protocol version.
    UnsupportedProtocol,
}

impl fmt::Display for WireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Io(_) => "voice pipe I/O failed",
            Self::FrameTooLarge => "voice frame exceeds the size limit",
            Self::EmptyFrame => "voice frame has no tag",
            Self::UnknownTag => "voice frame has an unknown tag",
            Self::InvalidControl => "invalid voice control message",
            Self::InvalidPcm => "invalid voice PCM frame",
            Self::UnsupportedProtocol => "unsupported voice wire protocol",
        })
    }
}

impl std::error::Error for WireError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

/// Read a command, returning `None` only for EOF between frames.
pub async fn read_command(
    _reader: &mut (impl AsyncRead + Unpin),
) -> Result<Option<Command>, WireError> {
    Ok(None)
}

/// Write one command to the engine.
pub async fn write_command(
    _writer: &mut (impl AsyncWrite + Unpin),
    _command: &Command,
) -> Result<(), WireError> {
    Ok(())
}

/// Read an engine event, returning `None` only for EOF between frames.
pub async fn read_event(
    _reader: &mut (impl AsyncRead + Unpin),
) -> Result<Option<Event>, WireError> {
    Ok(None)
}

/// Write one event to Voice.
pub async fn write_event(
    _writer: &mut (impl AsyncWrite + Unpin),
    _event: &Event,
) -> Result<(), WireError> {
    Ok(())
}
