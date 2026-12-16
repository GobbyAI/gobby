use uuid::Uuid;

use super::super::{model::Error, snapshot::read};
use super::{
    DESTINATION, FIRST, FOREIGN, HOME, LOCAL_MACHINE, PROJECT, SECOND, SIBLING_PANE, SIBLING_TAB,
    TAB, fixture::Fixture,
};

#[tokio::test]
async fn workspace_snapshot_projects_ordered_rows_and_focus() -> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    fixture
        .seed(&format!(
            r#"UPDATE workspace_tabs SET position = 1, focused_pane_id = '{SECOND}'
                    WHERE id = '{TAB}';
                INSERT INTO workspace_tabs (id, workspace_id, ref, project_id, position, layout)
                VALUES ('{SIBLING_TAB}', '{HOME}', 2, '{PROJECT}', 0,
                        '{{"kind":"pane","pane_id":"{SIBLING_PANE}"}}');
                INSERT INTO workspace_panes (id, tab_id, ref, owns_terminal)
                VALUES ('{SIBLING_PANE}', '{SIBLING_TAB}', 1, true);
                UPDATE workspace_panes SET ref = 3, label = 'Shell' WHERE id = '{FIRST}';
                UPDATE workspaces SET focused_tab_id = '{TAB}', focused_project_id = '{PROJECT}'
                    WHERE id = '{HOME}';"#,
        ))
        .await?;

    let machine_id = LOCAL_MACHINE.parse()?;
    let workspace_id = HOME.parse()?;
    let snapshot = read(&fixture.pool, machine_id, workspace_id)
        .await
        .expect("an admitted local workspace projects its rows");
    assert_eq!(snapshot.workspace.id, workspace_id);
    assert_eq!(snapshot.workspace.machine_id, machine_id);
    assert_eq!(
        snapshot.workspace.focused_project_id,
        Some(PROJECT.parse()?)
    );
    assert_eq!(snapshot.workspace.focused_tab_id, Some(TAB.parse()?));
    assert_eq!(
        snapshot.tabs.iter().map(|tab| tab.id).collect::<Vec<_>>(),
        [SIBLING_TAB.parse::<Uuid>()?, TAB.parse()?]
    );
    assert_eq!(snapshot.tabs[0].title, None);
    assert_eq!(snapshot.tabs[0].focused_pane_id, None);
    assert_eq!(snapshot.tabs[1].focused_pane_id, Some(SECOND.parse()?));
    assert_eq!(
        snapshot
            .panes
            .iter()
            .map(|pane| pane.id)
            .collect::<Vec<_>>(),
        [
            SIBLING_PANE.parse::<Uuid>()?,
            SECOND.parse()?,
            FIRST.parse()?
        ]
    );
    assert_eq!(snapshot.panes[0].tab_id, snapshot.tabs[0].id);
    assert!(snapshot.panes[0].owns_terminal);
    assert_eq!(snapshot.panes[0].terminal_id, None);
    assert_eq!(snapshot.panes[0].label, None);
    assert_eq!(snapshot.panes[2].tab_id, snapshot.tabs[1].id);
    assert!(!snapshot.panes[2].owns_terminal);
    assert_eq!(
        snapshot.panes[2].terminal_id,
        Some("a3110000-0000-4000-8000-000000000016".parse()?)
    );
    assert_eq!(snapshot.panes[2].label.as_deref(), Some("Shell"));
    Ok(())
}

#[tokio::test]
async fn workspace_snapshot_preserves_empty_local_workspace() -> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    let workspace_id = DESTINATION.parse()?;
    let snapshot = read(&fixture.pool, LOCAL_MACHINE.parse()?, workspace_id)
        .await
        .expect("an admitted empty workspace still projects its header");
    assert_eq!(snapshot.workspace.id, workspace_id);
    assert_eq!(snapshot.workspace.focused_tab_id, None);
    assert!(snapshot.tabs.is_empty());
    assert!(snapshot.panes.is_empty());
    Ok(())
}

#[tokio::test]
async fn workspace_snapshot_refuses_foreign_and_missing_workspace() -> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    let machine_id = LOCAL_MACHINE.parse()?;
    for workspace_id in [FOREIGN.parse()?, Uuid::nil()] {
        let result = read(&fixture.pool, machine_id, workspace_id).await;
        assert!(
            matches!(result, Err(Error::NotFound(_))),
            "workspace {workspace_id} must be reported as not found: {result:?}"
        );
    }
    Ok(())
}
