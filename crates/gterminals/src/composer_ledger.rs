//! Dormant, daemon-side composer state.

use std::io;
use std::path::Path;

use crate::write::{Origin, Step};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BlockReason {
    Gap,
    Interrupt,
    ProviderLimit,
    Untracked,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ComposerRead {
    Blocked(BlockReason),
    Draft {
        cursor_only: bool,
    },
    Held {
        text: Option<String>,
        unsubmitted: bool,
    },
    Empty,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InputEffect {
    Control,
    Cursor,
    Edit,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Edit {
    Insert(u32),
    EraseLeft(u32),
    Submit,
}

pub enum HostEvent<'a> {
    Input {
        terminal_id: &'a str,
        effect: InputEffect,
        interrupt: bool,
        submit: Option<bool>,
        edits: Option<&'a [Edit]>,
    },
    ControlWrite {
        terminal_id: &'a str,
        connection_id: &'a str,
    },
    Exited {
        terminal_id: &'a str,
    },
}

pub struct HostResume<'a> {
    pub epoch: &'a str,
    pub seq: u64,
    pub since: Option<u64>,
    pub gap: bool,
    pub composer_floor: Option<u64>,
    pub composer_gap: Option<&'a [&'a str]>,
}

pub struct WriteReceipt {
    _seal: (),
}

// The RED commit establishes the API with an untracked, fail-closed default.
#[derive(Default)]
pub struct ComposerLedger {
    _untracked: (),
}

impl ComposerLedger {
    pub fn read(&self, _terminal_id: &str) -> ComposerRead {
        ComposerRead::Blocked(BlockReason::Untracked)
    }

    pub fn host_cursor(&self) -> Option<(&str, u64)> {
        None
    }

    pub fn record_spawn(&mut self, _terminal_id: &str, _epoch: &str) {}

    pub fn observe_host_event(
        &mut self,
        _epoch: &str,
        _seq: u64,
        _event: HostEvent<'_>,
        _writer_connection: Option<&str>,
        _received_at: f64,
    ) {
    }

    pub fn resume_host(&mut self, _resume: HostResume<'_>) {}

    pub fn observe_write(
        &mut self,
        _terminal_id: &str,
        _origin: Origin,
        _step: &Step,
        _confirmed: bool,
        _received_at: f64,
    ) -> Option<WriteReceipt> {
        None
    }

    pub fn confirm_write(&mut self, _receipt: WriteReceipt) {}

    pub fn block(&mut self, _terminal_id: &str, _reason: BlockReason) {}

    pub fn record_submit(&mut self, _terminal_id: &str, _adopt: bool) {}

    pub fn record_queued_submit(&mut self, _terminal_id: &str, _consumed_at: f64) {}

    pub fn unconsumed_submit_at(&self, _terminal_id: &str) -> Option<f64> {
        None
    }

    pub fn record_local_command(&mut self, _terminal_id: &str, _row_at: f64) {}

    pub fn release(&mut self, _terminal_id: &str) {}

    pub fn load(_path: &Path) -> io::Result<Self> {
        Ok(Self::default())
    }

    pub fn save(&self, _path: &Path) -> io::Result<()> {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
}
