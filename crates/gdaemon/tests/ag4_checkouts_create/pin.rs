//! The code-index pin of the production effects, through a stand-in `gcode`.

use anyhow::{Context, Result};
use serde_json::json;

use super::native::{created, expected_marker, marker, open, open_with_pin, pin_log};
use super::world::{CALLER_TIP, PROJECT, api_key, refusal};

/// With code indexing on, its default, an MCP create pins the new checkout.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_create_pins_the_new_checkout() -> Result<()> {
    let fixture = open().await?;
    let checkout = created(&fixture, &json!({"branch_name": "seat"})).await?;
    assert_eq!(
        pin_log(&fixture),
        Some(format!("pin\n--quiet\n--project\n{}\n", checkout.display()))
    );
    Ok(())
}

/// With code indexing off a create succeeds and `gcode` never runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn create_skips_the_pin_when_indexing_is_off() -> Result<()> {
    let fixture = open().await?;
    fixture
        .execute(
            "INSERT INTO config_store(key, value) VALUES ('code_index.enabled', 'false')",
            &[],
        )
        .await?;
    let checkout = created(&fixture, &json!({"branch_name": "seat"})).await?;
    assert!(checkout.join(".git").exists());
    assert_eq!(pin_log(&fixture), None);
    Ok(())
}

/// A failing pin rolls the create back. The answer carries the exit code and nothing
/// `gcode` printed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_pin_rolls_back_without_child_output() -> Result<()> {
    let fixture =
        open_with_pin("echo 'printed-on-stdout'; echo 'printed-on-stderr' >&2; exit 3").await?;
    let before = fixture.snapshot().await?;
    let answer = fixture.create(&json!({"branch_name": "seat"})).await;
    assert_eq!(
        answer,
        refusal(
            "Failed to pin code index: gcode pin exited 3",
            "code_index_pin_failed"
        )
    );
    assert!(pin_log(&fixture).is_some(), "the pin ran");
    assert!(!fixture.default_path("seat").exists());
    assert_eq!(fixture.branch_tip("seat")?, None);
    assert_eq!(fixture.snapshot().await?, before);
    Ok(())
}

/// An HTTP create writes the marker and never pins.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_create_never_pins() -> Result<()> {
    let fixture = open().await?;
    let answer = fixture
        .http(
            api_key(),
            &json!({
                "project_id": PROJECT,
                "branch_name": "seat",
                "workspace_role": "client",
            }),
        )
        .await?;
    fixture
        .created_id()
        .await?
        .with_context(|| format!("no worktree row: {answer}"))?;
    let checkout = fixture.default_path("seat");
    assert_eq!(marker(&checkout)?, expected_marker(&fixture, CALLER_TIP));
    assert_eq!(pin_log(&fixture), None);
    Ok(())
}
