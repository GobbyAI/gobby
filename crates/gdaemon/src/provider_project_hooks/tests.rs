use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

use super::{
    InstallError, InstallPaths, install_project_hooks, install_project_hooks_from_embedded,
};

type TestResult = Result<(), Box<dyn Error>>;

struct Fixture {
    _workspace: TempDir,
    project: PathBuf,
    assets: PathBuf,
    home: PathBuf,
    router: PathBuf,
}

impl Fixture {
    fn new() -> Result<Self, Box<dyn Error>> {
        let workspace = tempfile::tempdir()?;
        let project = workspace.path().join("project");
        let assets = workspace.path().join("assets");
        let home = workspace.path().join("provider home");
        let router = assets.join("router/SKILL.md");
        fs::create_dir(&project)?;
        fs::create_dir_all(home.join("bin"))?;
        fs::create_dir_all(home.join("hooks"))?;
        fs::create_dir_all(assets.join("shared/docs"))?;
        fs::create_dir_all(assets.join("claude/commands"))?;
        fs::create_dir_all(assets.join("router"))?;
        fs::write(assets.join("shared/docs/example.md"), "Example docs")?;
        fs::write(assets.join("claude/commands/example.md"), "Example command")?;
        fs::write(&router, "---\nname: router\n---\nRouter text\n")?;
        Ok(Self {
            _workspace: workspace,
            project,
            assets,
            home,
            router,
        })
    }

    fn install(&self, provider: &str) -> Result<Vec<PathBuf>, InstallError> {
        self.install_with_router_history(provider, &[], &[])
    }

    fn install_with_router_history(
        &self,
        provider: &str,
        router_history: &[[u8; 32]],
        retired_router_names: &[&str],
    ) -> Result<Vec<PathBuf>, InstallError> {
        install_project_hooks(
            &self.project,
            provider,
            &InstallPaths {
                assets_root: &self.assets,
                bin_dir: &self.home.join("bin"),
                router_skill: Some(&self.router),
                router_history,
                retired_router_names,
            },
        )
    }
}

fn write_json(path: &Path, value: &Value) -> TestResult {
    fs::create_dir_all(path.parent().unwrap())?;
    fs::write(path, serde_json::to_vec_pretty(value)?)?;
    Ok(())
}

fn read_json(path: &Path) -> Result<Value, Box<dyn Error>> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

#[test]
fn missing_required_router_leaves_worktree_untouched() -> TestResult {
    for provider in ["claude", "droid"] {
        let fixture = Fixture::new()?;
        fs::remove_file(&fixture.router)?;

        let error = fixture.install(provider).unwrap_err();

        assert_eq!(fs::read_dir(&fixture.project)?.count(), 0, "{provider}");
        assert!(
            error
                .to_string()
                .contains(&*fixture.router.to_string_lossy()),
            "{provider}: {error}"
        );
    }
    Ok(())
}

const CARRIER: &[u8] = b"---\nname: router\n---\nRouter text\n";
const RAW_CARRIER: &[u8] = b"---\r\nname: router\r\n---\r\nRouter text\r\n";
const CARRIER_KEY: &str = "skills/router/SKILL.md";
const ASSET_CATALOG: &str = "provider-hook-assets.json";
const EMBEDDED: &[(&str, &[u8])] = &[
    (CARRIER_KEY, RAW_CARRIER),
    ("docs/example.md", b"Example docs\n"),
    (
        ASSET_CATALOG,
        br#"{
          "router": "skills/router/SKILL.md",
          "current_digests": ["ff0fa95720d1e3a1b7db425f2f982d2dec59710e2fe2950f589e82cff2e79c5f"],
          "retired": {"legacy": ["3e95c7191b23d0d4be29926d38376a564e32ae2fb72e9479a0dfa1a7a04c1b2f"]}
        }"#,
    ),
];

fn install_embedded(fixture: &Fixture, provider: &str) -> Result<Vec<PathBuf>, InstallError> {
    install_project_hooks_from_embedded(
        &fixture.project,
        provider,
        &fixture.home.join("bin"),
        EMBEDDED.iter().copied(),
    )
}

#[test]
fn embedded_content_preserves_python_project_destinations_and_bytes() -> TestResult {
    // Python claude.py:222-246, droid.py:336-344, codex.py:747-756.
    for (provider, settings_path, router) in [
        (
            "claude",
            ".claude/settings.json",
            Some(".claude/commands/router.md"),
        ),
        (
            "droid",
            ".factory/hooks.json",
            Some(".agents/skills/router/SKILL.md"),
        ),
        ("codex", ".codex/hooks.json", None),
    ] {
        let fixture = Fixture::new()?;
        let settings_path = fixture.project.join(settings_path);
        write_json(&settings_path, &json!({"userSetting": true}))?;

        let written = if provider == "codex" {
            install_project_hooks_from_embedded(
                &fixture.project,
                provider,
                &fixture.home.join("bin"),
                std::iter::empty(),
            )?
        } else {
            install_embedded(&fixture, provider)?
        };

        assert!(written.contains(&settings_path));
        let settings = read_json(&settings_path)?;
        assert_eq!(settings["userSetting"], true);
        assert!(settings.to_string().contains("provider home"));
        assert!(settings.to_string().contains("ghook"));
        if let Some(router) = router {
            let router_path = fixture.project.join(router);
            assert!(written.contains(&router_path));
            assert_eq!(fs::read(router_path)?, CARRIER);
            assert_eq!(
                fs::read(fixture.project.join(".gobby/docs/example.md"))?,
                b"Example docs\n"
            );
        } else {
            assert_eq!(written, [settings_path]);
        }
    }
    Ok(())
}

#[test]
fn embedded_missing_router_names_asset_before_writing() -> TestResult {
    let fixture = Fixture::new()?;
    let error = install_project_hooks_from_embedded(
        &fixture.project,
        "droid",
        &fixture.home.join("bin"),
        EMBEDDED
            .iter()
            .copied()
            .filter(|(key, _)| *key != CARRIER_KEY),
    )
    .unwrap_err();
    assert_eq!(fs::read_dir(&fixture.project)?.count(), 0);
    assert!(error.to_string().contains(CARRIER_KEY));
    Ok(())
}

#[test]
fn embedded_retirement_requires_digest_for_that_path() -> TestResult {
    let fixture = Fixture::new()?;
    let commands = fixture.project.join(".claude/commands");
    fs::create_dir_all(&commands)?;
    let router = commands.join("router.md");
    let retired = commands.join("legacy.md");
    fs::write(&router, b"operator router")?;
    fs::write(&retired, b"retired bundled carrier")?;

    install_embedded(&fixture, "claude")?;
    assert_eq!(fs::read(&router)?, b"operator router");
    assert_eq!(fs::read(&retired)?, b"retired bundled carrier");

    fs::write(&router, b"old bundled carrier")?;
    fs::write(&retired, b"old bundled carrier")?;
    install_embedded(&fixture, "claude")?;
    assert_eq!(fs::read(&router)?, CARRIER);
    assert_eq!(fs::read(&retired)?, b"old bundled carrier");

    fs::write(&retired, b"retired bundled carrier")?;
    install_embedded(&fixture, "claude")?;
    assert!(!retired.exists());
    Ok(())
}

#[test]
fn embedded_router_accepts_exact_raw_source_bytes() -> TestResult {
    // Python skill_install.py:20-34, 81-84.
    let fixture = Fixture::new()?;
    let router = fixture.project.join(".claude/commands/router.md");
    fs::create_dir_all(router.parent().unwrap())?;
    fs::write(&router, RAW_CARRIER)?;

    install_embedded(&fixture, "claude")?;

    assert_eq!(fs::read(router)?, CARRIER);
    Ok(())
}

#[cfg(unix)]
#[test]
fn embedded_install_refuses_named_escaping_links() -> TestResult {
    use std::os::unix::fs::symlink;

    for relative in [".claude", ".claude/settings.json"] {
        let fixture = Fixture::new()?;
        let source = fixture.home.join("user-config");
        let link = fixture.project.join(relative);
        if relative == ".claude" {
            fs::create_dir(&source)?;
        } else {
            fs::create_dir(fixture.project.join(".claude"))?;
            fs::write(&source, b"operator settings")?;
        }
        symlink(&source, &link)?;

        let error = install_embedded(&fixture, "claude").unwrap_err();
        assert!(error.to_string().contains(relative));
        assert!(fs::symlink_metadata(&link)?.is_symlink());
        if source.is_file() {
            assert_eq!(fs::read(&source)?, b"operator settings");
        } else {
            assert_eq!(fs::read_dir(&source)?.count(), 0);
        }
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn embedded_install_preserves_linked_router_and_its_target() -> TestResult {
    let fixture = Fixture::new()?;
    let target = fixture.home.join("user-router.md");
    let router = fixture.project.join(".claude/commands/router.md");
    fs::create_dir_all(router.parent().unwrap())?;
    fs::write(&target, b"operator router")?;
    std::os::unix::fs::symlink(&target, &router)?;

    let written = install_embedded(&fixture, "claude")?;

    assert!(!written.contains(&router));
    assert_eq!(fs::read_link(router)?, target);
    assert_eq!(fs::read(target)?, b"operator router");
    Ok(())
}

#[cfg(unix)]
#[test]
fn embedded_droid_preserves_linked_current_carrier_directory() -> TestResult {
    let fixture = Fixture::new()?;
    let linked = fixture.project.join(".agents/skills/router");
    let custom = fixture.project.join("operator-current");
    link_carrier_directory(&linked, &custom, RAW_CARRIER)?;

    let written = install_embedded(&fixture, "droid")?;

    assert!(!written.contains(&linked.join("SKILL.md")));
    assert_eq!(fs::read_link(linked)?, custom);
    assert_eq!(fs::read(custom.join("SKILL.md"))?, RAW_CARRIER);
    Ok(())
}

#[cfg(unix)]
#[test]
fn embedded_droid_preserves_linked_retired_carrier_directories() -> TestResult {
    let fixture = Fixture::new()?;
    let alias = fixture.project.join(".agents/skills/legacy");
    let previous = fixture.project.join(".factory/skills/router");
    let alias_target = fixture.project.join("operator-alias");
    let previous_target = fixture.project.join("operator-previous");
    link_carrier_directory(&alias, &alias_target, b"retired bundled carrier")?;
    link_carrier_directory(&previous, &previous_target, CARRIER)?;

    install_embedded(&fixture, "droid")?;

    assert_eq!(fs::read_link(alias)?, alias_target);
    assert_eq!(fs::read_link(previous)?, previous_target);
    assert_eq!(
        fs::read(alias_target.join("SKILL.md"))?,
        b"retired bundled carrier"
    );
    assert_eq!(fs::read(previous_target.join("SKILL.md"))?, CARRIER);
    Ok(())
}

#[cfg(unix)]
fn link_carrier_directory(link: &Path, target: &Path, carrier: &[u8]) -> TestResult {
    fs::create_dir_all(link.parent().unwrap())?;
    fs::create_dir(target)?;
    fs::write(target.join("SKILL.md"), carrier)?;
    std::os::unix::fs::symlink(target, link)?;
    Ok(())
}

#[test]
fn embedded_install_retries_after_partial_write_without_losing_settings() -> TestResult {
    let fixture = Fixture::new()?;
    let settings = fixture.project.join(".claude/settings.json");
    let original = json!({"userSetting": true});
    write_json(&settings, &original)?;
    let blocker = fixture.project.join(".claude/.gobby-auto-memory.json");
    fs::create_dir(&blocker)?;

    install_embedded(&fixture, "claude").unwrap_err();
    assert_eq!(read_json(&settings)?, original);
    let router = fixture.project.join(".claude/commands/router.md");
    assert_eq!(fs::read(&router)?, CARRIER);

    fs::remove_dir(&blocker)?;
    install_embedded(&fixture, "claude")?;
    assert_eq!(read_json(&settings)?["userSetting"], true);
    assert_eq!(fs::read(router)?, CARRIER);
    Ok(())
}

#[test]
fn claude_project_hooks_merge_user_handlers_without_duplicates() -> TestResult {
    let settings = check_project_hooks_merge("claude", ".claude/settings.json")?;
    assert_eq!(settings["userSetting"], true);
    Ok(())
}

#[test]
fn codex_project_hooks_merge_user_handlers_without_duplicates() -> TestResult {
    let settings = check_project_hooks_merge("codex", ".codex/hooks.json")?;
    assert_eq!(settings["userSetting"], true);
    Ok(())
}

#[test]
fn droid_project_hooks_merge_user_handlers_into_flat_config() -> TestResult {
    let settings = check_project_hooks_merge("droid", ".factory/hooks.json")?;
    assert_eq!(settings["userSetting"], true);
    assert!(settings.get("hooks").is_none());
    Ok(())
}

fn check_project_hooks_merge(provider: &str, relative: &str) -> Result<Value, Box<dyn Error>> {
    let fixture = Fixture::new()?;
    let path = fixture.project.join(relative);
    let user_hook = json!({"type": "command", "command": "echo user"});
    let old_hook = json!({"type": "command", "command": "ghook --gobby-owned stale"});
    let user_groups = json!([{"matcher": "Read", "hooks": [&user_hook, old_hook]}]);
    let existing = if provider == "droid" {
        json!({"userSetting": true, "PreToolUse": user_groups})
    } else {
        json!({"userSetting": true, "hooks": {"PreToolUse": user_groups}})
    };
    write_json(&path, &existing)?;

    let written = fixture.install(provider).expect("project hook install");
    let settings = read_json(&path)?;
    assert!(written.contains(&path), "{provider}: {written:?}");
    assert!(
        written
            .iter()
            .all(|path| path.starts_with(&fixture.project))
    );
    let hooks = if provider == "droid" {
        &settings
    } else {
        &settings["hooks"]
    };
    let groups = hooks["PreToolUse"].as_array().unwrap();
    assert_eq!(groups[0]["matcher"], "Read");
    assert_eq!(groups[0]["hooks"], json!([user_hook]));
    let encoded = hooks.to_string();
    assert!(!encoded.contains("--gobby-owned stale"));
    assert!(encoded.contains("--gobby-owned"));
    let ghook = super::binary_path(&fixture.home.join("bin"), "ghook");
    let ghook = serde_json::to_string(ghook.to_str().unwrap())?;
    assert!(encoded.contains(ghook.trim_matches('"')));

    fixture
        .install(provider)
        .expect("repeated project hook install");
    assert_eq!(read_json(&path)?, settings, "{provider}");
    assert_eq!(fs::read_dir(&fixture.home)?.count(), 2);
    assert_eq!(fs::read_dir(fixture.home.join("bin"))?.count(), 0);
    assert_eq!(fs::read_dir(fixture.home.join("hooks"))?.count(), 0);
    Ok(settings)
}

#[test]
fn claude_project_install_writes_support_files_and_preserves_memory_choice() -> TestResult {
    let fixture = Fixture::new()?;
    let path = fixture.project.join(".claude/settings.json");
    write_json(
        &path,
        &json!({"statusLine": {"type": "command", "command": "echo 'tokens'"}}),
    )?;

    let written = fixture.install("claude").expect("Claude project install");
    let settings = read_json(&path)?;
    assert_eq!(settings["autoMemoryEnabled"], false);
    let downstream = settings["statusLine"]["command"]
        .as_str()
        .and_then(|value| value.strip_prefix(super::DOWNSTREAM))
        .and_then(super::read_shell_word);
    assert_eq!(downstream.as_deref(), Some("echo 'tokens'"));
    let provenance = fixture.project.join(".claude/.gobby-auto-memory.json");
    assert!(written.contains(&provenance));
    assert_eq!(
        read_json(&provenance)?,
        json!({"managed": true, "previous": null})
    );
    assert_eq!(
        fs::read_to_string(fixture.project.join(".claude/commands/example.md"))?,
        "Example command"
    );
    assert!(fixture.project.join(".claude/commands/router.md").is_file());
    assert_eq!(
        fs::read_to_string(fixture.project.join(".gobby/docs/example.md"))?,
        "Example docs"
    );
    fixture.install("claude")?;
    assert_eq!(read_json(&path)?, settings);
    assert!(
        written
            .iter()
            .any(|file| file.extension().is_some_and(|value| value == "backup"))
    );

    let user_fixture = Fixture::new()?;
    let user_settings = user_fixture.project.join(".claude/settings.json");
    write_json(&user_settings, &json!({"autoMemoryEnabled": true}))?;
    user_fixture.install("claude")?;
    assert_eq!(read_json(&user_settings)?["autoMemoryEnabled"], true);
    assert!(
        !user_fixture
            .project
            .join(".claude/.gobby-auto-memory.json")
            .exists()
    );
    Ok(())
}

#[test]
fn droid_project_install_merges_local_mcp_and_copies_router_skill() -> TestResult {
    let fixture = Fixture::new()?;
    let mcp = fixture.project.join(".factory/mcp.json");
    let user_server = json!({"type": "stdio", "command": "user-mcp"});
    write_json(&mcp, &json!({"mcpServers": {"user": &user_server}}))?;

    let written = fixture.install("droid").expect("Droid project install");
    assert!(written.contains(&mcp));
    let servers = read_json(&mcp)?;
    assert_eq!(servers["mcpServers"]["user"], user_server);
    let managed = &servers["mcpServers"]["gobby"];
    assert_eq!(managed["type"], "stdio");
    assert_eq!(
        managed["command"],
        super::binary_path(&fixture.home.join("bin"), "gmcp")
            .to_str()
            .unwrap()
    );
    assert!(
        fixture
            .project
            .join(".agents/skills/router/SKILL.md")
            .is_file()
    );
    Ok(())
}

#[test]
fn codex_project_install_quarantines_malformed_hooks() -> TestResult {
    let fixture = Fixture::new()?;
    let path = fixture.project.join(".codex/hooks.json");
    fs::create_dir(path.parent().unwrap())?;
    let malformed = "{invalid";
    fs::write(&path, malformed)?;
    let written = fixture.install("codex").expect("recover malformed hooks");
    assert!(written.contains(&path));
    assert!(read_json(&path)?["hooks"]["PreToolUse"].is_array());
    let backups = fs::read_dir(path.parent().unwrap())?
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .map(|entry| entry.path())
        .filter(|file| {
            file.extension()
                .is_some_and(|extension| extension == "corrupt")
        })
        .collect::<Vec<_>>();
    assert_eq!(backups.len(), 1);
    assert_eq!(fs::read_to_string(&backups[0])?, malformed);
    Ok(())
}

#[test]
fn project_install_reports_unsupported_provider_without_writes() -> TestResult {
    let fixture = Fixture::new()?;
    for provider in ["agy", "unknown"] {
        assert!(matches!(
            fixture.install(provider),
            Err(InstallError::UnsupportedProvider(name)) if name == provider
        ));
    }
    assert_eq!(fs::read_dir(&fixture.project)?.count(), 0);
    Ok(())
}

#[cfg(unix)]
#[test]
fn project_install_does_not_write_through_external_directory_symlink() -> TestResult {
    let fixture = Fixture::new()?;
    let external = fixture.project.with_file_name("external");
    fs::create_dir(&external)?;
    std::os::unix::fs::symlink(&external, fixture.project.join(".codex"))?;
    assert!(matches!(
        fixture.install("codex"),
        Err(InstallError::Failed(_))
    ));
    assert_eq!(fs::read_dir(external)?.count(), 0);
    Ok(())
}

#[test]
fn claude_router_preserves_custom_assets_and_retires_verified_carriers() -> TestResult {
    let fixture = Fixture::new()?;
    let commands = fixture.project.join(".claude/commands");
    fs::create_dir_all(&commands)?;
    let router = commands.join("router.md");
    let retired = commands.join("retired.md");
    let custom_alias = commands.join("custom-alias.md");
    let old_carrier = b"old bundled carrier";
    let known = [Sha256::digest(old_carrier).into()];
    let retired_names = ["retired", "custom-alias"];
    fs::write(&router, "custom router")?;
    fs::write(&retired, old_carrier)?;
    fs::write(&custom_alias, "user-maintained alias")?;

    fixture.install_with_router_history("claude", &known, &retired_names)?;
    assert_eq!(fs::read(&router)?, b"custom router");
    assert_eq!(fs::read(&retired)?, old_carrier);

    fs::write(&router, old_carrier)?;
    fixture.install_with_router_history("claude", &known, &retired_names)?;
    assert_eq!(fs::read(&router)?, fs::read(&fixture.router)?);
    assert!(!retired.exists());
    assert_eq!(fs::read(custom_alias)?, b"user-maintained alias");
    Ok(())
}

#[cfg(unix)]
#[test]
fn project_install_accepts_provider_directory_symlink_within_project() -> TestResult {
    let fixture = Fixture::new()?;
    let config_dir = fixture.project.join("provider-config");
    fs::create_dir(&config_dir)?;
    let link = fixture.project.join(".codex");
    std::os::unix::fs::symlink("provider-config", &link)?;

    fixture
        .install("codex")
        .expect("install through in-project link");
    assert!(fs::symlink_metadata(link)?.is_symlink());
    assert!(read_json(&config_dir.join("hooks.json"))?["hooks"]["PreToolUse"].is_array());
    Ok(())
}
