//! Dormant selection of actions from a consumed node report.

use crate::node_commands::{ReportAgent, ReportBody};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TerminalKey<'a> {
    pub run_id: &'a str,
    pub terminal_id: &'a str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalState<'a> {
    Pending,
    Started { host_epoch: Option<&'a str> },
}

#[derive(Debug, Clone, Copy)]
pub struct ReconcilableTerminal<'a> {
    pub key: TerminalKey<'a>,
    pub state: TerminalState<'a>,
    pub recovery_protected: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ReconcileDecision<'a> {
    RecordSpawnIdentity {
        agent: &'a ReportAgent,
        host_epoch: u64,
    },
    SettleAbsent(TerminalKey<'a>),
}

#[derive(Default)]
pub struct RemoteReconcile {
    _unimplemented: (),
}

impl RemoteReconcile {
    pub fn consume<'a>(
        &mut self,
        _machine_id: &str,
        _report: &'a ReportBody,
        _terminals: &[ReconcilableTerminal<'a>],
    ) -> Vec<ReconcileDecision<'a>> {
        Vec::new()
    }
}
