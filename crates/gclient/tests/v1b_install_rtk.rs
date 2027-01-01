use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

#[path = "../src/command/install/rtk.rs"]
mod rtk;

use rtk::{reconcile_rtk, uninstall_rtk, RtkBackend, RtkBinary, RtkSelection};

#[derive(Default)]
struct Backend {
    enabled: Option<bool>,
    runtime: Option<RtkBinary>,
    provision: Option<RtkBinary>,
    reject_rule_write: bool,
    calls: Vec<&'static str>,
}

impl RtkBackend for Backend {
    fn rule_state(&mut self) -> anyhow::Result<Option<bool>> {
        self.calls.push("rule state");
        Ok(self.enabled)
    }

    fn set_rule_state(&mut self, enabled: bool) -> anyhow::Result<bool> {
        self.calls.push(if enabled { "enable" } else { "disable" });
        anyhow::ensure!(!self.reject_rule_write, "rule service unavailable");
        if self.enabled.is_none() {
            anyhow::ensure!(!enabled, "no rule declares the RTK handler");
            return Ok(false);
        }
        self.enabled = Some(enabled);
        Ok(true)
    }

    fn ensure_runtime(&mut self) -> anyhow::Result<RtkBinary> {
        self.calls.push("ensure runtime");
        let binary = self
            .runtime
            .as_ref()
            .or(self.provision.as_ref())
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("compatible RTK runtime unavailable"))?;
        self.runtime = Some(binary.clone());
        Ok(binary)
    }

    fn probe_runtime(&mut self) -> anyhow::Result<Option<RtkBinary>> {
        self.calls.push("probe runtime");
        Ok(self.runtime.clone())
    }
}

fn write_fixture(home: &Path, relative: &str, contents: &[u8]) -> anyhow::Result<PathBuf> {
    let path = home.join(relative);
    fs::create_dir_all(path.parent().expect("fixture has a parent"))?;
    fs::write(&path, contents)?;
    Ok(path)
}

fn managed_runtime(home: &Path) -> anyhow::Result<(RtkBinary, PathBuf)> {
    let contents = b"test-managed RTK executable";
    let target = if cfg!(windows) {
        ".gobby/bin/rtk.exe"
    } else {
        ".gobby/bin/rtk"
    };
    let path = write_fixture(home, target, contents)?;
    let metadata = json!({"path": path, "sha256": format!("{:x}", Sha256::digest(contents))});
    let sidecar = write_fixture(
        home,
        ".gobby/bin/.rtk-gobby-install.json",
        &serde_json::to_vec(&metadata)?,
    )?;
    Ok((
        RtkBinary {
            path,
            version: "0.45.0".into(),
        },
        sidecar,
    ))
}

#[test]
fn scoped_install_and_remove_preserve_unmanaged_artifacts() -> anyhow::Result<()> {
    let home = TempDir::new()?;
    let (managed, sidecar) = managed_runtime(home.path())?;
    let script = write_fixture(
        home.path(),
        ".claude/hooks/rtk-rewrite.sh",
        b"user-modified script",
    )?;
    let settings = json!({
        "hooks": {
            "PreToolUse": [{
                "matcher": "Bash",
                "hooks": [
                    {"type": "command", "command": "rtk hook claude"},
                    {"type": "command", "command": "sh ~/.claude/hooks/../hooks/rtk-rewrite.sh"},
                    {"type": "command", "command": "custom-rtk-wrapper --inspect"},
                    {"type": "command", "command": "user-hook"}
                ]
            }]
        },
        "userSetting": {"enabled": true, "placeholder": null}
    });
    let original_json = serde_json::to_vec(&settings)?;
    let hook = write_fixture(home.path(), ".claude/settings.json", &original_json)?;
    let instructions = b"Keep this text.\n<!-- rtk-instructions v2 -->\ngenerated\n<!-- /rtk-instructions -->\n@RTK.md\nKeep this too.\n";
    let instructions_path = write_fixture(home.path(), ".claude/CLAUDE.md", instructions)?;
    let custom_instructions = write_fixture(home.path(), ".claude/RTK.md", b"custom notes")?;
    let external = write_fixture(home.path(), "user-bin/rtk", b"user-managed executable")?;
    let mut backend = Backend {
        enabled: Some(false),
        provision: Some(managed.clone()),
        ..Backend::default()
    };

    let status = reconcile_rtk(home.path(), RtkSelection::Set(true), &mut backend)?;
    assert!(status.rule_enabled);
    assert!(status.managed_binary);
    assert_eq!(status.binary, Some(managed.clone()));
    assert_eq!(
        status.cleanup.removed,
        [hook.clone(), instructions_path.clone()]
    );
    assert_eq!(status.cleanup.backups.len(), 2);
    assert_eq!(fs::read(&status.cleanup.backups[0])?, original_json);
    assert_eq!(fs::read(&status.cleanup.backups[1])?, instructions);
    assert!(status
        .cleanup
        .conflicts
        .iter()
        .any(|item| item.contains("ambiguous")));
    let updated: Value = serde_json::from_slice(&fs::read(hook)?)?;
    assert_eq!(updated["userSetting"], settings["userSetting"]);
    assert_eq!(
        updated["hooks"]["PreToolUse"][0]["hooks"],
        json!([
            {"type": "command", "command": "custom-rtk-wrapper --inspect"},
            {"type": "command", "command": "user-hook"}
        ])
    );
    assert_eq!(
        fs::read(instructions_path)?,
        b"Keep this text.\nKeep this too.\n"
    );
    assert_eq!(fs::read(&custom_instructions)?, b"custom notes");
    assert_eq!(fs::read(script)?, b"user-modified script");
    assert_eq!(fs::read(&external)?, b"user-managed executable");

    backend.reject_rule_write = true;
    let removal = uninstall_rtk(home.path(), &mut backend)?;
    assert!(!removal.rule_disabled);
    assert!(removal.rule_warning.is_some());
    assert_eq!(
        removal.cleanup.removed,
        [managed.path.clone(), sidecar.clone()]
    );
    assert!(!managed.path.exists());
    assert!(!sidecar.exists());
    assert_eq!(fs::read(custom_instructions)?, b"custom notes");
    assert_eq!(fs::read(external)?, b"user-managed executable");
    Ok(())
}

#[test]
fn unavailable_or_declined_rtk_stays_scoped() -> anyhow::Result<()> {
    let home = TempDir::new()?;
    let bytes = br#"{"hooks":{"PreToolUse":[{"command":"rtk hook claude"}]}}"#;
    let hook = write_fixture(home.path(), ".claude/settings.json", bytes)?;
    let mut backend = Backend {
        enabled: Some(false),
        ..Backend::default()
    };

    assert!(reconcile_rtk(home.path(), RtkSelection::Set(true), &mut backend).is_err());
    assert_eq!(backend.calls, ["rule state", "ensure runtime"]);
    assert_eq!(fs::read(&hook)?, bytes);

    backend.calls.clear();
    let retained = reconcile_rtk(home.path(), RtkSelection::Retain, &mut backend)?;
    assert!(!retained.rule_enabled);
    assert_eq!(backend.calls, ["rule state", "probe runtime"]);
    assert_eq!(fs::read(&hook)?, bytes);

    backend.calls.clear();
    backend.enabled = Some(true);
    let declined = reconcile_rtk(home.path(), RtkSelection::Set(false), &mut backend)?;
    assert!(!declined.rule_enabled);
    assert_eq!(backend.calls, ["rule state", "disable", "probe runtime"]);
    assert_eq!(fs::read(&hook)?, bytes);

    backend.calls.clear();
    backend.provision = Some(RtkBinary {
        path: home.path().join("available-rtk"),
        version: "0.45.0".into(),
    });
    backend.reject_rule_write = true;
    let unrelated = write_fixture(home.path(), "user.txt", b"keep")?;
    let error = reconcile_rtk(home.path(), RtkSelection::Set(true), &mut backend)
        .expect_err("the scoped rule update failed");
    assert!(format!("{error:#}").contains("rule service unavailable"));
    assert_eq!(fs::read(unrelated)?, b"keep");
    Ok(())
}

#[test]
fn modified_managed_rtk_binary_is_retained() -> anyhow::Result<()> {
    let home = TempDir::new()?;
    let (managed, sidecar) = managed_runtime(home.path())?;
    fs::write(&managed.path, b"user replacement")?;
    let mut backend = Backend {
        enabled: Some(true),
        ..Backend::default()
    };

    let removal = uninstall_rtk(home.path(), &mut backend)?;
    assert!(removal.rule_disabled);
    assert!(removal.cleanup.removed.is_empty());
    assert!(removal
        .cleanup
        .conflicts
        .iter()
        .any(|item| item.contains("modified")));
    assert_eq!(fs::read(managed.path)?, b"user replacement");
    assert!(sidecar.is_file());
    Ok(())
}
