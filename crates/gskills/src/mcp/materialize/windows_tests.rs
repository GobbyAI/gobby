use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use gobby_core::files_home::WindowsCacheDir;
use gobby_core::postgres_pool::{Pool, PoolSettings};

use crate::runtime::{ChildCommand, ChildRun};

use super::{ChildRunner, ScriptMaterializer, StoredScript, StoredSkill, Uuid};
use super::{Registry, sha256_hex};
use std::sync::Arc;

struct Home(PathBuf);

impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Default)]
struct ProbeRunner {
    probes: AtomicUsize,
}

impl ChildRunner for ProbeRunner {
    fn which(&self, program: &str) -> Option<PathBuf> {
        assert_eq!(program, "node");
        Some(PathBuf::from("node.exe"))
    }

    async fn probe(&self, command: ChildCommand<'_>, _limit: Duration) -> Option<(i32, String)> {
        assert_eq!(command.args, &["--version"]);
        self.probes.fetch_add(1, Ordering::Relaxed);
        Some((0, "v22.0.0\n".to_owned()))
    }

    async fn run_owned(
        &self,
        _command: ChildCommand<'_>,
        _spawned: &(dyn Fn(u32) + Sync),
    ) -> ChildRun {
        panic!("Windows materialization must not launch either optional installer");
    }
}

fn prepare_fixture() -> Result<(Home, ScriptMaterializer<ProbeRunner>)> {
    let path = std::env::temp_dir().join(format!("gobby-windows-prepare-{}", Uuid::new_v4()));
    fs::create_dir(&path)?;
    let home = Home(path);
    // The stored snapshot is supplied directly to prepare; this lazy pool is never connected.
    let pool = Pool::build(
        "postgresql://gobby_test:gobby_test@127.0.0.1:1/gobby_test",
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-skills-windows-prepare-test".to_owned(),
            acquire_timeout: Duration::from_secs(1),
        },
    )?;
    let materializer = ScriptMaterializer::new(
        Arc::new(Registry::new(pool, |_| {})),
        home.0.clone(),
        ProbeRunner::default(),
    );
    Ok((home, materializer))
}

fn report_skill() -> StoredSkill {
    let payload = "print('hello')\n";
    StoredSkill {
        id: Uuid::new_v4().to_string(),
        name: "report".to_owned(),
        content: "# Report".to_owned(),
        source_type: None,
        metadata: None,
        files: vec![StoredScript {
            path: Some("scripts/report.py".to_owned()),
            content: Some(payload.to_owned()),
            content_hash: Some(sha256_hex(payload)),
        }],
    }
}

#[tokio::test]
async fn windows_reports_published_scripts_through_prepare() -> Result<()> {
    let (_home, materializer) = prepare_fixture()?;
    let payload = "print('hello')\n";
    let reply = materializer
        .inner
        .prepare(report_skill())
        .await
        .unwrap_or_else(|error| panic!("ordinary Windows prepare refused publication: {error}"));

    let scripts_dir = PathBuf::from(
        reply["scripts_dir"]
            .as_str()
            .context("prepare did not report scripts_dir")?,
    );
    assert_eq!(fs::read_to_string(scripts_dir.join("report.py"))?, payload);
    assert_eq!(reply["files_written"], 1);
    assert_eq!(reply["node"]["version"], "22.0.0");
    assert_eq!(reply["parser_deps"]["installed"], false);
    assert_eq!(reply["browser"]["ready"], false);
    assert_eq!(materializer.inner.runner.probes.load(Ordering::Relaxed), 1);
    Ok(())
}

#[tokio::test]
async fn windows_refuses_changed_published_identity_before_probe_or_report() -> Result<()> {
    for fail_on_check in [1, 2] {
        let (home, materializer) = prepare_fixture()?;
        let wrong = WindowsCacheDir::hold_home(&home.0)?.root_identity();
        let skill = report_skill();
        let id = skill.id.clone();
        let mut checks = 0;
        let error = materializer
            .inner
            .prepare_with(skill, |publication| {
                checks += 1;
                if checks == fail_on_check {
                    publication.replace_expected_identity(wrong);
                }
            })
            .await
            .expect_err("mismatched identity must not return a scripts path");
        assert!(
            error.contains("Unsafe skill script path"),
            "unexpected refusal: {error}"
        );
        assert_eq!(checks, fail_on_check);
        assert_eq!(
            materializer.inner.runner.probes.load(Ordering::Relaxed),
            fail_on_check - 1
        );
        assert!(
            home.0
                .join("cache/skill-scripts")
                .join(id)
                .join("owner.json")
                .is_file()
        );
    }
    Ok(())
}
