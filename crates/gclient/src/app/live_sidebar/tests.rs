use super::*;
use crate::daemon::Checkout;
use crate::ui::sidebar::ALL_MACHINES;

fn project_fetch(seq: u64, scope: Option<&str>, branch: &str) -> SidebarFetch {
    let project = "project";
    let machine = scope.unwrap_or("local");
    SidebarFetch {
        seq,
        project_scope: scope.map(str::to_owned),
        projects: Some(vec![ProjectRow {
            id: project.into(),
            checkout: Some(Checkout {
                machine_id: machine.into(),
                root_path: "/checkout".into(),
            }),
            ..ProjectRow::default()
        }]),
        projects_attempted: true,
        project_rows: vec![(
            project.into(),
            Some(SourceStatus {
                current_branch: Some(branch.into()),
                ahead: Some(2),
                behind: Some(1),
                ..SourceStatus::default()
            }),
            Some(vec![WorktreeRow {
                id: machine.into(),
                project_id: project.into(),
                machine_id: Some(machine.into()),
                ..WorktreeRow::default()
            }]),
        )],
        ..SidebarFetch::default()
    }
}

#[test]
fn selecting_a_node_scopes_the_projects_pane() {
    let mut workspace = Workspace::scripted();
    workspace.set_local_machine("local");
    let local = workspace.sidebar_stamps.next();
    workspace.apply_project_sidebar_fetch(&mut project_fetch(local, None, "main"));

    workspace.scope_projects_to(Some("node"));
    assert_eq!(workspace.project_scope.as_deref(), Some("node"));
    assert!(workspace.pending_sidebar.projects);
    assert!(workspace.sidebar_rows.projects.is_empty());
    assert!(workspace.sidebar_rows.statuses.is_empty());
    assert!(workspace.sidebar_rows.worktrees.is_empty());

    let remote = workspace.sidebar_stamps.next();
    workspace.apply_project_sidebar_fetch(&mut project_fetch(remote, Some("node"), "feature"));
    let status = &workspace.sidebar_rows.statuses["project"];
    assert_eq!(status.current_branch.as_deref(), Some("feature"));
    assert_eq!((status.ahead, status.behind), (Some(2), Some(1)));
    assert_eq!(workspace.sidebar_rows.worktrees[0].id, "node");
}

#[test]
fn local_and_all_scope_to_this_machine() {
    let mut workspace = Workspace::scripted();
    workspace.set_local_machine("local");

    for filter in [None, Some(ALL_MACHINES), Some("local")] {
        workspace.scope_projects_to(Some("node"));
        workspace.scope_projects_to(filter);
        assert_eq!(workspace.project_scope, None);
    }
}

#[test]
fn stale_scope_fetch_dropped_even_after_switching_back() {
    let mut workspace = Workspace::scripted();
    workspace.scope_projects_to(Some("node"));
    let stale = workspace.sidebar_stamps.next();

    workspace.scope_projects_to(None);
    workspace.scope_projects_to(Some("node"));
    workspace.apply_project_sidebar_fetch(&mut project_fetch(stale, Some("node"), "stale"));

    assert!(workspace.sidebar_rows.projects.is_empty());
    assert!(workspace.sidebar_rows.statuses.is_empty());
    assert!(workspace.sidebar_rows.worktrees.is_empty());
    assert!(workspace.pending_sidebar.projects);
}
