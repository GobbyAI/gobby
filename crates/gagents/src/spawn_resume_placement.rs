//! Placement decisions from the admitted seat's run history and workspace observations.

use std::collections::HashMap;

use serde_json::Value;

pub struct ResumePlacementRun<'a> {
    pub agent_name: Option<&'a str>,
    pub metadata: Option<&'a Value>,
}

pub struct ResumePlacementPane<'a> {
    pub id: &'a str,
    pub tab_id: &'a str,
    pub label: Option<&'a str>,
}

pub struct ResumePlacementTab<'a> {
    pub id: &'a str,
    pub title: &'a str,
}

pub struct ResumePlacementWorkspace<'a> {
    pub id: &'a str,
    /// Workspace rows in the caller's storage order.
    pub tabs: &'a [ResumePlacementTab<'a>],
    pub panes: &'a [ResumePlacementPane<'a>],
}

#[derive(Debug, PartialEq, Eq)]
pub struct ResumePlacementPlan<'a> {
    pub placement: Option<Value>,
    pub empty_tab_id: Option<&'a str>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ResumePlacementRefusal {
    NoRecordedWorkspace,
}

/// Plan from trusted observations for the admitted session and project.
/// The caller supplies the latest run's own pane even if its terminal is dead.
pub fn plan_resume_placement<'a>(
    _latest_run_id: Option<&str>,
    _runs: &HashMap<&'a str, ResumePlacementRun<'a>>,
    _own_pane: Option<&ResumePlacementPane<'a>>,
    _workspaces: &[ResumePlacementWorkspace<'a>],
) -> Result<ResumePlacementPlan<'a>, ResumePlacementRefusal> {
    Ok(ResumePlacementPlan {
        placement: None,
        empty_tab_id: None,
    })
}
