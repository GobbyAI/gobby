use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

#[path = "v1b_provider_hook_links.rs"]
mod links;

const PROVIDER_TIMEOUT: u64 = 73;
const AGY_TOOL_TIMEOUT: u64 = 303;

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

    fn installed() -> Result<Self> {
        let fixture = Self::new()?;
        let state = fixture.root.path().join("state");
        let bootstrap = state.join("bootstrap.yaml");
        fs::write(&bootstrap, "mode: standalone\n")?;
        fs::set_permissions(bootstrap, fs::Permissions::from_mode(0o600))?;
        fs::create_dir(state.join("bin"))?;
        let gdaemon = state.join("bin/gdaemon");
        // The one-shot gets effective provider settings from the hub in production.
        // This stand-in only emits the two settings and rejects any other invocation.
        fs::write(
            &gdaemon,
            format!(
                "#!/bin/sh\n[ \"$#\" = 1 ] && [ \"$1\" = provider-hook-settings ] || exit 64\n\
                 printf '%s\\n' '{{\"provider_timeout\":{PROVIDER_TIMEOUT},\"hold_answer_margin_seconds\":1.25}}'\n"
            ),
        )?;
        fs::set_permissions(gdaemon, fs::Permissions::from_mode(0o700))?;
        Ok(fixture)
    }

    fn write(&self, relative: &str, content: impl AsRef<[u8]>) -> Result<PathBuf> {
        let path = self.home().join(relative);
        fs::create_dir_all(path.parent().expect("fixture path has a parent"))?;
        fs::write(&path, content)?;
        Ok(path)
    }

    async fn run(&self, args: &[&str], input: &str) -> Result<Output> {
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

        let mut command = Command::new(&self.binary);
        command
            .args(args)
            .current_dir(project)
            .env_clear()
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("GOBBY_HOME", &state)
            .env("GOBBY_NATIVE_BIN_DIR", state.join("bin"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        ensure!(
            command
                .as_std()
                .get_envs()
                .any(|(name, value)| name == "HOME" && value == Some(home.as_os_str())),
            "child HOME must be the test fixture"
        );
        tokio::time::timeout(Duration::from_secs(30), async {
            let mut child = command.spawn()?;
            let mut stdin = child.stdin.take().expect("piped fixture input");
            stdin.write_all(input.as_bytes()).await?;
            drop(stdin);
            child.wait_with_output().await.map_err(anyhow::Error::from)
        })
        .await?
    }

    async fn install(&self, provider: &str) -> Result<()> {
        let output = self
            .run(&["install", provider, "--no-interactive"], "")
            .await?;
        assert_eq!(output.status.code(), Some(0), "install {provider}");
        Ok(())
    }

    async fn uninstall(&self, provider: &str) -> Result<()> {
        let output = self.run(&["uninstall", provider, "--yes"], "").await?;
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

async fn assert_shared_hooks_round_trip(
    fixture: &Fixture,
    provider: &str,
    path: &Path,
    event: &str,
    user_hook: &Value,
) -> Result<()> {
    fixture.install(provider).await?;
    let installed = read_settings(path)?;
    let groups = installed.pointer(event).expect("hook event present");
    assert_owned_command(grouped_handlers(groups), provider);
    assert!(grouped_handlers(groups).any(|handler| handler["command"] == "user-hook"));
    fixture.install(provider).await?;
    assert_eq!(
        read_settings(path)?,
        installed,
        "reinstall changed settings"
    );
    fixture.uninstall(provider).await?;
    assert_eq!(read_settings(path)?.pointer(event), Some(user_hook));
    assert!(!fs::read_to_string(path)?.contains("--gobby-owned"));
    Ok(())
}

#[tokio::test]
async fn claude_preserves_user_hooks_and_declined_removal() -> Result<()> {
    let fixture = Fixture::installed()?;
    let hook = json!([{ "hooks": [{ "type": "command", "command": "user-hook" }] }]);
    let path = fixture.write(
        ".claude/settings.json",
        json!({"userSetting": true, "hooks": {"SessionStart": hook}}).to_string(),
    )?;
    fixture.install("claude").await?;
    let before_decline = fs::read(&path)?;
    let decline = fixture.run(&["uninstall", "claude"], "n\n").await?;
    assert!(decline.status.code().is_some_and(|code| code != 0));
    assert_eq!(fs::read(&path)?, before_decline);
    assert_shared_hooks_round_trip(&fixture, "claude", &path, "/hooks/SessionStart", &hook).await?;
    assert_eq!(read_settings(&path)?["userSetting"], true);
    Ok(())
}

#[tokio::test]
async fn codex_enables_native_hooks_without_changing_the_users_mcp_entry() -> Result<()> {
    let fixture = Fixture::installed()?;
    let hook = json!([{ "hooks": [{ "type": "command", "command": "user-hook" }] }]);
    let hooks = fixture.write(
        ".codex/hooks.json",
        json!({"hooks": {"SessionStart": hook}}).to_string(),
    )?;
    let config = fixture.write(
        ".codex/config.toml",
        "[mcp_servers.custom]\ncommand = 'user-tool'\n",
    )?;
    fixture.install("codex").await?;
    let installed: toml::Value = toml::from_str(&fs::read_to_string(&config)?)?;
    assert_eq!(installed["features"]["hooks"].as_bool(), Some(true));
    assert_codex_trust_entry(&hooks, &installed)?;
    let settings = read_settings(&hooks)?;
    for event in ["Interrupt", "SessionEnd"] {
        let handlers: Vec<_> = grouped_handlers(&settings["hooks"][event]).collect();
        assert!(!handlers.is_empty(), "missing Codex {event} handlers");
        assert!(
            handlers
                .iter()
                .all(|handler| handler["timeout"].as_u64() == Some(3)),
            "Codex {event} must keep the three-second shutdown timeout"
        );
    }
    assert_eq!(
        installed["mcp_servers"]["custom"]["command"].as_str(),
        Some("user-tool")
    );
    assert_shared_hooks_round_trip(&fixture, "codex", &hooks, "/hooks/SessionStart", &hook).await?;
    let removed: toml::Value = toml::from_str(&fs::read_to_string(&config)?)?;
    assert_eq!(removed["mcp_servers"], installed["mcp_servers"]);
    Ok(())
}

#[tokio::test]
async fn codex_preserves_unusable_hook_files_before_installing_fresh() -> Result<()> {
    for original in [b"{broken".as_slice(), b"[]".as_slice()] {
        let fixture = Fixture::installed()?;
        let hooks = fixture.write(".codex/hooks.json", original)?;
        fixture.install("codex").await?;

        let settings = read_settings(&hooks)?;
        assert_owned_command(
            grouped_handlers(&settings["hooks"]["SessionStart"]),
            "codex",
        );
        let codex_dir = hooks.parent().context("fixture Codex directory")?;
        let mut preserved = Vec::new();
        for entry in fs::read_dir(codex_dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with("hooks.json.") && name.ends_with(".corrupt") {
                preserved.push(fs::read(entry.path())?);
            }
        }
        assert_eq!(preserved, [original.to_vec()]);
    }
    Ok(())
}

#[tokio::test]
async fn codex_removes_only_stale_generated_hook_trust() -> Result<()> {
    let fixture = Fixture::installed()?;
    let existing = fixture.write(".gobby/worktrees/kept/.codex/hooks.json", "{}")?;
    let worktrees = fixture.home().canonicalize()?.join(".gobby/worktrees");
    let deleted = worktrees.join("deleted/.codex/hooks.json");
    let stale_key = format!("{}:session_start:0:0", deleted.display());
    let unknown_key = format!("{}:custom_event:0:0", deleted.display());
    let existing_key = format!("{}:session_start:0:0", existing.canonicalize()?.display());
    let mut config = String::new();
    for key in [&stale_key, &unknown_key, &existing_key] {
        use std::fmt::Write as _;
        writeln!(
            config,
            "[hooks.state.{}]\ntrusted_hash = 'sha256:fixture'",
            serde_json::to_string(key)?
        )?;
    }
    let config_file = fixture.write(".codex/config.toml", config)?;

    fixture.install("codex").await?;

    let installed: toml::Value = toml::from_str(&fs::read_to_string(config_file)?)?;
    let state = installed["hooks"]["state"]
        .as_table()
        .context("Codex hook state")?;
    assert!(!state.contains_key(&stale_key));
    assert_eq!(
        state[&unknown_key]["trusted_hash"].as_str(),
        Some("sha256:fixture")
    );
    assert_eq!(
        state[&existing_key]["trusted_hash"].as_str(),
        Some("sha256:fixture")
    );
    Ok(())
}

fn assert_codex_trust_entry(hooks: &Path, config: &toml::Value) -> Result<()> {
    let settings = read_settings(hooks)?;
    let groups = settings["hooks"]["SessionStart"]
        .as_array()
        .expect("Codex session-start groups");
    for (group_index, group) in groups.iter().enumerate() {
        let handlers = group["hooks"].as_array().expect("Codex hook handlers");
        for (handler_index, handler) in handlers.iter().enumerate() {
            let Some(command) = handler["command"].as_str() else {
                continue;
            };
            if !command.contains("--gobby-owned --cli=codex") {
                continue;
            }
            assert_eq!(handler["timeout"].as_u64(), Some(PROVIDER_TIMEOUT));
            let command = command.split_whitespace().collect::<Vec<_>>().join(" ");
            let identity = json!({
                "event_name": "session_start",
                "hooks": [{
                    "async": false,
                    "command": command,
                    "timeout": PROVIDER_TIMEOUT,
                    "type": "command"
                }]
            });
            let expected = format!(
                "sha256:{:x}",
                Sha256::digest(serde_json::to_vec(&identity)?)
            );
            let key = format!(
                "{}:session_start:{group_index}:{handler_index}",
                hooks.canonicalize()?.display()
            );
            assert_eq!(
                config["hooks"]["state"][key.as_str()]["trusted_hash"].as_str(),
                Some(expected.as_str())
            );
            return Ok(());
        }
    }
    anyhow::bail!("missing owned Codex session-start hook")
}

#[tokio::test]
async fn droid_keeps_the_flat_hooks_format_and_user_group() -> Result<()> {
    let fixture = Fixture::installed()?;
    let hook = json!([{"matcher": "*", "hooks": [{"type": "command", "command": "user-hook"}]}]);
    let path = fixture.write(
        ".factory/hooks.json",
        json!({"PreToolUse": hook}).to_string(),
    )?;
    assert_shared_hooks_round_trip(&fixture, "droid", &path, "/PreToolUse", &hook).await?;
    assert!(read_settings(&path)?.get("hooks").is_none());
    Ok(())
}

#[tokio::test]
async fn grok_uses_its_own_hook_file_and_disables_claude_hook_compatibility() -> Result<()> {
    let fixture = Fixture::installed()?;
    let sibling = fixture.write(".grok/hooks/user.json", b"{}\n")?;
    let config = fixture.write(".grok/config.toml", "[compat.claude]\nhooks = true\n")?;
    fixture.install("grok").await?;
    let path = fixture.home().join(".grok/hooks/gobby.json");
    let installed = read_settings(&path)?;
    assert_owned_command(
        grouped_handlers(&installed["hooks"]["SessionStart"]),
        "grok",
    );
    let config: toml::Value = toml::from_str(&fs::read_to_string(config)?)?;
    assert_eq!(config["compat"]["claude"]["hooks"].as_bool(), Some(false));
    fixture.install("grok").await?;
    assert_eq!(read_settings(&path)?, installed);
    fixture.uninstall("grok").await?;
    assert!(!path.try_exists()?);
    assert_eq!(fs::read(sibling)?, b"{}\n");
    Ok(())
}

#[tokio::test]
async fn agy_preserves_unrelated_named_hook_maps() -> Result<()> {
    let fixture = Fixture::installed()?;
    let user_hooks = json!({"custom": {"SessionStart": [{"command": "user-hook"}]}});
    let path = fixture.write(".gemini/config/hooks.json", user_hooks.to_string())?;
    fixture.install("agy").await?;
    let installed = read_settings(&path)?;
    let handlers = installed["gobby"]["SessionStart"]
        .as_array()
        .expect("AGY handlers");
    assert_owned_command(handlers.iter(), "agy");
    assert_eq!(handlers[0]["timeout"].as_u64(), Some(PROVIDER_TIMEOUT));
    assert_eq!(
        installed["gobby"]["PreToolUse"][0]["hooks"][0]["timeout"].as_u64(),
        Some(AGY_TOOL_TIMEOUT)
    );
    assert_eq!(installed["custom"], user_hooks["custom"]);
    fixture.install("agy").await?;
    assert_eq!(read_settings(&path)?, installed);
    fixture.uninstall("agy").await?;
    assert_eq!(read_settings(&path)?, user_hooks);
    Ok(())
}

#[tokio::test]
async fn component_install_requires_a_bootstrap_and_managed_daemon() -> Result<()> {
    let fixture = Fixture::new()?;
    let output = fixture
        .run(&["install", "claude", "--no-interactive"], "")
        .await?;
    assert_eq!(output.status.code(), Some(2));
    assert!(std::str::from_utf8(&output.stderr)?
        .contains("Gobby is not installed; run `gobby install` first."));
    assert!(fs::read_dir(fixture.home())?.next().is_none());
    Ok(())
}
