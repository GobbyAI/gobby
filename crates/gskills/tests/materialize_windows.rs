#![cfg(windows)]

use std::ffi::OsStr;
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
use gobby_core::durable_file::try_exclusive_lock;
use gobby_core::files_home::WindowsCacheDir;
use gobby_skills::materialize::{
    MaterializeError, ScriptSnapshot, publish_literal_generation, publish_scripts,
};
use gobby_skills::scanner::ScanFile;
use gobby_skills::script_cache::{lock_root, lock_root_async, scripts_root};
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
    let namespace_path = root.parent().context("lock root namespace")?;
    let cache_path = namespace_path.parent().context("lock root cache")?;
    let home = WindowsCacheDir::hold_home(cache_path.parent().context("lock root home")?)?;
    let namespace = home
        .open_child(OsStr::new("cache"))?
        .open_child(OsStr::new("skill-scripts"))?;
    let sidecar = namespace.open_or_create_lock(OsStr::new(".skill-1.gobby-root.lock"))?;
    assert!(
        !try_exclusive_lock(&sidecar)?,
        "native byte lock was not contended"
    );
    drop(sidecar);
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

fn snapshot<'a>(files: &'a [ScanFile<'a>]) -> ScriptSnapshot<'a> {
    ScriptSnapshot {
        skill_id: "skill-1",
        skill_name: "report",
        source_type: None,
        external: false,
        body: "# Report",
        files,
        metadata: None,
    }
}

#[test]
fn windows_refuses_ambiguous_payload_names() -> Result<()> {
    let home = Home::new()?;
    for path in [
        "scripts/../outside",
        "scripts//main.py",
        "scripts/nul.txt",
        "scripts/LPT².js",
        "scripts/main.py ",
        "scripts/main.py:stream",
        "scripts/part\\main.py",
    ] {
        let files = [ScanFile {
            path,
            content: "sample",
        }];
        assert!(
            matches!(
                publish_scripts(&home.0, &snapshot(&files)),
                Err(MaterializeError::UnsafePath(_))
            ),
            "accepted {path}"
        );
        assert!(!home.0.join("cache").try_exists()?);
    }
    Ok(())
}

#[test]
fn windows_scanner_refusal_leaves_cache_untouched() -> Result<()> {
    let home = Home::new()?;
    let external = ScriptSnapshot {
        external: true,
        body: "Synthetic number 000-00-0000",
        ..snapshot(&[])
    };
    let cache = home.0.join("cache");
    assert!(matches!(
        publish_scripts(&home.0, &external),
        Err(MaterializeError::Unsafe(_))
    ));
    assert!(!cache.try_exists()?);
    fs::create_dir(&cache)?;
    fs::write(cache.join("sentinel"), b"untouched")?;
    assert!(matches!(
        publish_scripts(&home.0, &external),
        Err(MaterializeError::Unsafe(_))
    ));
    assert_eq!(fs::read(cache.join("sentinel"))?, b"untouched");
    assert_eq!(fs::read_dir(cache)?.count(), 1);
    Ok(())
}

#[test]
fn windows_refuses_unadmitted_cache_objects() -> Result<()> {
    let home = Home::new()?;
    let target = Home::new()?;
    fs::write(target.0.join("sentinel"), b"untouched")?;
    std::os::windows::fs::symlink_dir(&target.0, home.0.join("cache"))
        .context("create mandatory native reparse fixture")?;
    assert!(publish_scripts(&home.0, &snapshot(&[])).is_err());
    assert_eq!(fs::read(target.0.join("sentinel"))?, b"untouched");
    assert_eq!(fs::read_dir(&target.0)?.count(), 1);
    fs::remove_dir(home.0.join("cache"))?;
    let root = home.0.join("cache/skill-scripts/skill-1");
    fs::create_dir_all(&root)?;
    fs::write(
        root.join("owner.json"),
        br#"{"schema_version":1,"skill_id":"unrelated","skill_name":"report"}"#,
    )?;
    assert_eq!(
        publish_scripts(&home.0, &snapshot(&[])),
        Err(MaterializeError::Unowned(root.clone()))
    );
    let sidecar = root
        .parent()
        .context("namespace")?
        .join(".skill-1.gobby-root.lock");
    fs::remove_file(&sidecar)?;
    fs::create_dir(&sidecar)?;
    assert!(matches!(
        publish_scripts(&home.0, &snapshot(&[])),
        Err(MaterializeError::Io(_))
    ));
    assert!(sidecar.is_dir());
    Ok(())
}

#[tokio::test]
async fn windows_cancelled_waiter_does_not_take_the_lock() -> Result<()> {
    let home = Home::new()?;
    let root = scripts_root(&home.0, "skill-1");
    fs::create_dir_all(&root)?;
    let held = lock_root(&root)?;
    {
        let mut waiter = std::pin::pin!(lock_root_async(&root));
        poll_fn(|cx| {
            assert!(waiter.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
    }
    drop(held);
    let _new_lock = tokio::time::timeout(DEADLINE, lock_root_async(&root)).await??;
    Ok(())
}

#[test]
fn windows_lock_refuses_non_native_cache_spelling() -> Result<()> {
    let home = Home::new()?;
    let root = scripts_root(&home.0, "skill-1");
    fs::create_dir_all(&root)?;
    for relative in [
        r"cache\skill-scripts/skill-1",
        r"cache\.\skill-scripts\skill-1",
        r"cache\skill-scripts\skill-1\",
    ] {
        let mut raw = home.0.as_os_str().to_owned();
        raw.push(r"\");
        raw.push(relative);
        let error = lock_root(Path::new(&raw)).err().context(relative)?;
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput, "{relative}");
    }
    let _lock = lock_root(&root)?;
    Ok(())
}

#[test]
fn windows_concurrent_publish_has_one_complete_generation() -> Result<()> {
    let home = Home::new()?;
    let files = [ScanFile {
        path: "scripts/report.py",
        content: "sample",
    }];
    let snapshot = snapshot(&files);
    let barrier = std::sync::Barrier::new(2);
    let (first, second) = thread::scope(|scope| {
        let publish = || {
            barrier.wait();
            publish_scripts(&home.0, &snapshot)
        };
        let first = scope.spawn(publish);
        let second = publish();
        (first.join().expect("publication worker panicked"), second)
    });
    let first = first?;
    assert_eq!(first, second?);
    assert_eq!(fs::read(first.scripts_dir().join("report.py"))?, b"sample");
    assert_eq!(fs::read_dir(first.root())?.count(), 2);
    Ok(())
}

#[test]
fn windows_interrupted_stage_can_retry() -> Result<()> {
    let home = Home::new()?;
    let files = [
        ScanFile {
            path: "scripts/report.py",
            content: "first",
        },
        ScanFile {
            path: "scripts/REPORT.PY",
            content: "aliased",
        },
    ];
    assert!(publish_scripts(&home.0, &snapshot(&files)).is_err());
    let namespace = home.0.join("cache/skill-scripts");
    assert!(!namespace.join("skill-1").try_exists()?);
    assert_eq!(
        fs::read_dir(&namespace)?.count(),
        1,
        "failed stage was retained"
    );
    let published = publish_scripts(&home.0, &snapshot(&files[..1]))?;
    assert_eq!(
        fs::read(published.scripts_dir().join("report.py"))?,
        b"first"
    );
    Ok(())
}

#[test]
fn windows_preserves_unproved_existing_generation() -> Result<()> {
    let home = Home::new()?;
    let files = [ScanFile {
        path: "scripts/report.py",
        content: "original",
    }];
    let snapshot = snapshot(&files);
    let published = publish_scripts(&home.0, &snapshot)?;
    let script = published.scripts_dir().join("report.py");
    fs::write(&script, b"unverified")?;
    assert!(publish_scripts(&home.0, &snapshot).is_err());
    assert_eq!(fs::read(script)?, b"unverified");
    Ok(())
}

#[test]
fn windows_refuses_misspelled_root_and_generation() -> Result<()> {
    let home = Home::new()?;
    let snapshot = snapshot(&[]);
    let published = publish_scripts(&home.0, &snapshot)?;

    for path in [published.root(), published.generation()] {
        let leaf = path.file_name().context("published directory name")?;
        let wrong = path.with_file_name(leaf.to_ascii_uppercase());
        assert_ne!(wrong.as_os_str(), path.as_os_str());
        let temporary = path.with_file_name("case-test-intermediate");
        fs::rename(path, &temporary)?;
        fs::rename(&temporary, &wrong)?;
        assert!(matches!(
            publish_scripts(&home.0, &snapshot),
            Err(MaterializeError::Io(std::io::ErrorKind::InvalidData))
        ));
        fs::rename(&wrong, &temporary)?;
        fs::rename(&temporary, path)?;
        assert_eq!(publish_scripts(&home.0, &snapshot)?, published);
    }
    Ok(())
}

#[test]
fn windows_refuses_literal_callback_without_effects() -> Result<()> {
    let home = Home::new()?;
    assert_eq!(
        publish_literal_generation(&home.0.join("literal"), "", &[], |_| {
            panic!("literal publication invoked its callback on Windows")
        }),
        Err(MaterializeError::Unavailable)
    );
    assert_eq!(fs::read_dir(&home.0)?.count(), 0);
    Ok(())
}

#[test]
fn windows_parent_flush_retry_preserves_winner() -> Result<()> {
    use std::os::windows::fs::OpenOptionsExt as _;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_SHARE_READ: u32 = 1;
    const FILE_SHARE_DELETE: u32 = 4;

    let home = Home::new()?;
    let namespace_path = home.0.join("cache/skill-scripts");
    fs::create_dir_all(&namespace_path)?;
    let skills_home = WindowsCacheDir::hold_home(&home.0)?;
    let namespace = skills_home
        .open_child(OsStr::new("cache"))?
        .open_child(OsStr::new("skill-scripts"))?;
    let namespace_name = OsStr::new("skill-1");
    let block_flush = |path: &Path| {
        fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)
    };
    let first = publish_scripts(&home.0, &snapshot(&[]))?;
    let root = namespace.open_child(namespace_name)?;
    let original_root = root.root_identity();
    let blocked = block_flush(&namespace_path)?;
    assert!(publish_scripts(&home.0, &snapshot(&[])).is_err());
    assert!(publish_scripts(&home.0, &snapshot(&[])).is_err());
    let initial_names = root.names()?;
    let changed = [ScanFile {
        path: "scripts/report.py",
        content: "second generation",
    }];
    assert!(publish_scripts(&home.0, &snapshot(&changed)).is_err());
    assert_eq!(root.names()?, initial_names);
    assert_eq!(
        namespace.open_child(namespace_name)?.root_identity(),
        original_root
    );
    drop(blocked);
    assert_eq!(publish_scripts(&home.0, &snapshot(&[]))?, first);
    assert_eq!(
        namespace.open_child(namespace_name)?.root_identity(),
        original_root
    );

    let second = publish_scripts(&home.0, &snapshot(&changed))?;
    let added = second.generation().file_name().context("generation name")?;
    let generation = root.open_child(added)?;
    let original_generation = generation.root_identity();
    let blocked = block_flush(root.path())?;
    assert!(publish_scripts(&home.0, &snapshot(&changed)).is_err());
    assert!(publish_scripts(&home.0, &snapshot(&changed)).is_err());
    assert_eq!(root.open_child(added)?.root_identity(), original_generation);
    drop(blocked);
    let retried = publish_scripts(&home.0, &snapshot(&changed))?;
    assert_eq!(root.open_child(added)?.root_identity(), original_generation);
    assert_eq!(retried.generation(), generation.path());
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
    let root = scripts_root(&home.0, "skill-1");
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
