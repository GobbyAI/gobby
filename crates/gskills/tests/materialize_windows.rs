#![cfg(windows)]

use std::fs;
use std::future::{Future, poll_fn};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::task::Poll;
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};
use gobby_skills::materialize::{ScriptSnapshot, publish_scripts};
use gobby_skills::scanner::ScanFile;
use gobby_skills::script_cache::{lock_root, lock_root_async};
use serde_json::Value;
use uuid::Uuid;

struct Home(PathBuf);

impl Home {
    fn new() -> Result<Self> {
        let path = std::env::temp_dir().join(format!("gobby-windows-cache-{}", Uuid::new_v4()));
        fs::create_dir(&path)?;
        Ok(Self(path))
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn windows_publishes_and_reuses_stored_scripts() -> Result<()> {
    let home = Home::new()?;
    let payload = "print('hello')\n";
    let files = [ScanFile {
        path: "scripts/nested/report.py",
        content: payload,
    }];
    let snapshot = ScriptSnapshot {
        skill_id: "skill-1",
        skill_name: "report",
        source_type: None,
        external: false,
        body: "# Report",
        files: &files,
        metadata: None,
    };

    let first = publish_scripts(&home.0, &snapshot).context("publish stored scripts on Windows")?;
    let again = publish_scripts(&home.0, &snapshot).context("reuse stored scripts on Windows")?;
    assert_eq!(again, first);
    assert_eq!(
        fs::read_to_string(first.scripts_dir().join("nested/report.py"))?,
        payload
    );
    let owner: Value = serde_json::from_slice(&fs::read(first.root().join("owner.json"))?)?;
    assert_eq!(owner["skill_id"], "skill-1");
    assert_eq!(owner["skill_name"], "report");
    let provenance: Value =
        serde_json::from_slice(&fs::read(first.generation().join("provenance.json"))?)?;
    assert_eq!(provenance["skill_id"], "skill-1");
    assert_eq!(provenance["external_source"], false);
    Ok(())
}

const CHILD_ROOT: &str = "GOBBY_TEST_WINDOWS_CACHE_LOCK_ROOT";
const DEADLINE: Duration = Duration::from_secs(15);
const WAITING: &str = "GOBBY_WINDOWS_LOCK_WAITING";
const ENTERED: &str = "GOBBY_WINDOWS_LOCK_ENTERED";

struct Contender(Child);

impl Drop for Contender {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

async fn contend_for_root(root: &Path) -> Result<()> {
    let mut lock = std::pin::pin!(lock_root_async(root));
    poll_fn(|cx| {
        Poll::Ready(match lock.as_mut().poll(cx) {
            Poll::Pending => Ok(()),
            Poll::Ready(Ok(_)) => Err(anyhow::anyhow!("contender entered while root was held")),
            Poll::Ready(Err(error)) => Err(error.into()),
        })
    })
    .await?;
    println!("{WAITING}");
    let _lock = tokio::time::timeout(DEADLINE, lock).await??;
    println!("{ENTERED}");
    Ok(())
}

#[test]
fn windows_cache_lock_serializes_and_releases() -> Result<()> {
    if let Some(root) = std::env::var_os(CHILD_ROOT) {
        return tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()?
            .block_on(contend_for_root(Path::new(&root)));
    }

    let home = Home::new()?;
    let root = home.0.join("cache/skill-scripts/skill-1");
    fs::create_dir_all(&root)?;
    let held = lock_root(&root).context("acquire native Windows root lock")?;
    let mut contender = Contender(
        Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "windows_cache_lock_serializes_and_releases",
                "--nocapture",
            ])
            .env(CHILD_ROOT, &root)
            .stdout(Stdio::piped())
            .spawn()?,
    );
    let stdout = contender.0.stdout.take().context("contender stdout")?;
    let (send, receive) = mpsc::channel();
    let reader = thread::spawn(move || -> Result<()> {
        for line in BufReader::new(stdout).lines() {
            let line = line?;
            if let Some(marker) = [WAITING, ENTERED]
                .into_iter()
                .find(|marker| line.ends_with(*marker))
            {
                send.send(marker)?;
            }
        }
        Ok(())
    });
    assert_eq!(receive.recv_timeout(DEADLINE)?, WAITING);
    assert_eq!(receive.try_recv(), Err(mpsc::TryRecvError::Empty));
    drop(held);

    assert_eq!(receive.recv_timeout(DEADLINE)?, ENTERED);
    assert_eq!(
        receive.recv_timeout(DEADLINE),
        Err(mpsc::RecvTimeoutError::Disconnected)
    );
    reader.join().expect("contender stdout reader panicked")?;
    let status = contender.0.wait()?;
    assert!(status.success(), "contender failed after release: {status}");
    Ok(())
}
