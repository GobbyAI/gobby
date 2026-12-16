use std::collections::HashMap;

use crate::node_commands::{ReportAgent, ReportPane};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportedPane {
    pub machine_id: String,
    pub run_id: String,
    pub pane: Option<ReportPane>,
    pub stopped: bool,
}

#[derive(Default)]
pub struct ReportedPaneStore {
    _private: (),
}

impl ReportedPaneStore {
    pub fn apply_report(
        &self,
        _machine_id: &str,
        _revision: u64,
        _agents: &[ReportAgent],
    ) -> Option<HashMap<String, ReportedPane>> {
        None
    }

    pub fn mark_stopped(&self, _terminal_id: &str, _machine_id: &str) {}

    pub fn record_tail(&self, _terminal_id: &str, _machine_id: &str, _run_id: &str, _tail: String) {
    }

    pub fn get(&self, _terminal_id: &str, _machine_id: &str) -> Option<ReportedPane> {
        None
    }

    pub fn machine_ids(&self) -> Vec<String> {
        Vec::new()
    }
}
