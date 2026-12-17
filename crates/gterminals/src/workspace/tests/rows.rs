use anyhow::Result;
use serde_json::json;
use uuid::Uuid;

use super::{FIRST, Fixture, HOME, LOCAL_MACHINE, PROJECT, SECOND, TAB, THIRD};
use crate::workspace::{
    layout::Axis,
    model::Error,
    repository::{self, rows},
};

#[tokio::test]
async fn project_default_is_idempotent_and_scoped_to_machine_and_project() -> Result<()> {
    let fixture = Fixture::new().await?;
    let pool = &fixture.pool;
    let machine = LOCAL_MACHINE.parse()?;
    let project = PROJECT.parse()?;
    let (unscoped, _) = repository::create(pool, machine, Some("Synthetic project")).await?;
    let (first, second) = tokio::join!(
        rows::ensure_project_default(pool, machine, project),
        rows::ensure_project_default(pool, machine, project),
    );
    assert!(
        first.is_ok(),
        "project default should be created: {first:?}"
    );
    let (first, first_created) = first?;
    let (second, second_created) = second?;
    assert_eq!(first.id, second.id);
    assert_ne!(first_created, second_created);
    assert_ne!(first.id, unscoped.id);
    assert_eq!(first.default_project_id, Some(project));
    assert_eq!(first.name, "Synthetic project 2");
    assert_eq!(first.machine_id, machine);
    let other_machine = "21000000-0000-4000-8000-000000000003".parse()?;
    let (other, created) = rows::ensure_project_default(pool, other_machine, project).await?;
    assert!(created);
    assert_eq!(other.machine_id, other_machine);
    assert_ne!(other.id, first.id);
    assert_eq!(other.name, "Synthetic project");
    fixture.seed("INSERT INTO projects (id, name) VALUES ('00000000-0000-0000-0000-0000000000c7', 'default')").await?;
    let (scoped, _) = rows::ensure_project_default(pool, machine, Uuid::from_u128(199)).await?;
    let before = fixture.snapshot().await?;
    let rename = rows::rename_workspace(pool, scoped.id, " default ").await;
    assert!(matches!(rename, Err(Error::InvalidOp(_))));
    assert_eq!(fixture.snapshot().await?, before);
    let (node_default, created) = repository::create(pool, machine, None).await?;
    assert_eq!(scoped.name, "default 2");
    assert!(created);
    assert_eq!(node_default.name, "default");
    assert_eq!(node_default.default_project_id, None);
    let before = fixture.snapshot().await?;
    let missing = rows::ensure_project_default(pool, machine, Uuid::from_u128(99)).await;
    assert!(matches!(missing, Err(Error::NotFound(_))));
    assert_eq!(fixture.snapshot().await?, before);
    Ok(())
}

#[tokio::test]
async fn workspace_rename_preserves_identity_and_refuses_invalid_or_taken_names() -> Result<()> {
    let fixture = Fixture::new().await?;
    let workspace = HOME.parse()?;
    let renamed = rows::rename_workspace(&fixture.pool, workspace, "  Lab North  ").await;
    assert!(renamed.is_ok(), "workspace should be renamed: {renamed:?}");
    let renamed = renamed?;
    assert_eq!(renamed.name, "Lab North");
    assert_eq!(renamed.id, workspace);
    assert_eq!(renamed.reference, 21);

    let before = fixture.snapshot().await?;
    for name in ["", "2:21", HOME, "second-workspace"] {
        let result = rows::rename_workspace(&fixture.pool, workspace, name).await;
        assert!(
            matches!(result, Err(Error::InvalidOp(_))),
            "{name}: {result:?}"
        );
    }
    assert_eq!(fixture.snapshot().await?, before);
    Ok(())
}

#[tokio::test]
async fn tab_rename_truncates_on_a_utf8_boundary_and_clears_null_title() -> Result<()> {
    let fixture = Fixture::new().await?;
    let tab = TAB.parse()?;
    let prefix = "a".repeat(1023);
    let title = format!("{prefix}é");
    let renamed = rows::rename_tab(&fixture.pool, tab, Some(&title)).await;
    assert!(renamed.is_ok(), "tab should be renamed: {renamed:?}");
    assert_eq!(renamed?.title.as_deref(), Some(prefix.as_str()));
    let cleared = rows::rename_tab(&fixture.pool, tab, None).await?;
    assert_eq!(cleared.title, None);
    assert_eq!(cleared.id, tab);
    Ok(())
}

#[tokio::test]
async fn pane_rename_normalizes_a_bare_label_and_clears_an_empty_label() -> Result<()> {
    let fixture = Fixture::new().await?;
    let pane = FIRST.parse()?;
    let renamed =
        rows::rename_pane(&fixture.pool, pane, Some(" géant-2#42: A\r\nB\u{200b}\tC ")).await;
    assert!(renamed.is_ok(), "pane should be renamed: {renamed:?}");
    assert_eq!(renamed?.label.as_deref(), Some("A B C"));
    let cleared = rows::rename_pane(&fixture.pool, pane, Some(" #7: \u{200b} ")).await?;
    assert_eq!(cleared.label, None);
    assert_eq!(cleared.id, pane);
    Ok(())
}

#[tokio::test]
async fn pane_resize_changes_only_the_immediate_split_and_rejects_invalid_ratios() -> Result<()> {
    let fixture = Fixture::new().await?;
    let pool = &fixture.pool;
    let pane = THIRD.parse()?;
    let target_tab = TAB.parse()?;
    let project = PROJECT.parse()?;
    repository::create_tab(pool, HOME.parse()?, pane, project).await?;
    repository::move_pane(
        pool,
        pane,
        target_tab,
        Some(SECOND.parse()?),
        Axis::Horizontal,
        None,
    )
    .await?;
    let resized = rows::resize_pane(pool, pane, 0.75).await;
    assert!(
        resized.is_ok(),
        "the pane's split should resize: {resized:?}"
    );
    assert_eq!(
        serde_json::to_value(resized?.layout)?,
        json!({"kind":"split", "axis":"vertical", "ratio":0.2, "children":[
            {"kind":"pane", "pane_id":FIRST},
            {"kind":"split", "axis":"horizontal", "ratio":0.75, "children":[
                {"kind":"pane", "pane_id":SECOND}, {"kind":"pane", "pane_id":THIRD}
            ]}
        ]})
    );
    let before = fixture.snapshot().await?;
    for ratio in [0.0, 1.0, f64::NAN] {
        let result = rows::resize_pane(pool, pane, ratio).await;
        assert!(
            matches!(result, Err(Error::InvalidOp(_))),
            "{ratio}: {result:?}"
        );
    }
    assert_eq!(fixture.snapshot().await?, before);
    Ok(())
}
