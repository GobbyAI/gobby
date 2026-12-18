//! Placement decisions from the admitted seat's run history and workspace observations.

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value, json};

const RESUME_CHAIN_LIMIT: usize = 32;
const UNPLACED: ResumePlacementPlan<'static> = ResumePlacementPlan {
    placement: None,
    empty_tab_id: None,
};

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
    /// A stored tab may have no title.
    pub title: Option<&'a str>,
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
/// An omitted workspace observation represents a successful lookup with no rows.
/// The caller propagates read errors, admits the resulting placement, and checks
/// that any tab selected for removal is still empty in the recorded workspace.
pub fn plan_resume_placement<'a>(
    latest_run_id: Option<&str>,
    runs: &HashMap<&'a str, ResumePlacementRun<'a>>,
    own_pane: Option<&ResumePlacementPane<'a>>,
    workspaces: &[ResumePlacementWorkspace<'a>],
) -> Result<ResumePlacementPlan<'a>, ResumePlacementRefusal> {
    let Some((run_id, run)) = latest_run_id.and_then(|id| runs.get_key_value(id)) else {
        return Ok(UNPLACED);
    };
    let snapshot = recorded_placement(run_id, runs);
    let recorded_title = snapshot.and_then(|placement| placement.get("title"));
    if let Some(pane) = own_pane {
        let title = pane
            .label
            .filter(|label| !label.is_empty())
            .map(Value::from)
            .or_else(|| {
                recorded_title
                    .filter(|title| title_is_truthy(title))
                    .cloned()
            })
            .unwrap_or_else(|| {
                Value::from(
                    run.agent_name
                        .filter(|name| !name.is_empty())
                        .unwrap_or("agent"),
                )
            });
        return Ok(ResumePlacementPlan {
            placement: Some(json!({"split": {"pane": pane.id, "axis": "down", "title": title}})),
            empty_tab_id: None,
        });
    }
    let (Some(snapshot), Some(title)) = (snapshot, recorded_title.and_then(Value::as_str)) else {
        return Ok(UNPLACED);
    };
    let workspace_id = snapshot
        .get("workspace_id")
        .and_then(Value::as_str)
        .ok_or(ResumePlacementRefusal::NoRecordedWorkspace)?;
    let workspace = workspaces
        .iter()
        .find(|workspace| workspace.id == workspace_id);
    let tabs = workspace.map_or(&[][..], |workspace| workspace.tabs);
    let panes = workspace.map_or(&[][..], |workspace| workspace.panes);

    let (tab_id, beside_id, axis) = if snapshot.get("kind").and_then(Value::as_str) == Some("tab") {
        let tab_id = tabs
            .iter()
            .find(|tab| tab.title.unwrap_or("") == title)
            .map(|tab| tab.id);
        (tab_id, None, "down")
    } else {
        let axis = match snapshot.get("axis").and_then(Value::as_str) {
            Some("horizontal") => "right",
            Some("balanced") => "balanced",
            _ => "down",
        };
        (
            snapshot.get("tab_id").and_then(Value::as_str),
            snapshot.get("beside_pane_id").and_then(Value::as_str),
            axis,
        )
    };
    let pane = beside_id
        .and_then(|id| panes.iter().find(|pane| pane.id == id))
        .or_else(|| tab_id.and_then(|id| panes.iter().find(|pane| pane.tab_id == id)));
    if let Some(pane) = pane {
        let mut split = Map::from_iter([
            ("pane".into(), Value::from(pane.id)),
            ("axis".into(), Value::from(axis)),
            ("title".into(), Value::from(title)),
        ]);
        if axis == "balanced" {
            split.insert(
                "columns".into(),
                snapshot
                    .get("columns")
                    .cloned()
                    .unwrap_or_else(|| json!(80)),
            );
            split.insert(
                "rows".into(),
                snapshot.get("rows").cloned().unwrap_or(Value::Null),
            );
        }
        return Ok(ResumePlacementPlan {
            placement: Some(json!({"split": split})),
            empty_tab_id: None,
        });
    }
    Ok(ResumePlacementPlan {
        placement: Some(json!({"tab": {"workspace": workspace_id, "title": title}})),
        empty_tab_id: tab_id.and_then(|id| tabs.iter().find(|tab| tab.id == id).map(|tab| tab.id)),
    })
}

fn recorded_placement<'a>(
    mut run_id: &'a str,
    runs: &HashMap<&str, ResumePlacementRun<'a>>,
) -> Option<&'a Map<String, Value>> {
    let mut seen = HashSet::new();
    for _ in 0..RESUME_CHAIN_LIMIT {
        if !seen.insert(run_id) {
            break;
        }
        let metadata = runs.get(run_id)?.metadata?;
        if let Some(placement) = metadata.get("placement").and_then(Value::as_object) {
            return Some(placement);
        }
        run_id = metadata.get("resume_previous_run_id")?.as_str()?;
    }
    None
}

// The own-pane branch takes the first truthy title before placement validation.
fn title_is_truthy(title: &Value) -> bool {
    match title {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|number| number != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
}
