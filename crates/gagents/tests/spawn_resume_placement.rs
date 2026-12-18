use std::collections::HashMap;

use gobby_agents::spawn_resume_placement::{
    ResumePlacementPane, ResumePlacementPlan, ResumePlacementRefusal, ResumePlacementRun,
    ResumePlacementTab, ResumePlacementWorkspace, plan_resume_placement,
};
use serde_json::{Value, json};

fn run(metadata: &Value) -> ResumePlacementRun<'_> {
    ResumePlacementRun {
        agent_name: Some("fixture-seat"),
        metadata: Some(metadata),
    }
}

fn pane<'a>(id: &'a str, tab_id: &'a str, label: Option<&'a str>) -> ResumePlacementPane<'a> {
    ResumePlacementPane { id, tab_id, label }
}

fn workspace<'a>(
    tabs: &'a [ResumePlacementTab<'a>],
    panes: &'a [ResumePlacementPane<'a>],
) -> ResumePlacementWorkspace<'a> {
    ResumePlacementWorkspace {
        id: "workspace",
        tabs,
        panes,
    }
}

#[test]
fn own_pane_wins_and_title_falls_back_to_recorded_then_run_name() {
    let metadata = json!({"placement": {"title": "Saved", "workspace_id": "workspace"}});
    let runs = HashMap::from([("latest", run(&metadata))]);
    for (label, expected) in [(Some("Own"), "Own"), (Some(""), "Saved"), (None, "Saved")] {
        assert_eq!(
            plan_resume_placement(Some("latest"), &runs, Some(&pane("own", "tab", label)), &[]),
            Ok(ResumePlacementPlan {
                placement: Some(
                    json!({"split": {"pane": "own", "axis": "down", "title": expected}})
                ),
                empty_tab_id: None,
            })
        );
    }
    let metadata = json!({});
    let runs = HashMap::from([("latest", run(&metadata))]);
    assert_eq!(
        plan_resume_placement(Some("latest"), &runs, Some(&pane("own", "tab", None)), &[]),
        Ok(ResumePlacementPlan {
            placement: Some(
                json!({"split": {"pane": "own", "axis": "down", "title": "fixture-seat"}})
            ),
            empty_tab_id: None,
        })
    );
    let runs = HashMap::from([(
        "latest",
        ResumePlacementRun {
            agent_name: None,
            metadata: None,
        },
    )]);
    assert_eq!(
        plan_resume_placement(Some("latest"), &runs, Some(&pane("own", "tab", None)), &[]),
        Ok(ResumePlacementPlan {
            placement: Some(json!({"split": {"pane": "own", "axis": "down", "title": "agent"}})),
            empty_tab_id: None,
        })
    );
}

#[test]
fn newest_object_in_chain_wins_and_recorded_pane_precedes_tab_fallback() {
    let latest = json!({"placement": [], "resume_previous_run_id": "newer"});
    let newer = json!({"placement": {"title": "New", "workspace_id": "workspace", "beside_pane_id": "beside", "tab_id": "tab", "axis": "horizontal"}, "resume_previous_run_id": "older"});
    let older = json!({"placement": {"title": "Old", "workspace_id": "old"}});
    let runs = HashMap::from([
        ("latest", run(&latest)),
        ("newer", run(&newer)),
        ("older", run(&older)),
    ]);
    for (panes, expected) in [
        (
            vec![pane("sibling", "tab", None), pane("beside", "tab", None)],
            "beside",
        ),
        (
            vec![
                pane("unrelated", "other", None),
                pane("sibling", "tab", None),
            ],
            "sibling",
        ),
    ] {
        assert_eq!(
            plan_resume_placement(Some("latest"), &runs, None, &[workspace(&[], &panes)]),
            Ok(ResumePlacementPlan {
                placement: Some(
                    json!({"split": {"pane": expected, "axis": "right", "title": "New"}})
                ),
                empty_tab_id: None,
            })
        );
    }
}

#[test]
fn saved_tab_title_reuses_existing_tab_or_plans_reopen() {
    let metadata =
        json!({"placement": {"kind": "tab", "title": "Saved", "workspace_id": "workspace"}});
    let runs = HashMap::from([("latest", run(&metadata))]);
    let tabs = [ResumePlacementTab {
        id: "tab",
        title: Some("Saved"),
    }];
    let panes = [pane("neighbor", "tab", None)];
    assert_eq!(
        plan_resume_placement(Some("latest"), &runs, None, &[workspace(&tabs, &panes)]),
        Ok(ResumePlacementPlan {
            placement: Some(
                json!({"split": {"pane": "neighbor", "axis": "down", "title": "Saved"}})
            ),
            empty_tab_id: None,
        })
    );
    for (tabs, empty_tab_id) in [(&tabs[..], Some("tab")), (&[][..], None)] {
        assert_eq!(
            plan_resume_placement(Some("latest"), &runs, None, &[workspace(tabs, &[])]),
            Ok(ResumePlacementPlan {
                placement: Some(json!({"tab": {"workspace": "workspace", "title": "Saved"}})),
                empty_tab_id,
            })
        );
    }
}

#[test]
fn untitled_tab_never_matches_a_recorded_title_but_stays_listed() {
    let metadata = json!({"placement": {"kind": "tab", "title": "", "workspace_id": "workspace"}});
    let runs = HashMap::from([("latest", run(&metadata))]);
    let tabs = [ResumePlacementTab {
        id: "untitled",
        title: None,
    }];
    let panes = [pane("inside", "untitled", None)];
    assert_eq!(
        plan_resume_placement(Some("latest"), &runs, None, &[workspace(&tabs, &panes)]),
        Ok(ResumePlacementPlan {
            placement: Some(json!({"tab": {"workspace": "workspace", "title": ""}})),
            empty_tab_id: None,
        })
    );
    let metadata = json!({"placement": {
        "title": "Saved", "workspace_id": "workspace", "tab_id": "untitled",
    }});
    let runs = HashMap::from([("latest", run(&metadata))]);
    assert_eq!(
        plan_resume_placement(Some("latest"), &runs, None, &[workspace(&tabs, &[])]),
        Ok(ResumePlacementPlan {
            placement: Some(json!({"tab": {"workspace": "workspace", "title": "Saved"}})),
            empty_tab_id: Some("untitled"),
        })
    );
}

#[test]
fn balanced_split_preserves_dimensions_and_defaults_only_missing_values() {
    for (dimensions, columns, rows) in [
        (json!({}), json!(80), Value::Null),
        (json!({"columns": 120, "rows": 35}), json!(120), json!(35)),
        (json!({"columns": null}), Value::Null, Value::Null),
    ] {
        let mut snapshot = json!({"title": "Saved", "workspace_id": "workspace", "tab_id": "tab", "axis": "balanced"});
        snapshot
            .as_object_mut()
            .unwrap()
            .extend(dimensions.as_object().unwrap().clone());
        let metadata = json!({"placement": snapshot});
        let runs = HashMap::from([("latest", run(&metadata))]);
        let panes = [pane("neighbor", "tab", None)];
        assert_eq!(
            plan_resume_placement(Some("latest"), &runs, None, &[workspace(&[], &panes)]),
            Ok(ResumePlacementPlan {
                placement: Some(
                    json!({"split": {"pane": "neighbor", "axis": "balanced", "title": "Saved", "columns": columns, "rows": rows}})
                ),
                empty_tab_id: None,
            })
        );
    }
}

#[test]
fn distinguishes_unplaced_from_saved_placement_without_workspace() {
    let unplaced = Ok(ResumePlacementPlan {
        placement: None,
        empty_tab_id: None,
    });
    let cycle = json!({"resume_previous_run_id": "latest"});
    let malformed = json!({"placement": {"title": 7, "workspace_id": "workspace"}});
    for metadata in [&cycle, &malformed] {
        let runs = HashMap::from([("latest", run(metadata))]);
        assert_eq!(plan_resume_placement(None, &runs, None, &[]), unplaced);
        assert_eq!(
            plan_resume_placement(Some("latest"), &runs, None, &[]),
            unplaced
        );
    }
    let metadata = json!({"placement": {"title": "Saved", "tab_id": "tab"}});
    let runs = HashMap::from([("latest", run(&metadata))]);
    assert_eq!(
        plan_resume_placement(Some("latest"), &runs, None, &[]),
        Err(ResumePlacementRefusal::NoRecordedWorkspace)
    );
}

#[test]
fn history_checks_thirty_two_runs_and_never_uses_the_thirty_third() {
    let ids: Vec<_> = (0..33).map(|index| format!("run-{index}")).collect();
    for placed_index in [31, 32] {
        let metadata: Vec<_> = (0..33)
            .map(|index| {
                if index == placed_index {
                    json!({"placement": {"title": "Saved", "workspace_id": "workspace"}})
                } else {
                    json!({"resume_previous_run_id": ids.get(index + 1)})
                }
            })
            .collect();
        let runs = ids
            .iter()
            .zip(&metadata)
            .map(|(id, info)| (id.as_str(), run(info)))
            .collect();
        assert_eq!(
            plan_resume_placement(Some(&ids[0]), &runs, None, &[]),
            Ok(ResumePlacementPlan {
                placement: (placed_index == 31)
                    .then(|| json!({"tab": {"workspace": "workspace", "title": "Saved"}})),
                empty_tab_id: None,
            })
        );
    }
}
