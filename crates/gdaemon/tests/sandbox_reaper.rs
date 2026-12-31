//! The native sandbox reaper against Python's `sandbox_reaper.py`: `_reap_roots`
//! (:264-351) retains the monitor backlog (`_retain_monitor_backlog`, :148-195) and the
//! newest violation log with its settings (`_run_artifact`, `_retain_run_artifact`,
//! :102-145), all or nothing, then removes the roots without following links
//! (`_remove_root`, :198-261). `reap_terminal_sandbox_run` (:373-376) and
//! `record_sandbox_retention` (:379-402) give the SessionEnd result. Every case runs in
//! its own temporary home with the socket directory overridden into it.

mod exec_grace;
mod runner;
mod sweep;

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::ErrorKind;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use gobby_agents::termination::SandboxViolations;
use gobby_daemon::hook_session_end::{
    SessionEndSandboxReaping, SessionEndSandboxRequest, SessionEndScope,
};
use gobby_daemon::nodes::agents::sandbox::reaper::{SandboxReap, SandboxReaper, StartupReapLimits};
use tempfile::TempDir;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const RUN: &str = "0b6f2c1e-8d4a-4f7b-9c3e-5a1d2e3f4a5b";

/// A temporary daemon home whose SRT socket directory is overridden into it.
struct Home {
    dir: TempDir,
    socket: PathBuf,
}

impl Home {
    fn new() -> TestResult<Self> {
        let dir = TempDir::new()?;
        let socket = dir.path().join("sock");
        fs::create_dir(&socket)?;
        fs::set_permissions(&socket, fs::Permissions::from_mode(0o700))?;
        Ok(Self { dir, socket })
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn reaper(&self) -> SandboxReaper {
        let env = BTreeMap::from([(
            "GOBBY_SRT_SOCKET_DIR".to_owned(),
            self.socket.to_string_lossy().into_owned(),
        )]);
        SandboxReaper::new(self.path().to_path_buf(), &env)
    }

    fn sandbox_root(&self, run: &str) -> PathBuf {
        self.path().join("run").join("sandbox").join(run)
    }

    fn managed_root(&self, run: &str) -> PathBuf {
        self.path()
            .join("runtime")
            .join("managed-executions")
            .join(run)
    }

    fn retention(&self) -> PathBuf {
        self.path().join("logs").join("sandbox-violations")
    }
}

fn write(path: &Path, body: &str) -> TestResult {
    fs::create_dir_all(path.parent().ok_or("fixture path has no parent")?)?;
    fs::write(path, body)?;
    Ok(())
}

fn age(path: &Path, by: Duration) -> TestResult {
    let file = File::options().write(true).open(path)?;
    file.set_modified(SystemTime::now() - by)?;
    Ok(())
}

fn mode(path: &Path) -> TestResult<u32> {
    Ok(fs::symlink_metadata(path)?.permissions().mode() & 0o777)
}

fn absent(path: &Path) -> bool {
    fs::symlink_metadata(path).is_err_and(|error| error.kind() == ErrorKind::NotFound)
}

#[test]
fn reap_removes_both_roots_and_retains_newest_log_with_its_settings() -> TestResult {
    let home = Home::new()?;
    let old_log = home.sandbox_root(RUN).join("logs/violations.jsonl");
    write(&old_log, "{\"old\":1}\n")?;
    write(
        &home.sandbox_root(RUN).join("assets/settings.json"),
        "{\"old\":true}",
    )?;
    age(&old_log, Duration::from_secs(120))?;
    write(
        &home.managed_root(RUN).join("logs/violations.jsonl"),
        "{\"new\":1}\n{\"new\":2}\n",
    )?;
    write(
        &home.managed_root(RUN).join("assets/settings.json"),
        "{\"new\":true}",
    )?;

    let reaped = home.reaper().reap_roots(RUN)?;

    let retained_log = home.retention().join(format!("{RUN}.jsonl"));
    let retained_settings = home.retention().join(format!("{RUN}.settings.json"));
    assert_eq!(reaped.removed_roots, 2);
    assert_eq!(reaped.skipped_roots, 0);
    assert!(reaped.removed_bytes > 0);
    assert_eq!(reaped.retained_violation_log, Some(retained_log.clone()));
    assert_eq!(reaped.retained_settings, Some(retained_settings.clone()));
    assert!(absent(&home.sandbox_root(RUN)));
    assert!(absent(&home.managed_root(RUN)));
    assert_eq!(
        fs::read_to_string(&retained_log)?,
        "{\"new\":1}\n{\"new\":2}\n"
    );
    assert_eq!(fs::read_to_string(&retained_settings)?, "{\"new\":true}");
    assert_eq!(mode(&retained_log)?, 0o600);
    assert_eq!(mode(&retained_settings)?, 0o600);
    assert_eq!(mode(&home.retention())?, 0o700);
    Ok(())
}

/// Born passing: an absent root is neither removed nor skipped.
#[test]
fn reap_without_roots_changes_nothing() -> TestResult {
    let home = Home::new()?;
    let reaped = home.reaper().reap_roots(RUN)?;
    assert_eq!(reaped, SandboxReap::default());
    assert!(absent(&home.retention()));
    Ok(())
}

#[test]
fn retention_failure_keeps_the_log_root() -> TestResult {
    let home = Home::new()?;
    write(
        &home.sandbox_root(RUN).join("logs/violations.jsonl"),
        "{}\n",
    )?;
    write(&home.managed_root(RUN).join("assets/settings.json"), "{}")?;
    // A file where the retention directory belongs makes every copy fail.
    write(&home.retention(), "not a directory")?;

    let reaped = home.reaper().reap_roots(RUN)?;

    assert_eq!(reaped.removed_roots, 1);
    assert_eq!(reaped.skipped_roots, 1);
    assert_eq!(reaped.first_skipped_path, Some(home.sandbox_root(RUN)));
    assert_eq!(reaped.retained_violation_log, None);
    assert_eq!(reaped.retained_settings, None);
    assert!(
        home.sandbox_root(RUN)
            .join("logs/violations.jsonl")
            .is_file()
    );
    assert!(absent(&home.managed_root(RUN)));
    Ok(())
}

#[test]
fn root_without_log_is_removed_without_retention() -> TestResult {
    let home = Home::new()?;
    write(&home.managed_root(RUN).join("assets/settings.json"), "{}")?;

    let reaped = home.reaper().reap_roots(RUN)?;

    assert_eq!(reaped.removed_roots, 1);
    assert_eq!(reaped.retained_violation_log, None);
    assert_eq!(reaped.retained_settings, None);
    assert!(absent(&home.managed_root(RUN)));
    assert!(absent(
        &home.retention().join(format!("{RUN}.settings.json"))
    ));
    Ok(())
}

#[test]
fn monitor_backlog_is_appended_to_retention() -> TestResult {
    let home = Home::new()?;
    let backlog = home.socket.join(format!("{RUN}.srt-backlog.jsonl"));
    write(&backlog, "{\"b\":1}\n")?;
    let retained = home
        .retention()
        .join(format!("{RUN}.monitor-backlog.jsonl"));
    write(&retained, "{\"b\":0}\n")?;

    home.reaper().reap_roots(RUN)?;

    assert_eq!(fs::read_to_string(&retained)?, "{\"b\":0}\n{\"b\":1}\n");
    assert_eq!(mode(&retained)?, 0o600);
    assert!(absent(&backlog));
    Ok(())
}

#[test]
fn symlinked_root_is_unlinked_and_its_target_kept() -> TestResult {
    let home = Home::new()?;
    let outside = TempDir::new()?;
    let kept = outside.path().join("kept.txt");
    write(&kept, "kept")?;
    let root = home.sandbox_root(RUN);
    fs::create_dir_all(root.parent().ok_or("root has no parent")?)?;
    symlink(outside.path(), &root)?;

    let reaped = home.reaper().reap_roots(RUN)?;

    assert_eq!(reaped.removed_roots, 1);
    assert!(absent(&root));
    assert_eq!(fs::read_to_string(&kept)?, "kept");
    Ok(())
}

#[test]
fn links_and_read_only_directories_inside_a_root() -> TestResult {
    let home = Home::new()?;
    let outside = TempDir::new()?;
    let kept = outside.path().join("kept.txt");
    write(&kept, "kept")?;
    let root = home.managed_root(RUN);
    let locked = root.join("locked");
    write(&locked.join("inner.txt"), "inner")?;
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o500))?;
    symlink(outside.path(), root.join("escape"))?;

    let reaped = home.reaper().reap_roots(RUN)?;

    assert_eq!(reaped.removed_roots, 1);
    assert_eq!(reaped.skipped_roots, 0);
    assert!(absent(&root));
    assert_eq!(fs::read_to_string(&kept)?, "kept");
    Ok(())
}

/// A registered short temp directory, removed when the test fails before the reaper does.
struct RunTmp(PathBuf);

impl Drop for RunTmp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn registered_run_tmp_is_removed_with_its_root() -> TestResult {
    let home = Home::new()?;
    let suffix: String = Uuid::new_v4().simple().to_string()[..8].to_owned();
    let run_tmp = RunTmp(fs::canonicalize(std::env::temp_dir())?.join(format!("gobby-{suffix}")));
    write(&run_tmp.0.join("scratch.txt"), "scratch")?;
    let root = home.sandbox_root(RUN);
    write(&root.join("tmp-path"), &run_tmp.0.to_string_lossy())?;

    let reaped = home.reaper().reap_roots(RUN)?;

    assert_eq!(reaped.removed_roots, 1);
    assert!(absent(&root));
    assert!(absent(&run_tmp.0));
    Ok(())
}

#[test]
fn invalid_run_ids_are_refused() -> TestResult {
    let home = Home::new()?;
    for run in ["", ".", "..", "a/b"] {
        let refused = home.reaper().reap_roots(run);
        assert_eq!(
            refused.map_err(|error| error.kind()),
            Err(ErrorKind::InvalidInput),
            "{run:?}"
        );
    }
    Ok(())
}

fn request(run_id: Uuid) -> SessionEndSandboxRequest {
    SessionEndSandboxRequest {
        scope: SessionEndScope {
            machine_id: Uuid::new_v4(),
            project_id: Uuid::new_v4(),
        },
        session_id: Uuid::new_v4(),
        run_id,
    }
}

#[tokio::test]
async fn session_end_reap_returns_retention_and_count() -> TestResult {
    let home = Home::new()?;
    let run_id = Uuid::new_v4();
    let run = run_id.to_string();
    write(
        &home.managed_root(&run).join("logs/violations.jsonl"),
        "{\"a\":1}\n\n{\"b\":2}\n",
    )?;
    write(&home.managed_root(&run).join("assets/settings.json"), "{}")?;

    let reaped = home.reaper().reap(request(run_id)).await?;

    let retained_log = home.retention().join(format!("{run}.jsonl"));
    let retained_settings = home.retention().join(format!("{run}.settings.json"));
    assert_eq!(
        reaped.retained.violation_path.as_deref(),
        retained_log.to_str()
    );
    assert_eq!(
        reaped.retained.settings_path.as_deref(),
        retained_settings.to_str()
    );
    assert_eq!(
        reaped.violations,
        Some(SandboxViolations {
            count: 2,
            truncated: false,
        })
    );
    assert!(absent(&home.managed_root(&run)));
    Ok(())
}

#[tokio::test]
async fn session_end_reap_without_log_retains_nothing() -> TestResult {
    let home = Home::new()?;
    let run_id = Uuid::new_v4();
    let run = run_id.to_string();
    write(&home.sandbox_root(&run).join("assets/settings.json"), "{}")?;

    let reaped = home.reaper().reap(request(run_id)).await?;

    assert_eq!(reaped.retained.violation_path, None);
    assert_eq!(reaped.retained.settings_path, None);
    assert_eq!(reaped.violations, None);
    assert!(absent(&home.sandbox_root(&run)));
    Ok(())
}

#[test]
fn node_startup_reaps_only_stale_unowned_roots_and_retains_diagnostics() -> TestResult {
    use std::collections::BTreeSet;

    let home = Home::new()?;
    let stale_id: Uuid = RUN.parse()?;
    let owned_id = Uuid::new_v4();
    let stale = home.sandbox_root(RUN);
    let fresh_sibling = home.managed_root(RUN);
    let owned = home.sandbox_root(&owned_id.to_string());
    let unknown = home.managed_root("unrecognized-directory");
    let log = "{\"operation\":\"read\"}\n";
    write(&stale.join("logs/violations.jsonl"), log)?;
    write(&stale.join("assets/settings.json"), "{}")?;
    for root in [&fresh_sibling, &owned, &unknown] {
        fs::create_dir_all(root)?;
    }
    let now = SystemTime::now();
    let min_age = Duration::from_secs(3600);
    for root in [&stale, &owned, &unknown] {
        File::open(root)?.set_modified(now - min_age - Duration::from_secs(1))?;
    }
    File::open(&fresh_sibling)?.set_modified(now - min_age)?;

    let limits = StartupReapLimits::from_settings(&BTreeMap::new());
    let bounded = StartupReapLimits {
        artifact_bytes: 1,
        ..limits
    };
    let skipped = home.reaper().reap_node_startup_roots(
        &BTreeSet::from([owned_id]),
        now,
        min_age,
        bounded,
        || true,
    )?;
    assert_eq!(skipped[&stale_id].skipped_roots, 1);
    assert!(stale.is_dir());
    let reaped = home.reaper().reap_node_startup_roots(
        &BTreeSet::from([owned_id]),
        now,
        min_age,
        limits,
        || true,
    )?;

    assert_eq!(reaped.len(), 1);
    assert_eq!(reaped[&stale_id].removed_roots, 1);
    assert!(!stale.try_exists()?);
    assert!(fresh_sibling.is_dir() && owned.is_dir() && unknown.is_dir());
    let retained_log = reaped[&stale_id].retained_violation_log.as_ref().unwrap();
    let retained_settings = reaped[&stale_id].retained_settings.as_ref().unwrap();
    assert_eq!(fs::read_to_string(retained_log)?, log);
    assert_eq!(fs::read_to_string(retained_settings)?, "{}");
    let retention: serde_json::Value = serde_json::from_slice(&fs::read(
        home.retention().join(format!("{RUN}.retention.json")),
    )?)?;
    assert_eq!(
        retention["violation_log"],
        retained_log.file_name().unwrap().to_str().unwrap()
    );
    assert_eq!(
        retention["settings"],
        retained_settings.file_name().unwrap().to_str().unwrap()
    );
    Ok(())
}

#[test]
fn node_startup_preserves_published_pair_when_second_copy_exceeds_budget() -> TestResult {
    use std::collections::BTreeSet;

    let home = Home::new()?;
    let run: Uuid = RUN.parse()?;
    let root = home.sandbox_root(RUN);
    let now = SystemTime::now();
    let min_age = Duration::from_secs(3600);
    let stale = now - min_age - Duration::from_secs(1);
    write(&root.join("logs/violations.jsonl"), "previous log\n")?;
    write(&root.join("assets/settings.json"), "{}")?;
    File::open(&root)?.set_modified(stale)?;
    let limits = StartupReapLimits::from_settings(&BTreeMap::new());
    let reaped =
        home.reaper()
            .reap_node_startup_roots(&BTreeSet::new(), now, min_age, limits, || true)?;
    let retained_log = reaped[&run].retained_violation_log.as_ref().unwrap();
    let retained_settings = reaped[&run].retained_settings.as_ref().unwrap();
    let record = home.retention().join(format!("{RUN}.retention.json"));
    let published = fs::read(&record)?;

    let newer_log = "new diagnostic\n";
    write(&root.join("logs/violations.jsonl"), newer_log)?;
    write(&root.join("assets/settings.json"), "{\"updated\":true}")?;
    File::open(&root)?.set_modified(stale)?;
    let skipped = home.reaper().reap_node_startup_roots(
        &BTreeSet::new(),
        now,
        min_age,
        StartupReapLimits {
            artifact_bytes: newer_log.len().try_into()?,
            ..limits
        },
        || true,
    )?;
    assert_eq!(skipped[&run].skipped_roots, 1);
    assert!(root.is_dir());
    assert_eq!(fs::read(record)?, published);
    assert_eq!(fs::read_to_string(retained_log)?, "previous log\n");
    assert_eq!(fs::read_to_string(retained_settings)?, "{}");
    Ok(())
}

#[test]
fn node_startup_limits_the_cleanup_walk() -> TestResult {
    use std::collections::BTreeSet;

    let home = Home::new()?;
    let run: Uuid = RUN.parse()?;
    let root = home.sandbox_root(RUN);
    write(&root.join("cache/first"), "first")?;
    write(&root.join("cache/second"), "second")?;
    let now = SystemTime::now();
    let min_age = Duration::from_secs(3600);
    File::open(&root)?.set_modified(now - min_age - Duration::from_secs(1))?;
    let limits = StartupReapLimits::from_settings(&BTreeMap::new());
    let reaped = home.reaper().reap_node_startup_roots(
        &BTreeSet::new(),
        now,
        min_age,
        StartupReapLimits {
            entries: 2,
            ..limits
        },
        || true,
    )?;
    assert_eq!(reaped[&run].removed_roots, 0);
    assert_eq!(reaped[&run].skipped_roots, 1);
    assert_eq!(fs::read_to_string(root.join("cache/first"))?, "first");
    assert_eq!(fs::read_to_string(root.join("cache/second"))?, "second");
    Ok(())
}

#[test]
fn node_startup_leaves_recovered_run_temp_intact() -> TestResult {
    use std::collections::BTreeSet;

    let home = Home::new()?;
    let stale_id: Uuid = RUN.parse()?;
    let recovered_id = Uuid::new_v4();
    let stale = home.sandbox_root(RUN);
    let recovered = home.sandbox_root(&recovered_id.to_string());
    let temporary = tempfile::Builder::new()
        .prefix("gobby-")
        .rand_bytes(8)
        .tempdir_in(fs::canonicalize(std::env::temp_dir())?)?;
    let registration = temporary.path().to_str().unwrap();
    write(&recovered.join("tmp-path"), registration)?;
    write(&stale.join("tmp-path"), registration)?;
    let payload = temporary.path().join("recovered-data");
    write(&payload, "owned by the recovered run")?;
    let now = SystemTime::now();
    let min_age = Duration::from_secs(3600);
    for root in [&stale, &recovered] {
        File::open(root)?.set_modified(now - min_age - Duration::from_secs(1))?;
    }
    let reaped = home.reaper().reap_node_startup_roots(
        &BTreeSet::from([recovered_id]),
        now,
        min_age,
        StartupReapLimits::from_settings(&BTreeMap::new()),
        || true,
    )?;
    assert_eq!(reaped[&stale_id].removed_roots, 1);
    assert!(recovered.is_dir());
    assert_eq!(fs::read_to_string(payload)?, "owned by the recovered run");
    Ok(())
}
