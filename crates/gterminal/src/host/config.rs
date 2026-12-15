//! Validated host resource bounds. Values outside a range refuse startup.

use std::io;
use std::time::Duration;

use crate::protocol::{
    CONTROL_DELIVERY_DEADLINE_MS, CONTROL_QUEUE_ENTRIES, DEFAULT_MAX_ATTACHMENTS_PER_TERMINAL,
    DEFAULT_NATIVE_SCROLLBACK_MAX_BYTES, DEFAULT_NATIVE_SCROLLBACK_MAX_LINES, DELTA_LAG_TIMEOUT_MS,
    DELTA_QUEUE_BYTES, EVENT_QUEUE_BYTES, LIFECYCLE_RESERVED_SLOTS, MAX_CONTROL_DEADLINE_MS,
    MAX_CONTROL_QUEUE_ENTRIES, MAX_DELTA_QUEUE_BYTES, MAX_EVENT_QUEUE_BYTES, MAX_LAG_TIMEOUT_MS,
    MAX_NATIVE_SCROLLBACK_MAX_BYTES, MAX_NATIVE_SCROLLBACK_MAX_LINES, MIN_CONTROL_DEADLINE_MS,
    MIN_CONTROL_QUEUE_ENTRIES, MIN_DELTA_QUEUE_BYTES, MIN_EVENT_QUEUE_BYTES, MIN_LAG_TIMEOUT_MS,
    MIN_NATIVE_SCROLLBACK_MAX_BYTES, MIN_NATIVE_SCROLLBACK_MAX_LINES,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostConfig {
    pub max_attachments_per_terminal: usize,
    pub max_attachments_total: Option<usize>,

    pub native_scrollback_max_lines: u32,
    pub native_scrollback_max_bytes: u32,

    pub delta_queue_bytes: u32,
    pub lag_timeout_ms: u32,
    pub control_deadline_ms: u32,
    pub control_queue_entries: u32,
    pub event_queue_bytes: u32,
}

impl Default for HostConfig {
    fn default() -> Self {
        Self {
            max_attachments_per_terminal: DEFAULT_MAX_ATTACHMENTS_PER_TERMINAL,
            max_attachments_total: None,

            native_scrollback_max_lines: DEFAULT_NATIVE_SCROLLBACK_MAX_LINES,
            native_scrollback_max_bytes: DEFAULT_NATIVE_SCROLLBACK_MAX_BYTES,

            delta_queue_bytes: DELTA_QUEUE_BYTES as u32,
            lag_timeout_ms: DELTA_LAG_TIMEOUT_MS as u32,
            control_deadline_ms: CONTROL_DELIVERY_DEADLINE_MS as u32,
            control_queue_entries: CONTROL_QUEUE_ENTRIES as u32,
            event_queue_bytes: EVENT_QUEUE_BYTES as u32,
        }
    }
}

impl HostConfig {
    #[cfg(all(unix, feature = "vt-engine"))]
    pub(super) fn for_handover(
        mut self,
        socket_dir: &std::path::Path,
        attempt_id: &str,
    ) -> io::Result<Self> {
        use std::io::Read;
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

        #[derive(serde::Deserialize)]
        struct HandoverLimits {
            attempt_id: String,
            max_attachments_per_terminal: usize,
            max_attachments_total: Option<usize>,
        }

        let path = socket_dir.join("gterm-handover-attachment-limits.json");
        let file = match std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
        {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(self),
            Err(err) => return Err(err),
        };
        let metadata = file.metadata()?;
        // SAFETY: geteuid has no arguments or memory effects.
        let owner = unsafe { libc::geteuid() };
        if !metadata.is_file() || metadata.uid() != owner || metadata.mode() & 0o077 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "handover attachment settings must be an owner-only file",
            ));
        }
        let mut contents = Vec::new();
        file.take(1025).read_to_end(&mut contents)?;
        if contents.len() > 1024 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "handover attachment settings are too large",
            ));
        }
        let limits: HandoverLimits = serde_json::from_slice(&contents)?;
        if limits.attempt_id == attempt_id {
            self.max_attachments_per_terminal = limits.max_attachments_per_terminal;
            self.max_attachments_total = limits.max_attachments_total;
        }
        Ok(self)
    }

    pub fn validate(self) -> io::Result<Self> {
        if self.max_attachments_per_terminal == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "max_attachments_per_terminal must be positive",
            ));
        }
        if self
            .max_attachments_total
            .is_some_and(|limit| limit < LIFECYCLE_RESERVED_SLOTS)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "max_attachments_total must include the four reserved lifecycle slots",
            ));
        }
        check(
            "native_scrollback_max_lines",
            self.native_scrollback_max_lines,
            MIN_NATIVE_SCROLLBACK_MAX_LINES,
            MAX_NATIVE_SCROLLBACK_MAX_LINES,
        )?;
        check(
            "native_scrollback_max_bytes",
            self.native_scrollback_max_bytes,
            MIN_NATIVE_SCROLLBACK_MAX_BYTES,
            MAX_NATIVE_SCROLLBACK_MAX_BYTES,
        )?;
        check(
            "delta_queue_bytes",
            self.delta_queue_bytes,
            MIN_DELTA_QUEUE_BYTES,
            MAX_DELTA_QUEUE_BYTES,
        )?;
        check(
            "lag_timeout_ms",
            self.lag_timeout_ms,
            MIN_LAG_TIMEOUT_MS,
            MAX_LAG_TIMEOUT_MS,
        )?;
        check(
            "control_deadline_ms",
            self.control_deadline_ms,
            MIN_CONTROL_DEADLINE_MS,
            MAX_CONTROL_DEADLINE_MS,
        )?;
        check(
            "control_queue_entries",
            self.control_queue_entries,
            MIN_CONTROL_QUEUE_ENTRIES,
            MAX_CONTROL_QUEUE_ENTRIES,
        )?;
        check(
            "event_queue_bytes",
            self.event_queue_bytes,
            MIN_EVENT_QUEUE_BYTES,
            MAX_EVENT_QUEUE_BYTES,
        )?;
        Ok(self)
    }

    /// Retention budget every native pane's primary screen enforces.
    #[cfg(feature = "vt-engine")]
    pub fn scrollback_limits(self) -> crate::ghostty::ScrollbackLimits {
        crate::ghostty::ScrollbackLimits {
            bytes: self.native_scrollback_max_bytes as usize,
            lines: self.native_scrollback_max_lines as usize,
        }
    }

    pub fn lag_timeout(self) -> Duration {
        Duration::from_millis(u64::from(self.lag_timeout_ms))
    }

    pub fn control_deadline(self) -> Duration {
        Duration::from_millis(u64::from(self.control_deadline_ms))
    }
}

fn check(name: &str, value: u32, min: u32, max: u32) -> io::Result<()> {
    if value < min || value > max {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{name}={value} outside {min}..{max}"),
        ));
    }
    Ok(())
}
