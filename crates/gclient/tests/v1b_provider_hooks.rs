use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command as ProcessCommand, Output};
use std::time::Duration;

use anyhow::{ensure, Result};
use assert_cmd::Command;
use serde_json::{json, Value};

struct Fixture {
    root: tempfile::TempDir,
    binary: PathBuf,
}

impl Fixture {
    fn new() -> Result<Self> {
        let root = tempfile::tempdir()?;
        let binary = root
            .path()
            .join(format!("gobby{}", std::env::consts::EXE_SUFFIX));
        fs::copy(env!("CARGO_BIN_EXE_gclient"), &binary)?;
        fs::create_dir(root.path().join("home"))?;
        fs::create_dir(root.path().join("project"))?;
        fs::create_dir(root.path().join("state"))?;
        Ok(Self { root, binary })
    }

    fn home(&self) -> PathBuf {
        self.root.path().join("home")
    }

    fn write(&self, relative: &str, content: impl AsRef<[u8]>) -> Result<PathBuf> {
        let path = self.home().join(relative);
        fs::create_dir_all(path.parent().expect("fixture path has a parent"))?;
        fs::write(&path, content)?;
        Ok(path)
    }

    fn run(&self, args: &[&str], input: &str) -> Result<Output> {
        let root = self.root.path().canonicalize()?;
        let home = self.home().canonicalize()?;
        let project = root.join("project");
        let state = root.join("state");
        ensure!(home == root.join("home"), "HOME escaped the test fixture");
        ensure!(
            project.canonicalize()? == project,
            "project escaped the test fixture"
        );
        ensure!(
            state.canonicalize()? == state,
            "state escaped the test fixture"
        );

        let mut command = ProcessCommand::new(&self.binary);
        command
            .args(args)
            .current_dir(project)
            .env_clear()
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("GOBBY_HOME", &state)
            .env("GOBBY_NATIVE_BIN_DIR", state.join("bin"));
        ensure!(
            command
                .get_envs()
                .any(|(name, value)| name == "HOME" && value == Some(home.as_os_str())),
            "child HOME must be the test fixture"
        );
        Ok(Command::from_std(command)
            .write_stdin(input)
            .timeout(Duration::from_secs(30))
            .output()?)
    }

    fn install(&self, provider: &str) -> Result<()> {
        let output = self.run(&["install", provider, "--no-interactive"], "")?;
        assert_eq!(output.status.code(), Some(0), "install {provider}");
        Ok(())
    }

    fn uninstall(&self, provider: &str) -> Result<()> {
        let output = self.run(&["uninstall", provider, "--yes"], "")?;
        assert_eq!(output.status.code(), Some(0), "uninstall {provider}");
        Ok(())
    }
}

fn read_settings(path: &Path) -> Result<Value> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

fn assert_owned_command<'a>(mut handlers: impl Iterator<Item = &'a Value>, provider: &str) {
    let marker = format!("--gobby-owned --cli={provider}");
    assert!(
        handlers.any(|handler| handler["command"]
            .as_str()
            .is_some_and(|command| { command.contains("ghook") && command.contains(&marker) })),
        "missing owned native hook for {provider}"
    );
}

fn grouped_handlers(event: &Value) -> impl Iterator<Item = &Value> {
    event
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|group| group["hooks"].as_array().into_iter().flatten())
}

fn assert_shared_hooks_round_trip(
    fixture: &Fixture,
    provider: &str,
    path: &Path,
    event: &str,
    user_hook: &Value,
) -> Result<()> {
    fixture.install(provider)?;
    let installed = read_settings(path)?;
    let groups = installed.pointer(event).expect("hook event present");
    assert_owned_command(grouped_handlers(groups), provider);
    assert!(grouped_handlers(groups).any(|handler| handler["command"] == "user-hook"));
    fixture.install(provider)?;
    assert_eq!(
        read_settings(path)?,
        installed,
        "reinstall changed settings"
    );
    fixture.uninstall(provider)?;
    assert_eq!(read_settings(path)?.pointer(event), Some(user_hook));
    assert!(!fs::read_to_string(path)?.contains("--gobby-owned"));
    Ok(())
}

#[test]
fn claude_preserves_user_hooks_and_declined_removal() -> Result<()> {
    let fixture = Fixture::new()?;
    let hook = json!([{ "hooks": [{ "type": "command", "command": "user-hook" }] }]);
    let path = fixture.write(
        ".claude/settings.json",
        json!({"userSetting": true, "hooks": {"SessionStart": hook}}).to_string(),
    )?;
    fixture.install("claude")?;
    let before_decline = fs::read(&path)?;
    let decline = fixture.run(&["uninstall", "claude"], "n\n")?;
    assert!(decline.status.code().is_some_and(|code| code != 0));
    assert_eq!(fs::read(&path)?, before_decline);
    assert_shared_hooks_round_trip(&fixture, "claude", &path, "/hooks/SessionStart", &hook)?;
    assert_eq!(read_settings(&path)?["userSetting"], true);
    Ok(())
}

#[test]
fn codex_enables_native_hooks_without_changing_the_users_mcp_entry() -> Result<()> {
    let fixture = Fixture::new()?;
    let hook = json!([{ "hooks": [{ "type": "command", "command": "user-hook" }] }]);
    let hooks = fixture.write(
        ".codex/hooks.json",
        json!({"hooks": {"SessionStart": hook}}).to_string(),
    )?;
    let config = fixture.write(
        ".codex/config.toml",
        "[mcp_servers.custom]\ncommand = 'user-tool'\n",
    )?;
    fixture.install("codex")?;
    let installed: toml::Value = toml::from_str(&fs::read_to_string(&config)?)?;
    assert_eq!(installed["features"]["hooks"].as_bool(), Some(true));
    assert_eq!(
        installed["mcp_servers"]["custom"]["command"].as_str(),
        Some("user-tool")
    );
    assert_shared_hooks_round_trip(&fixture, "codex", &hooks, "/hooks/SessionStart", &hook)?;
    let removed: toml::Value = toml::from_str(&fs::read_to_string(&config)?)?;
    assert_eq!(removed["mcp_servers"], installed["mcp_servers"]);
    Ok(())
}

#[test]
fn droid_keeps_the_flat_hooks_format_and_user_group() -> Result<()> {
    let fixture = Fixture::new()?;
    let hook = json!([{"matcher": "*", "hooks": [{"type": "command", "command": "user-hook"}]}]);
    let path = fixture.write(
        ".factory/hooks.json",
        json!({"PreToolUse": hook}).to_string(),
    )?;
    assert_shared_hooks_round_trip(&fixture, "droid", &path, "/PreToolUse", &hook)?;
    assert!(read_settings(&path)?.get("hooks").is_none());
    Ok(())
}

#[test]
fn grok_uses_its_own_hook_file_and_disables_claude_hook_compatibility() -> Result<()> {
    let fixture = Fixture::new()?;
    let sibling = fixture.write(".grok/hooks/user.json", b"{}\n")?;
    let config = fixture.write(".grok/config.toml", "[compat.claude]\nhooks = true\n")?;
    fixture.install("grok")?;
    let path = fixture.home().join(".grok/hooks/gobby.json");
    let installed = read_settings(&path)?;
    assert_owned_command(
        grouped_handlers(&installed["hooks"]["SessionStart"]),
        "grok",
    );
    let config: toml::Value = toml::from_str(&fs::read_to_string(config)?)?;
    assert_eq!(config["compat"]["claude"]["hooks"].as_bool(), Some(false));
    fixture.install("grok")?;
    assert_eq!(read_settings(&path)?, installed);
    fixture.uninstall("grok")?;
    assert!(!path.try_exists()?);
    assert_eq!(fs::read(sibling)?, b"{}\n");
    Ok(())
}

#[test]
fn agy_preserves_unrelated_named_hook_maps() -> Result<()> {
    let fixture = Fixture::new()?;
    let user_hooks = json!({"custom": {"SessionStart": [{"command": "user-hook"}]}});
    let path = fixture.write(".gemini/config/hooks.json", user_hooks.to_string())?;
    fixture.install("agy")?;
    let installed = read_settings(&path)?;
    let handlers = installed["gobby"]["SessionStart"]
        .as_array()
        .expect("AGY handlers");
    assert_owned_command(handlers.iter(), "agy");
    assert_eq!(installed["custom"], user_hooks["custom"]);
    fixture.install("agy")?;
    assert_eq!(read_settings(&path)?, installed);
    fixture.uninstall("agy")?;
    assert_eq!(read_settings(&path)?, user_hooks);
    Ok(())
}
