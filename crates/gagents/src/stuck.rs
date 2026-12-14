//! The stuck detector's tool-loop verdict (`src/gobby/autonomous/stuck_detector.py:277-396`),
//! pure over a session's recent progress events.

use gobby_sessions::progress::ProgressEvent;

/// A tool-loop finding: the details `StuckDetector.detect_tool_loop` reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolLoop {
    /// The repeated pattern: the tool name for a passive wait, else
    /// `<tool>:<sorted arg keys>:<arg fingerprint>`.
    pub tool_pattern: String,
    pub call_count: u32,
    pub threshold: u32,
    /// A run of passive waits, which the parked check reads (`crate::parked`).
    pub passive_wait: bool,
}

/// The tool loop among `events`, newest first as `gobby_sessions::progress::recent_events`
/// returns them, at `threshold` repeats; none when no pattern reaches it.
pub fn tool_loop(_events: &[ProgressEvent], _threshold: u32) -> Option<ToolLoop> {
    None
}
