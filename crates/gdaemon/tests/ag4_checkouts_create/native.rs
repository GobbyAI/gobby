//! Shared helpers for the production `CreateEffects` tests: a fixture with a stand-in
//! `gcode`, branches holding chosen tree entries, and the created and refused outcomes.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use gobby_core::version_pins::MANAGED_BIN_VERSION_PINS;
use serde_json::{Value, json};

use super::world::{Fixture, PROJECT, Setup, git, refusal};

/// A fixture with the production effects and a `gcode` whose pin succeeds.
pub(super) async fn open() -> Result<Fixture> {
    open_with_pin("exit 0").await
}

/// A fixture with the production effects. Its stand-in `<home>/bin/gcode` reports the managed
/// version; any other call records its arguments, one per line, in `pin.log` beside it and
/// runs `pin_body`. It is always written, so no test reaches a `gcode` on `PATH`.
pub(super) async fn open_with_pin(pin_body: &str) -> Result<Fixture> {
    let fixture = Fixture::open(Setup {
        native: true,
        ..Setup::default()
    })
    .await?;
    let version = MANAGED_BIN_VERSION_PINS
        .iter()
        .find(|pin| pin.name == "gcode")
        .context("gcode has a managed pin")?
        .version;
    let bin = fixture.home.join("bin");
    std::fs::create_dir_all(&bin)?;
    let gcode = bin.join("gcode");
    std::fs::write(
        &gcode,
        format!(
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then\necho 'gcode {version}'; exit 0\nfi\nprintf '%s\\n' \"$@\" > '{}'\n{pin_body}\n",
            bin.join("pin.log").display()
        ),
    )?;
    std::fs::set_permissions(&gcode, std::fs::Permissions::from_mode(0o755))?;
    Ok(fixture)
}

/// The arguments of the last `gcode` call other than `--version`.
pub(super) fn pin_log(fixture: &Fixture) -> Option<String> {
    std::fs::read_to_string(fixture.home.join("bin/pin.log")).ok()
}

/// Make the branch `name`, one commit past `caller`, with the tree `change` leaves.
/// Returns its tip.
pub(super) fn branch_with(
    fixture: &Fixture,
    name: &str,
    change: impl FnOnce(&Path) -> Result<()>,
) -> Result<String> {
    let stage = fixture.root.join("stage");
    let stage_text = stage.to_str().context("stage path")?;
    tokio::task::block_in_place(|| {
        git(
            &fixture.repo,
            &["worktree", "add", "--detach", stage_text, "caller"],
        )?;
        change(&stage)?;
        // The fixture's `info/exclude` lists `.gobby/`.
        git(&stage, &["add", "--all", "--force"])?;
        git(&stage, &["commit", "-m", "Branch content"])?;
        let tip = git(&stage, &["rev-parse", "HEAD"])?.trim().to_owned();
        git(&fixture.repo, &["branch", name, &tip])?;
        git(
            &fixture.repo,
            &["worktree", "remove", "--force", stage_text],
        )?;
        Ok(tip)
    })
}

/// Create a worktree that must succeed, and return its path.
pub(super) async fn created(fixture: &Fixture, arguments: &Value) -> Result<PathBuf> {
    let answer = fixture.create(arguments).await;
    anyhow::ensure!(
        answer["result"]["worktree_id"].is_string(),
        "{arguments}: expected a create, got {answer}"
    );
    Ok(PathBuf::from(
        answer["result"]["worktree_path"]
            .as_str()
            .context("worktree path")?,
    ))
}

/// The refusal of a create whose isolation marker failed.
pub(super) fn marker_refusal(checkout: &Path) -> Value {
    refusal(
        &format!(
            "Failed to write isolation marker: Failed to write isolation marker in isolated \
             environment {}",
            checkout.display()
        ),
        "isolation_marker_failed",
    )
}

/// Create the branch `seat` and require the marker refusal, no pin, and the repository and
/// rows as they were. `label` names the case.
pub(super) async fn assert_marker_refused(
    fixture: &Fixture,
    base: Option<&str>,
    label: &str,
) -> Result<()> {
    let mut arguments = json!({"branch_name": "seat"});
    if let Some(base) = base {
        arguments["base_branch"] = json!(base);
    }
    let before = fixture.snapshot().await?;
    let checkout = fixture.default_path("seat");
    let answer = fixture.create(&arguments).await;
    assert_eq!(answer, marker_refusal(&checkout), "{label}");
    assert_eq!(pin_log(fixture), None, "{label}: no pin after the marker");
    assert!(!checkout.exists(), "{label}");
    assert_eq!(fixture.branch_tip("seat")?, None, "{label}");
    assert_eq!(fixture.snapshot().await?, before, "{label}");
    Ok(())
}

/// The isolation marker of a checkout, which must be a regular file.
pub(super) fn marker(checkout: &Path) -> Result<Value> {
    let path = checkout.join(".gobby/isolation.json");
    let metadata = std::fs::symlink_metadata(&path)
        .with_context(|| format!("no isolation marker at {}", path.display()))?;
    anyhow::ensure!(
        metadata.file_type().is_file(),
        "{} is not a regular file",
        path.display()
    );
    Ok(serde_json::from_slice(&std::fs::read(&path)?)?)
}

/// The marker a create from the fixture's source checkout at `base_commit` writes.
pub(super) fn expected_marker(fixture: &Fixture, base_commit: &str) -> Value {
    json!({
        "parent_project_path": fixture.repo,
        "parent_project_id": PROJECT,
        "base_commit": base_commit,
        "ancestor_checkout_path": fixture.repo,
        "ancestor_checkout_identity": PROJECT,
    })
}
