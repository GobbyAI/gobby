use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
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

#[tokio::test]
async fn windows_reports_published_scripts_through_prepare() -> Result<()> {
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
    let payload = "print('hello')\n";
    let reply = materializer
        .inner
        .prepare(StoredSkill {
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
        })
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
