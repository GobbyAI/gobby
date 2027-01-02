use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use toml_edit::DocumentMut;

use super::InstallError;
use super::codex_trust::{install_codex_worktree_hooks, prepare_codex_worktree_trust};

struct Fixture {
    _temp: TempDir,
    home: PathBuf,
    project: PathBuf,
    bin: PathBuf,
}

impl Fixture {
    fn new() -> Result<Self> {
        Self::in_temp(tempfile::tempdir()?)
    }

    fn in_temp(temp: TempDir) -> Result<Self> {
        let home = temp.path().join("home");
        let project = home.join(".gobby/worktrees/installed");
        let bin = temp.path().join("bin");
        fs::create_dir_all(&project)?;
        fs::create_dir(&bin)?;
        Ok(Self {
            _temp: temp,
            home,
            project,
            bin,
        })
    }

    fn config(&self) -> PathBuf {
        self.home.join(".codex/config.toml")
    }

    fn hooks(&self) -> PathBuf {
        self.project.join(".codex/hooks.json")
    }

    fn write_config(&self, text: &str) -> Result<()> {
        fs::create_dir_all(self.home.join(".codex"))?;
        fs::write(self.config(), text)?;
        Ok(())
    }

    fn install(&self) -> Result<Vec<PathBuf>, InstallError> {
        install_codex_worktree_hooks(&self.project, &self.bin, &self.home)
    }
}

fn session_end_key(hooks: &Path, group: usize) -> Result<String> {
    Ok(format!(
        "{}:session_end:{group}:0",
        hooks.canonicalize()?.display()
    ))
}

#[test]
fn missing_config_trusts_only_the_installed_hooks_and_exact_worktree() -> Result<()> {
    let fixture = Fixture::new()?;
    fs::create_dir_all(fixture.project.join(".codex"))?;
    let foreign = json!({
        "type": "command",
        "command": "ghook --cli=codex --type=SessionEnd --enqueue-only"
    });
    fs::write(
        fixture.hooks(),
        serde_json::to_vec(&json!({"hooks": {"SessionEnd": [{"hooks": [foreign]}]}}))?,
    )?;

    fixture.install()?;

    let hooks: Value = serde_json::from_slice(&fs::read(fixture.hooks())?)?;
    let groups = &hooks["hooks"]["SessionEnd"];
    assert_eq!(groups[0]["hooks"][0], foreign);
    let command = groups[1]["hooks"][0]["command"]
        .as_str()
        .context("installed SessionEnd command")?;
    let normalized_command = serde_json::to_string(command)?;
    let normalized = format!(
        "{{\"event_name\":\"session_end\",\"hooks\":[{{\"async\":false,\"command\":{normalized_command},\"timeout\":3,\"type\":\"command\"}}]}}"
    );
    let expected_hash = format!("sha256:{:x}", Sha256::digest(normalized));
    let text = fs::read_to_string(fixture.config()).context("expected a new Codex config")?;
    let config: DocumentMut = text.parse()?;
    let state = config["hooks"]["state"]
        .as_table_like()
        .context("hook state")?;
    let managed_key = session_end_key(&fixture.hooks(), 1)?;
    assert_eq!(
        state.get(&managed_key).context("managed hook trust")?["trusted_hash"].as_str(),
        Some(expected_hash.as_str())
    );
    assert!(!state.contains_key(&session_end_key(&fixture.hooks(), 0)?));
    let worktree = fixture.project.canonicalize()?;
    let worktree_key = worktree.to_str().context("worktree path")?;
    let projects = config["projects"]
        .as_table_like()
        .context("projects table")?;
    assert_eq!(
        projects.get(worktree_key).context("exact worktree trust")?["trust_level"].as_str(),
        Some("trusted")
    );
    let parent = worktree
        .parent()
        .and_then(Path::to_str)
        .context("parent path")?;
    assert!(!projects.contains_key(parent));
    assert_eq!(config["features"]["hooks"].as_bool(), Some(true));
    assert_eq!(
        config["tui"]["screen_reader_detection_done"].as_bool(),
        Some(true)
    );
    assert!(!fixture.config().with_extension("toml.bak").exists());
    Ok(())
}

#[test]
fn existing_config_preserves_user_state_mode_and_backup_on_repeat() -> Result<()> {
    let fixture = Fixture::new()?;
    let original = "# keep my comment\nprojects = { '/keep' = { trust_level = 'untrusted' } }\n\n[features]\ncodex_hooks = false\nworktrees = true\n\n[tui]\nscreen_reader_detection_done = false\n";
    fixture.write_config(original)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(fixture.config(), fs::Permissions::from_mode(0o640))?;
    }

    fixture.install()?;

    let updated = fs::read_to_string(fixture.config())?;
    let config: DocumentMut = updated.parse()?;
    assert!(updated.contains("# keep my comment"));
    assert_eq!(
        config["projects"]["/keep"]["trust_level"].as_str(),
        Some("untrusted")
    );
    assert_eq!(config["features"]["worktrees"].as_bool(), Some(true));
    assert_eq!(config["features"]["hooks"].as_bool(), Some(true));
    assert!(config["features"].get("codex_hooks").is_none());
    assert_eq!(
        config["tui"]["screen_reader_detection_done"].as_bool(),
        Some(false)
    );
    let backup = fixture.config().with_extension("toml.bak");
    assert_eq!(fs::read_to_string(&backup)?, original);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(fixture.config())?.permissions().mode() & 0o777,
            0o640
        );
    }

    fixture.install()?;
    assert_eq!(fs::read_to_string(fixture.config())?, updated);
    assert_eq!(fs::read_to_string(&backup)?, original);
    Ok(())
}

#[test]
fn first_run_model_exposure_seeds_missing_and_low_counts() -> Result<()> {
    let model = gobby_assets::BUNDLED
        .under("workflows/agents")
        .filter(|(key, _)| key.ends_with(".yaml"))
        .find_map(|(_, bytes)| {
            let definition = serde_yaml::from_slice::<Value>(bytes).ok()?;
            let model = definition["model"].as_str()?;
            let provider = definition["provider"].as_str();
            (provider == Some("codex") || (provider.is_none() && model.starts_with("gpt-")))
                .then(|| model.to_owned())
        })
        .context("a bundled Codex launch model for this fixture")?;

    for (before, expected) in [(None, 4), (Some(1), 4), (Some(7), 7)] {
        let fixture = Fixture::new()?;
        if let Some(before) = before {
            fixture.write_config(&format!(
                "[tui.model_availability_nux]\n{model:?} = {before}\n"
            ))?;
        }

        fixture.install()?;

        let config: DocumentMut = fs::read_to_string(fixture.config())?.parse()?;
        assert_eq!(
            config["tui"]["model_availability_nux"][model.as_str()].as_integer(),
            Some(expected)
        );
    }
    Ok(())
}

#[test]
fn malformed_config_surfaces_failure_without_replacing_user_bytes() -> Result<()> {
    let fixture = Fixture::new()?;
    let malformed = "[incomplete";
    fixture.write_config(malformed)?;

    let error = fixture
        .install()
        .expect_err("invalid config must fail installation");

    assert!(error.to_string().contains("config.toml"));
    assert_eq!(fs::read_to_string(fixture.config())?, malformed);
    assert!(!fixture.config().with_extension("toml.bak").exists());
    Ok(())
}

#[test]
fn config_failure_is_reported_when_config_path_is_a_directory() -> Result<()> {
    let fixture = Fixture::new()?;
    fs::create_dir_all(fixture.config())?;

    let error = fixture
        .install()
        .expect_err("config path cannot be published");

    assert!(error.to_string().contains("config.toml"));
    assert!(fixture.config().is_dir());
    Ok(())
}

#[cfg(unix)]
#[test]
fn config_symlink_keeps_the_link_and_backs_up_the_target_bytes() -> Result<()> {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let fixture = Fixture::new()?;
    let original = "# linked config\n";
    let target = fixture.home.join("linked.toml");
    fs::create_dir_all(fixture.home.join(".codex"))?;
    fs::write(&target, original)?;
    fs::set_permissions(&target, fs::Permissions::from_mode(0o640))?;
    symlink("../linked.toml", fixture.config())?;

    fixture.install()?;

    assert_eq!(
        fs::read_link(fixture.config())?,
        Path::new("../linked.toml")
    );
    let updated: DocumentMut = fs::read_to_string(&target)?.parse()?;
    assert_eq!(updated["features"]["hooks"].as_bool(), Some(true));
    let backup = fixture.config().with_extension("toml.bak");
    assert_eq!(fs::read_to_string(&backup)?, original);
    assert_eq!(fs::metadata(&target)?.permissions().mode() & 0o777, 0o640);
    assert_eq!(fs::metadata(&backup)?.permissions().mode() & 0o777, 0o600);
    Ok(())
}

#[cfg(unix)]
#[test]
fn worktree_alias_receives_the_same_hook_state_as_the_canonical_path() -> Result<()> {
    use std::os::unix::fs::symlink;

    let mut fixture = Fixture::new()?;
    let canonical = fixture.project.canonicalize()?;
    let logical = canonical.with_file_name("alias");
    symlink(&canonical, &logical)?;
    fixture.project = logical.clone();

    fixture.install()?;

    let config: DocumentMut = fs::read_to_string(fixture.config())?.parse()?;
    let state = config["hooks"]["state"]
        .as_table_like()
        .context("hook state")?;
    let logical_key = format!("{}:session_end:0:0", fixture.hooks().display());
    let canonical_key = session_end_key(&fixture.hooks(), 0)?;
    assert_ne!(logical_key, canonical_key);
    let alias_hash = state.get(&logical_key).context("alias hook key")?["trusted_hash"].as_str();
    assert_eq!(
        alias_hash,
        state.get(&canonical_key).context("canonical hook key")?["trusted_hash"].as_str()
    );
    for key in [&logical, &canonical] {
        let key = key.to_str().context("worktree key")?;
        assert_eq!(
            config["projects"][key]["trust_level"].as_str(),
            Some("trusted")
        );
    }
    Ok(())
}

#[test]
fn matching_disabled_hook_is_reenabled_without_touching_other_state() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.install()?;
    let owned = session_end_key(&fixture.hooks(), 0)?;
    let foreign = format!("{}:session_end:9:0", fixture.hooks().display());
    let mut config = fs::read_to_string(fixture.config())?;
    let mut parsed: DocumentMut = config.parse()?;
    parsed["hooks"]["state"][owned.as_str()]["enabled"] = toml_edit::value(false);
    config = parsed.to_string();
    config.push_str(&format!("\n[hooks.state.{foreign:?}]\nenabled = false\n"));
    fixture.write_config(&config)?;

    fixture.install()?;

    let config: DocumentMut = fs::read_to_string(fixture.config())?.parse()?;
    let state = &config["hooks"]["state"];
    assert!(state[owned.as_str()].get("enabled").is_none());
    assert_eq!(state[foreign.as_str()]["enabled"].as_bool(), Some(false));
    Ok(())
}

#[test]
fn later_install_prunes_dead_managed_state_and_preserves_other_entries() -> Result<()> {
    let mut fixture = Fixture::new()?;
    fixture.install()?;
    let prior_hook_key = session_end_key(&fixture.hooks(), 0)?;
    let prior_sibling_key = session_end_key(&fixture.hooks(), 9)?;
    let malformed_key = format!(
        "{}:session_end:bad:0",
        fixture.hooks().canonicalize()?.display()
    );
    let prior_project = fixture.project.canonicalize()?;
    let prior_project = prior_project.to_str().context("prior project path")?;
    let mut config = fs::read_to_string(fixture.config())?;
    let foreign_hooks = fixture.home.join("other/.codex/hooks.json");
    fs::create_dir_all(foreign_hooks.parent().context("live hooks parent")?)?;
    fs::write(&foreign_hooks, b"{\"hooks\":{}}\n")?;
    let foreign_hook_key = session_end_key(&foreign_hooks, 9)?;
    let unrelated_temp_path = fixture
        .home
        .parent()
        .context("fixture temp directory")?
        .canonicalize()?
        .join("unrelated");
    let unrelated_temp_key = format!(
        "{}/.codex/hooks.json:session_end:0:0",
        unrelated_temp_path.display()
    );
    config.push_str(&format!(
        "\n[projects.'/keep']\ntrust_level = 'trusted'\n\n[hooks.state.{foreign_hook_key:?}]\ntrusted_hash = 'foreign'\n\n[hooks.state.{prior_sibling_key:?}]\ntrusted_hash = 'dead-file-sibling'\n\n[hooks.state.{malformed_key:?}]\ntrusted_hash = 'malformed-key'\n"
    ));
    config.push_str(&format!(
        "\n[hooks.state.{unrelated_temp_key:?}]\ntrusted_hash = 'unrelated-temp'\n"
    ));
    fixture.write_config(&config)?;
    fs::remove_dir_all(&fixture.project)?;
    fixture.project.set_file_name("next");
    fs::create_dir(&fixture.project)?;

    fixture.install()?;

    let config: DocumentMut = fs::read_to_string(fixture.config())?.parse()?;
    let state = config["hooks"]["state"]
        .as_table_like()
        .context("hook state")?;
    assert!(!state.contains_key(&prior_hook_key));
    assert!(!state.contains_key(&prior_sibling_key));
    assert!(state.contains_key(&malformed_key));
    assert!(state.contains_key(&unrelated_temp_key));
    assert_eq!(
        state.get(&foreign_hook_key).context("foreign hook trust")?["trusted_hash"].as_str(),
        Some("foreign")
    );
    assert!(config["projects"].get(prior_project).is_none());
    assert_eq!(
        config["projects"]["/keep"]["trust_level"].as_str(),
        Some("trusted")
    );
    Ok(())
}

#[test]
fn shared_config_parents_receive_no_trust() -> Result<()> {
    use std::os::unix::fs::{PermissionsExt, symlink};

    for linked_target in [false, true] {
        let fixture = Fixture::new()?;
        let original = "# existing config\n";
        fixture.write_config(original)?;
        let alias = fixture.config();
        let target = if linked_target {
            let directory = fixture.home.join("shared");
            fs::create_dir(&directory)?;
            let target = directory.join("config.toml");
            fs::rename(&alias, &target)?;
            symlink(&target, &alias)?;
            target
        } else {
            alias.clone()
        };
        let directory = target.parent().context("config directory")?;
        fs::set_permissions(directory, fs::Permissions::from_mode(0o775))?;

        let error = fixture
            .install()
            .expect_err("shared parent must refuse trust");

        assert!(error.to_string().contains("exclusive write custody"));
        assert_eq!(fs::read_to_string(&target)?, original);
        assert!(!alias.with_extension("toml.bak").exists());
    }
    Ok(())
}

#[cfg(target_os = "macos")]
struct ClearAclOnDrop<'a>(&'a Path);

#[cfg(target_os = "macos")]
impl Drop for ClearAclOnDrop<'_> {
    fn drop(&mut self) {
        let _ = std::process::Command::new("/bin/chmod")
            .arg("-N")
            .arg(self.0)
            .output();
    }
}

#[test]
fn replacing_a_private_backup_keeps_its_tighter_mode() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new()?;
    let original = "# existing config\n";
    fixture.write_config(original)?;
    let config = fixture.config();
    let backup = config.with_extension("toml.bak");
    fs::set_permissions(&config, fs::Permissions::from_mode(0o640))?;
    fs::write(&backup, "# earlier backup\n")?;
    fs::set_permissions(&backup, fs::Permissions::from_mode(0o400))?;

    fixture.install()?;

    assert_eq!(fs::read_to_string(&backup)?, original);
    assert_eq!(fs::metadata(&backup)?.permissions().mode() & 0o777, 0o400);
    assert_eq!(fs::metadata(&config)?.permissions().mode() & 0o777, 0o640);
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn existing_backup_acl_blocks_replacement() -> Result<()> {
    let fixture = Fixture::new()?;
    let original = "# existing config\n";
    let earlier_backup = "# earlier backup\n";
    fixture.write_config(original)?;
    let config = fixture.config();
    let backup = config.with_extension("toml.bak");
    fs::write(&backup, earlier_backup)?;
    let _backup_acl = ClearAclOnDrop(&backup);
    let status = std::process::Command::new("/bin/chmod")
        .args(["+a", "everyone deny delete"])
        .arg(&backup)
        .status()?;
    anyhow::ensure!(status.success(), "could not set test backup ACL");

    let error = fixture.install().expect_err("the backup ACL must survive");

    assert!(
        error
            .to_string()
            .contains("backup would discard its access control list")
    );
    assert_eq!(fs::read_to_string(&config)?, original);
    assert_eq!(fs::read_to_string(&backup)?, earlier_backup);
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn config_parent_with_extended_acl_requires_exclusive_write_custody() -> Result<()> {
    let fixture = Fixture::new()?;
    let original = "# existing config\n";
    fixture.write_config(original)?;
    let alias = fixture.config();
    let directory = alias.parent().context("Codex config directory")?;
    let _directory_acl = ClearAclOnDrop(directory);
    let _config_acl = ClearAclOnDrop(&alias);
    let status = std::process::Command::new("/bin/chmod")
        .args(["+a", "everyone allow delete_child"])
        .arg(directory)
        .status()?;
    anyhow::ensure!(status.success(), "could not set test directory ACL");

    let error = fixture.install().expect_err("shared ACL must refuse trust");

    assert!(error.to_string().contains("extended access control list"));
    assert_eq!(fs::read_to_string(&alias)?, original);
    assert!(!alias.with_extension("toml.bak").exists());

    let status = std::process::Command::new("/bin/chmod")
        .args(["=a#", "0", "everyone deny delete"])
        .arg(directory)
        .status()?;
    anyhow::ensure!(
        status.success(),
        "could not set deny-only test directory ACL"
    );

    fixture.install()?;

    let config: DocumentMut = fs::read_to_string(&alias)?.parse()?;
    assert_eq!(config["features"]["hooks"].as_bool(), Some(true));

    fixture.write_config(original)?;
    let status = std::process::Command::new("/bin/chmod")
        .args(["+a", "everyone deny delete"])
        .arg(&alias)
        .status()?;
    anyhow::ensure!(status.success(), "could not set deny-only config file ACL");

    let error = fixture
        .install()
        .expect_err("replacing the config would discard its ACL");

    assert!(error.to_string().contains("extended access control list"));
    assert_eq!(fs::read_to_string(&alias)?, original);
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn inherited_read_acl_refuses_config_and_backup_staging() -> Result<()> {
    use std::os::unix::fs::symlink;

    for linked_config in [false, true] {
        let fixture = Fixture::new()?;
        let alias = fixture.config();
        let directory = alias.parent().context("Codex config directory")?;
        fs::create_dir(directory)?;
        let target = fixture.home.join("target.toml");
        let original = "# existing config\n";
        if linked_config {
            fs::write(&target, original)?;
            symlink(&target, &alias)?;
        }
        let _directory_acl = ClearAclOnDrop(directory);
        let status = std::process::Command::new("/bin/chmod")
            .args(["+a", "everyone allow read,file_inherit,only_inherit"])
            .arg(directory)
            .status()?;
        anyhow::ensure!(status.success(), "could not set inheritable read ACL");

        let error = fixture
            .install()
            .expect_err("staged config bytes must be private");

        assert!(
            error
                .to_string()
                .contains("inherited an extended access control list")
        );
        assert!(!alias.with_extension("toml.bak").exists());
        let expected_entries = if linked_config { 1 } else { 0 };
        assert_eq!(fs::read_dir(directory)?.count(), expected_entries);
        if linked_config {
            assert_eq!(fs::read_to_string(&target)?, original);
        }
    }
    Ok(())
}

#[test]
fn missing_generated_root_preserves_prior_trust() -> Result<()> {
    let executable = std::env::current_exe()?;
    let target = executable.parent().context("test binary directory")?;
    let mut fixture = Fixture::in_temp(tempfile::tempdir_in(target)?)?;
    let next = fixture.project.clone();
    let clones = fixture.home.join(".gobby/clones");
    fixture.project = clones.join("missing-mount");
    fs::create_dir_all(&fixture.project)?;
    fixture.install()?;
    let prior_hook_key = session_end_key(&fixture.hooks(), 0)?;
    let prior_project = fixture.project.canonicalize()?;
    fs::remove_dir_all(&clones)?;
    fixture.project = next;

    fixture.install()?;

    let config: DocumentMut = fs::read_to_string(fixture.config())?.parse()?;
    assert!(config["hooks"]["state"].get(&prior_hook_key).is_some());
    let prior_project = prior_project.to_str().context("prior project path")?;
    assert_eq!(
        config["projects"][prior_project]["trust_level"].as_str(),
        Some("trusted")
    );
    Ok(())
}

#[test]
fn changed_installed_hook_file_receives_no_trust() -> Result<()> {
    let fixture = Fixture::new()?;
    let original = "# before installation\n";
    fixture.write_config(original)?;
    let (_, trust) = prepare_codex_worktree_trust(&fixture.project, &fixture.bin, &fixture.home)?;
    fs::write(fixture.hooks(), b"{\"hooks\":{}}\n")?;

    trust
        .publish()
        .expect_err("a changed hook file must receive no trust");

    assert_eq!(fs::read_to_string(fixture.config())?, original);
    assert!(!fixture.config().with_extension("toml.bak").exists());
    Ok(())
}
