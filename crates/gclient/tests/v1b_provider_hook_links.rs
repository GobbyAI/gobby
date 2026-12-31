use super::{read_settings, Fixture};
use anyhow::Result;
use serde_json::{json, Value};
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::symlink;
use std::path::PathBuf;

enum Removal {
    ReplaceLink,
    UpdateTarget,
}

fn linked_hook(fixture: &Fixture, relative: &str, content: &Value) -> Result<(PathBuf, PathBuf)> {
    // Both locations are disposable. The target models dotfiles outside HOME.
    let dotfiles = fixture.root.path().join("dotfiles");
    fs::create_dir(&dotfiles)?;
    let target = dotfiles.join("original.json");
    fs::write(&target, content.to_string())?;
    let file = fixture.home().join(relative);
    fs::create_dir_all(file.parent().expect("fixture hook parent"))?;
    symlink(&target, &file)?;
    Ok((file, target))
}

fn user_group() -> Value {
    json!([{ "hooks": [{ "type": "command", "command": "user-hook" }] }])
}

async fn linked_shared_hooks(
    provider: &str,
    relative: &str,
    settings: Value,
    user_entry: &str,
    removal: Removal,
) -> Result<()> {
    let fixture = Fixture::installed()?;
    let (file, first_target) = linked_hook(&fixture, relative, &settings)?;
    let first_before = fs::read(&first_target)?;
    fixture.install(provider).await?;
    assert!(!fs::symlink_metadata(&file)?.is_symlink());
    assert_eq!(fs::read(&first_target)?, first_before);
    let installed = read_settings(&file)?;
    assert_ne!(installed, settings);
    assert!(installed
        .to_string()
        .contains(&format!("--gobby-owned --cli={provider}")));

    let installed_target = first_target.with_file_name("installed.json");
    fs::rename(&file, &installed_target)?;
    symlink(&installed_target, &file)?;
    let installed_bytes = fs::read(&installed_target)?;
    fixture.uninstall(provider).await?;
    let cleaned = read_settings(&file)?;
    assert!(!cleaned.to_string().contains("--gobby-owned"));
    assert_eq!(cleaned.pointer(user_entry), settings.pointer(user_entry));
    match removal {
        Removal::ReplaceLink => {
            assert!(!fs::symlink_metadata(&file)?.is_symlink());
            assert_eq!(fs::read(&installed_target)?, installed_bytes);
        }
        Removal::UpdateTarget => {
            assert_eq!(fs::read_link(&file)?, installed_target);
            assert_eq!(read_settings(&installed_target)?, cleaned);
        }
    }
    Ok(())
}

#[tokio::test]
async fn claude_replaces_link_entries_on_install_and_removal() -> Result<()> {
    linked_shared_hooks(
        "claude",
        ".claude/settings.json",
        json!({"hooks": {"SessionStart": user_group()}}),
        "/hooks/SessionStart",
        Removal::ReplaceLink,
    )
    .await
}

#[tokio::test]
async fn codex_replaces_on_install_and_updates_the_link_target_on_removal() -> Result<()> {
    linked_shared_hooks(
        "codex",
        ".codex/hooks.json",
        json!({"hooks": {"SessionStart": user_group()}}),
        "/hooks/SessionStart",
        Removal::UpdateTarget,
    )
    .await
}

#[tokio::test]
async fn codex_unlinks_when_no_settings_remain() -> Result<()> {
    let fixture = Fixture::installed()?;
    fs::create_dir(fixture.home().join(".codex"))?;
    fixture.install("codex").await?;
    let file = fixture.home().join(".codex/hooks.json");
    let target = fixture.root.path().join("installed.json");
    fs::rename(&file, &target)?;
    symlink(&target, &file)?;
    let original = fs::read(&target)?;
    fixture.uninstall("codex").await?;
    assert!(fs::symlink_metadata(&file).is_err_and(|error| error.kind() == ErrorKind::NotFound));
    assert_eq!(fs::read(&target)?, original);
    Ok(())
}

#[tokio::test]
async fn droid_replaces_link_entries_on_install_and_removal() -> Result<()> {
    linked_shared_hooks(
        "droid",
        ".factory/hooks.json",
        json!({"PreToolUse": user_group()}),
        "/PreToolUse",
        Removal::ReplaceLink,
    )
    .await
}

#[tokio::test]
async fn agy_replaces_link_entries_on_install_and_removal() -> Result<()> {
    linked_shared_hooks(
        "agy",
        ".gemini/config/hooks.json",
        json!({"custom": {"SessionStart": [{"command": "user-hook"}]}}),
        "/custom",
        Removal::ReplaceLink,
    )
    .await
}

#[tokio::test]
async fn grok_updates_the_link_target_on_install_and_only_unlinks_on_removal() -> Result<()> {
    let fixture = Fixture::installed()?;
    let (file, target) = linked_hook(&fixture, ".grok/hooks/gobby.json", &json!({}))?;
    let sibling = fixture.write(".grok/hooks/user.json", b"{}\n")?;
    fixture.install("grok").await?;
    assert_eq!(fs::read_link(&file)?, target);
    let installed = fs::read(&target)?;
    assert!(std::str::from_utf8(&installed)?.contains("--gobby-owned --cli=grok"));
    fixture.uninstall("grok").await?;
    assert!(fs::symlink_metadata(&file).is_err_and(|error| error.kind() == ErrorKind::NotFound));
    assert_eq!(fs::read(&target)?, installed);
    assert_eq!(fs::read(&sibling)?, b"{}\n");
    Ok(())
}
