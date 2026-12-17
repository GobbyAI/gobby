//! Dormant hub report inbox.

use crate::node_commands::{ReportBody, ReportExit};

#[derive(Debug, PartialEq, Eq)]
pub enum SubmitError<E> {
    Stale { hub_epoch: u64 },
    BacklogFull,
    Workspace(E),
    Sandbox(E),
}

pub struct TakenReport {
    pub snapshot: ReportBody,
    pub exits: Vec<ReportExit>,
}

#[derive(Default)]
pub struct NodeReportInbox {}

impl NodeReportInbox {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn hub_epoch(&self) -> u64 {
        0
    }

    pub async fn submit<E>(
        &self,
        _machine: &str,
        _report: ReportBody,
        _budget: usize,
        _workspaces: impl AsyncFnOnce(&str, &ReportBody) -> Result<(), E>,
        _sandbox: impl AsyncFnOnce(&str, &ReportBody) -> Result<(), E>,
    ) -> Result<(), SubmitError<E>> {
        Ok(())
    }

    pub fn take(&self) -> Vec<(String, TakenReport)> {
        Vec::new()
    }
}
