// Unix publication and runtime fixtures. Native Windows cache coverage lives in materialize_windows.
#![cfg_attr(not(unix), allow(dead_code, unused_imports))]

use std::fs;
use std::future::Future;
use std::io;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::Result;
use gobby_core::durable_file::try_exclusive_lock;
use gobby_core::process_identity::process_birth_identity;
use gobby_skills::materialize::{
    MaterializeError, PublishedScripts, ScriptSnapshot, publish_literal_generation, publish_scripts,
};
use gobby_skills::runtime::{
    ChildCommand, ChildEnd, ChildRun, ChildRunner, NodeState, StderrHead, ensure_browser,
    ensure_dependencies, node_state,
};
use gobby_skills::scanner::ScanFile;
use gobby_skills::script_cache::{
    BROWSER_FETCH_OWNER_FILE, BROWSER_READY_FILE, BrowserReadiness, STAGE_OWNER_FILE, STAGE_PREFIX,
    StageState, browser_ready, dependencies_ready, generation_use_record, lock_root, sha256_bytes,
    sweep_stages, write_browser_readiness, write_dependency_ready, write_owner_state,
};
use serde_json::{Value, json};
use uuid::Uuid;

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> io::Result<Self> {
        let root =
            std::env::temp_dir().join(format!("gobby-skills-materialize-{}", Uuid::new_v4()));
        fs::create_dir(&root)?;
        Ok(Self(root))
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(unix)]
#[test]
fn literal_generation_preserves_previous_on_interruption() -> Result<()> {
    let fixture = Fixture::new()?;
    let previous = fixture.0.join("previous");
    let candidate = fixture.0.join("candidate");
    fs::create_dir(&previous)?;
    fs::write(previous.join("report.py"), "print('previous')\n")?;
    fs::write(
        previous.join("provenance.json"),
        "{\"revision\":\"previous\"}",
    )?;
    let files = [ScanFile {
        path: "scripts/report.py",
        content: "print('candidate')\n",
    }];

    let result = publish_literal_generation(&candidate, "# Example skill", &files, |stage| {
        assert_eq!(
            fs::read_to_string(stage.join("report.py")).as_deref().ok(),
            Some("print('candidate')\n")
        );
        assert!(!candidate.exists(), "candidate exposed before publication");
        Err(MaterializeError::Interrupted)
    });

    assert_eq!(
        fs::read_to_string(previous.join("report.py"))?,
        "print('previous')\n"
    );
    assert_eq!(
        fs::read_to_string(previous.join("provenance.json"))?,
        "{\"revision\":\"previous\"}"
    );
    assert!(!candidate.exists(), "interrupted generation became visible");
    assert_eq!(result, Err(MaterializeError::Interrupted));
    Ok(())
}

#[cfg(unix)]
#[test]
fn literal_generation_keeps_script_named_provenance_distinct() -> Result<()> {
    let fixture = Fixture::new()?;
    let generation = fixture.0.join("generation");
    let files = [
        ScanFile {
            path: "scripts/provenance.json",
            content: "{\"script\":true}\n",
        },
        ScanFile {
            path: "scripts/lib/report.py",
            content: "print('report')\n",
        },
    ];
    let mut seen = None;
    publish_literal_generation(&generation, "# Example skill", &files, |stage| {
        seen = Some(stage.to_path_buf());
        assert!(
            !generation.exists(),
            "generation exposed before publication"
        );
        Ok(())
    })?;

    let scripts = generation.join("scripts");
    assert_eq!(
        seen.as_deref().and_then(|stage| stage.file_name()),
        Some("scripts".as_ref())
    );
    assert_eq!(
        fs::read_to_string(scripts.join("provenance.json"))?,
        "{\"script\":true}\n"
    );
    assert_eq!(
        fs::read_to_string(scripts.join("lib/report.py"))?,
        "print('report')\n"
    );
    let provenance: Value =
        serde_json::from_str(&fs::read_to_string(generation.join("provenance.json"))?)?;
    assert_eq!(
        provenance["files"]["scripts/provenance.json"],
        Value::String(sha256("{\"script\":true}\n"))
    );
    assert!(!generation.join(STAGE_OWNER_FILE).exists());
    assert_eq!(stages(&fixture.0)?, Vec::<PathBuf>::new());
    Ok(())
}

#[cfg(unix)]
#[test]
fn literal_generation_refuses_unsafe_paths_without_effects() -> Result<()> {
    let fixture = Fixture::new()?;
    let generation = fixture.0.join("generation");
    for path in [
        "scripts/../escape.py",
        "other/report.py",
        "scripts/./",
        "scripts\\x.py",
        "scripts/C:x.py",
        "scripts/a:b/c.py",
        "scripts/x\0y.py",
        "C:/scripts/x.py",
    ] {
        let files = [ScanFile {
            path,
            content: "print('x')\n",
        }];
        let result = publish_literal_generation(&generation, "# Example skill", &files, |_| {
            panic!("checkpoint reached for {path}")
        });
        assert_eq!(result, Err(MaterializeError::UnsafePath(path.to_owned())));
    }
    assert_eq!(fs::read_dir(&fixture.0)?.count(), 0);
    Ok(())
}

#[cfg(unix)]
#[test]
fn published_scripts_reuse_owned_root_and_refuse_foreign_root() -> Result<()> {
    let fixture = Fixture::new()?;
    let files = [ScanFile {
        path: "scripts/report.py",
        content: "print('one')\n",
    }];
    let snapshot = snapshot("skill-1", "example", &files);
    let first = publish_scripts(&fixture.0, &snapshot)?;
    assert_eq!(first.root(), fixture.0.join("cache/skill-scripts/skill-1"));
    assert_eq!(first.scripts_dir(), first.generation().join("scripts"));
    assert_eq!(
        fs::read_to_string(first.scripts_dir().join("report.py"))?,
        "print('one')\n"
    );
    let owner: Value = serde_json::from_str(&fs::read_to_string(first.root().join("owner.json"))?)?;
    assert_eq!(owner["skill_id"], "skill-1");
    assert_eq!(owner["schema_version"], 1);

    let again = publish_scripts(&fixture.0, &snapshot)?;
    assert_eq!(again, first);

    // Provenance is compared by its parsed fields: another writer's formatting is reused,
    // a changed field is not.
    let provenance = first.generation().join("provenance.json");
    let canonical = fs::read_to_string(&provenance)?;
    let parsed: Value = serde_json::from_str(&canonical)?;
    let pretty = serde_json::to_string_pretty(&parsed)?;
    fs::write(&provenance, &pretty)?;
    assert_eq!(publish_scripts(&fixture.0, &snapshot)?, first);
    assert_eq!(
        fs::read_to_string(&provenance)?,
        pretty,
        "equal provenance rewritten"
    );
    let mut tampered = parsed.clone();
    tampered["skill_name"] = json!("other");
    fs::write(&provenance, tampered.to_string())?;
    assert_eq!(publish_scripts(&fixture.0, &snapshot)?, first);
    assert_eq!(
        fs::read_to_string(&provenance)?,
        canonical,
        "tampered provenance kept"
    );

    // A script reached through a symlinked directory is not part of a complete generation.
    #[cfg(unix)]
    {
        let nested = [ScanFile {
            path: "scripts/lib/util.py",
            content: "print('nested')\n",
        }];
        let nested_snapshot = crate::snapshot("skill-2", "nested", &nested);
        let published = publish_scripts(&fixture.0, &nested_snapshot)?;
        let lib = published.scripts_dir().join("lib");
        let outside = fixture.0.join("outside-lib");
        fs::rename(&lib, &outside)?;
        std::os::unix::fs::symlink(&outside, &lib)?;
        assert_eq!(publish_scripts(&fixture.0, &nested_snapshot)?, published);
        assert!(
            fs::symlink_metadata(&lib)?.is_dir(),
            "symlinked parent reused"
        );
        assert_eq!(
            fs::read_to_string(lib.join("util.py"))?,
            "print('nested')\n"
        );
    }

    let changed = [ScanFile {
        path: "scripts/report.py",
        content: "print('two')\n",
    }];
    let second = publish_scripts(&fixture.0, &snapshot_with(&snapshot, &changed))?;
    assert_ne!(second.generation(), first.generation());
    assert_eq!(
        fs::read_to_string(first.scripts_dir().join("report.py"))?,
        "print('one')\n"
    );
    assert_eq!(
        fs::read_to_string(second.scripts_dir().join("report.py"))?,
        "print('two')\n"
    );

    let renamed = ScriptSnapshot {
        skill_name: "impostor",
        ..snapshot_with(&snapshot, &files)
    };
    assert_eq!(
        publish_scripts(&fixture.0, &renamed),
        Err(MaterializeError::Unowned(first.root().to_path_buf()))
    );
    Ok(())
}

/// macOS can answer `NotFound` to one of two callers that create the same missing file at once.
#[cfg(unix)]
#[test]
fn simultaneous_first_locks_of_a_root_all_succeed() -> Result<()> {
    let fixture = Fixture::new()?;
    for round in 0..1000 {
        let root = fixture.0.join(round.to_string());
        let barrier = std::sync::Barrier::new(2);
        let lock = || {
            barrier.wait();
            lock_root(&root).map(drop).map_err(|error| error.kind())
        };
        let locked = std::thread::scope(|scope| {
            let other = scope.spawn(lock);
            [lock(), other.join().expect("the other caller ends")]
        });
        assert_eq!(locked, [Ok(()), Ok(())], "round {round}");
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn stage_sweep_removes_only_positively_finished_stages() -> Result<()> {
    let fixture = Fixture::new()?;
    let lock = lock_root(&fixture.0.join("root"))?;
    let (dead_pid, dead_birth) = (reaped_pid()?, 1.0);
    let own = std::process::id();
    let own_birth = process_birth_identity(own).map(|identity| identity.created_at);
    let record = |pid: u32, birth: f64, state: Value| -> Value {
        let mut value = json!({"schema_version": 1, "writer_pid": pid, "writer_created_at": birth});
        if let (Some(target), Some(source)) = (value.as_object_mut(), state.as_object()) {
            target.extend(source.clone());
        }
        value
    };
    let cases = [
        (
            "prelaunch-dead",
            Some(record(dead_pid, dead_birth, json!({"state": "prelaunch"}))),
            false,
        ),
        (
            "confirmed",
            Some(record(
                dead_pid,
                dead_birth,
                json!({"state": "teardown_confirmed"}),
            )),
            false,
        ),
        (
            "pending-dead",
            Some(record(
                dead_pid,
                dead_birth,
                json!({"state": "launch_pending"}),
            )),
            true,
        ),
        (
            "launched-dead",
            Some(record(
                dead_pid,
                dead_birth,
                json!({"state": "launched", "child_pid": dead_pid, "child_created_at": dead_birth}),
            )),
            true,
        ),
        (
            "prelaunch-live",
            own_birth.map(|birth| record(own, birth, json!({"state": "prelaunch"}))),
            true,
        ),
        ("missing", None, true),
        (
            "malformed",
            Some(json!({"schema_version": 2, "state": "teardown_confirmed"})),
            true,
        ),
    ];
    let mut expected = Vec::new();
    for (name, value, kept) in &cases {
        let stage = fixture.0.join(format!("{STAGE_PREFIX}deps-{name}"));
        fs::create_dir(&stage)?;
        fs::write(stage.join("partial.bin"), b"partial")?;
        if let Some(value) = value {
            fs::write(stage.join(STAGE_OWNER_FILE), serde_json::to_vec(value)?)?;
        }
        if *kept {
            expected.push(stage);
        }
    }
    let foreign = fixture.0.join(".gobby-stage-deps-python");
    fs::create_dir(&foreign)?;
    let generation = fixture.0.join("generation");
    fs::create_dir(&generation)?;
    expected.sort();

    assert_eq!(sweep_stages(&lock, &fixture.0)?, expected);
    for stage in &expected {
        assert!(
            stage.join("partial.bin").exists(),
            "{} lost its files",
            stage.display()
        );
    }
    assert!(foreign.exists() && generation.exists());
    assert!(
        !fixture
            .0
            .join(format!("{STAGE_PREFIX}deps-prelaunch-dead"))
            .exists()
    );
    assert!(
        !fixture
            .0
            .join(format!("{STAGE_PREFIX}deps-confirmed"))
            .exists()
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn runtime_dependencies_and_browser_reuse_require_real_artifacts() -> Result<()> {
    let fixture = Fixture::new()?;
    let scripts = fixture.0.join("scripts");
    let modules = scripts.join("node_modules");
    let lockfile = scripts.join("package-lock.json");
    fs::create_dir_all(&modules)?;
    let mark = |lock: &str| -> io::Result<()> {
        fs::write(&lockfile, lock)?;
        write_dependency_ready(&modules, &sha256(lock))
    };
    fs::write(&lockfile, LOCK)?;
    assert!(!dependencies_ready(&modules, &lockfile), "no marker");
    mark(LOCK)?;
    assert!(
        !dependencies_ready(&modules, &lockfile),
        "marker without package"
    );
    fs::create_dir_all(modules.join("pkg"))?;
    fs::write(modules.join("pkg/package.json"), "{\"version\":\"0.9.0\"}")?;
    assert!(!dependencies_ready(&modules, &lockfile), "other version");
    fs::write(modules.join("pkg/package.json"), "{\"version\":\"1.0.0\"}")?;
    assert!(dependencies_ready(&modules, &lockfile));
    fs::write(&lockfile, "{\"lockfileVersion\":3,\"changed\":true}")?;
    assert!(!dependencies_ready(&modules, &lockfile), "stale lock");
    fs::remove_file(&lockfile)?;
    assert!(!dependencies_ready(&modules, &lockfile), "missing lock");

    // Nested and scoped packages are required where the lock places them; optional, dev and
    // linked entries may be absent; a symlinked ancestor is not a contained directory.
    let nested = "{\"lockfileVersion\":2,\"packages\":{\"\":{},\
        \"node_modules/pkg\":{\"version\":\"1.0.0\"},\
        \"node_modules/pkg/node_modules/@scope/inner\":{\"version\":\"2.0.0\"},\
        \"node_modules/absent-optional\":{\"version\":\"1.0.0\",\"optional\":true},\
        \"node_modules/absent-dev\":{\"version\":\"1.0.0\",\"dev\":true},\
        \"node_modules/absent-peer\":{\"version\":\"1.0.0\",\"peer\":true},\
        \"node_modules/absent-extraneous\":{\"version\":\"1.0.0\",\"extraneous\":true},\
        \"node_modules/absent-link\":{\"resolved\":\"../elsewhere\",\"link\":true}}}";
    mark(nested)?;
    assert!(
        !dependencies_ready(&modules, &lockfile),
        "nested package missing"
    );
    let inner = modules.join("pkg/node_modules/@scope/inner");
    fs::create_dir_all(&inner)?;
    fs::write(inner.join("package.json"), "{\"version\":\"2.0.0\"}")?;
    assert!(dependencies_ready(&modules, &lockfile));
    #[cfg(unix)]
    {
        let real = fixture.0.join("outside-pkg");
        fs::rename(modules.join("pkg"), &real)?;
        std::os::unix::fs::symlink(&real, modules.join("pkg"))?;
        assert!(
            !dependencies_ready(&modules, &lockfile),
            "symlinked ancestor"
        );
        fs::remove_file(modules.join("pkg"))?;
        fs::rename(&real, modules.join("pkg"))?;
    }
    let version_one = "{\"lockfileVersion\":1,\"dependencies\":{\
        \"pkg\":{\"version\":\"1.0.0\",\"dependencies\":{\
        \"@scope/inner\":{\"version\":\"2.0.0\"}}},\
        \"absent-optional\":{\"version\":\"1.0.0\",\"optional\":true}}}";
    mark(version_one)?;
    assert!(
        dependencies_ready(&modules, &lockfile),
        "lockfile version 1"
    );
    fs::write(inner.join("package.json"), "{\"version\":\"2.0.1\"}")?;
    assert!(
        !dependencies_ready(&modules, &lockfile),
        "v1 nested version"
    );
    mark("{\"lockfileVersion\":3,\"packages\":{\"node_modules/../escape\":{}}}")?;
    assert!(
        !dependencies_ready(&modules, &lockfile),
        "escaping lock key"
    );
    mark("{\"lockfileVersion\":3}")?;
    assert!(
        !dependencies_ready(&modules, &lockfile),
        "lock without packages"
    );

    let cache = fixture.0.join("puppeteer");
    let expected = BrowserReadiness {
        platform: "test-platform".into(),
        puppeteer_version: "1.2.3".into(),
        browser_build: "100.0.1".into(),
        channel: "chrome".into(),
    };
    fs::create_dir_all(&cache)?;
    write_browser_readiness(&cache, &expected)?;
    assert!(!browser_ready(&cache, &expected), "record without artifact");
    let build = cache.join("chrome/test-100.0.1");
    fs::create_dir_all(build.join("bin"))?;
    fs::write(build.join("bin/browser"), b"binary")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert!(!browser_ready(&cache, &expected), "non-executable artifact");
        fs::set_permissions(build.join("bin/browser"), fs::Permissions::from_mode(0o755))?;
    }
    assert!(browser_ready(&cache, &expected));
    let other = BrowserReadiness {
        browser_build: "200.0.1".into(),
        ..expected.clone()
    };
    assert!(!browser_ready(&cache, &other), "artifact for another build");
    fs::write(cache.join(BROWSER_READY_FILE), "{\"platform\":\"\"}")?;
    assert!(!browser_ready(&cache, &expected), "malformed record");
    Ok(())
}

fn snapshot<'a>(id: &'a str, name: &'a str, files: &'a [ScanFile<'a>]) -> ScriptSnapshot<'a> {
    ScriptSnapshot {
        skill_id: id,
        skill_name: name,
        source_type: Some("local"),
        external: false,
        body: "# Example skill",
        files,
        metadata: None,
    }
}

fn snapshot_with<'a>(base: &ScriptSnapshot<'a>, files: &'a [ScanFile<'a>]) -> ScriptSnapshot<'a> {
    ScriptSnapshot {
        files,
        ..snapshot(base.skill_id, base.skill_name, files)
    }
}

fn stages(parent: &std::path::Path) -> io::Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    for entry in fs::read_dir(parent)? {
        let entry = entry?;
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with(STAGE_PREFIX)
        {
            found.push(entry.path());
        }
    }
    Ok(found)
}

fn sha256(text: &str) -> String {
    sha256_bytes(text.as_bytes())
}

/// A pid whose process has exited and been reaped.
fn reaped_pid() -> io::Result<u32> {
    let mut child = std::process::Command::new(std::env::current_exe()?)
        .arg("--list")
        .stdout(std::process::Stdio::null())
        .spawn()?;
    let pid = child.id();
    child.wait()?;
    Ok(pid)
}

/// A deterministic stand-in for the shared child owner.
struct FakeRunner {
    run: ChildRun,
    /// Files the fake child writes, relative to its working directory.
    writes: Vec<(&'static str, &'static [u8])>,
    /// The owner record the fake child expects to find launch-pending.
    record: Option<PathBuf>,
    /// A lock sidecar a concurrent writer tries during each launch.
    contended: Option<PathBuf>,
    /// Whether that writer found the sidecar held, per launch.
    contention: Mutex<Vec<bool>>,
    /// The launched child never settles, so the caller's future is dropped mid-run.
    hang: bool,
    calls: Mutex<usize>,
}

impl FakeRunner {
    fn new(end: ChildEnd, teardown_confirmed: bool) -> Self {
        Self {
            run: ChildRun {
                end,
                teardown_confirmed,
                stderr: StderrHead::default(),
            },
            writes: Vec::new(),
            record: None,
            contended: None,
            contention: Mutex::new(Vec::new()),
            hang: false,
            calls: Mutex::new(0),
        }
    }

    fn calls(&self) -> usize {
        self.calls.lock().map_or(usize::MAX, |calls| *calls)
    }

    fn contention(&self) -> Vec<bool> {
        self.contention
            .lock()
            .map(|seen| seen.clone())
            .unwrap_or_default()
    }
}

impl ChildRunner for FakeRunner {
    fn which(&self, program: &str) -> Option<PathBuf> {
        Some(PathBuf::from("/synthetic/bin").join(program))
    }

    fn probe(
        &self,
        _command: ChildCommand<'_>,
        _limit: Duration,
    ) -> impl Future<Output = Option<(i32, String)>> + Send {
        std::future::ready(Some((0, "v20.1.0\n".to_owned())))
    }

    fn run_owned(
        &self,
        command: ChildCommand<'_>,
        spawned: &(dyn Fn(u32) + Sync),
    ) -> impl Future<Output = ChildRun> + Send {
        let record = self
            .record
            .clone()
            .unwrap_or_else(|| command.cwd.join(STAGE_OWNER_FILE));
        assert_eq!(owner_state(&record).as_deref(), Some("launch_pending"));
        spawned(std::process::id());
        assert_eq!(owner_state(&record).as_deref(), Some("launched"));
        if let Some(sidecar) = &self.contended {
            let held = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(sidecar)
                .and_then(|file| try_exclusive_lock(&file))
                .is_ok_and(|acquired| !acquired);
            if let Ok(mut seen) = self.contention.lock() {
                seen.push(held);
            }
        }
        for (path, bytes) in &self.writes {
            let target = command.cwd.join(path);
            if let Some(parent) = target.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let _ = fs::write(target, bytes);
        }
        if let Ok(mut calls) = self.calls.lock() {
            *calls += 1;
        }
        let (run, hang) = (self.run.clone(), self.hang);
        async move {
            if hang {
                std::future::pending::<()>().await;
            }
            run
        }
    }
}

fn owner_state(record: &std::path::Path) -> Option<String> {
    let value: Value = serde_json::from_slice(&fs::read(record).ok()?).ok()?;
    value["state"].as_str().map(str::to_owned)
}

fn node() -> NodeState {
    NodeState {
        version: Some("20.1.0".into()),
        satisfies_floor: None,
        warning: None,
    }
}

const LOCK: &str = "{\"lockfileVersion\":3,\"packages\":{\"\":{\"name\":\"synthetic\"},\
                    \"node_modules/pkg\":{\"version\":\"1.0.0\"}}}";

/// What a successful synthetic install leaves: the one locked package, with its manifest.
const INSTALLED: [(&str, &[u8]); 2] = [
    ("node_modules/pkg/index.js", b"module"),
    ("node_modules/pkg/package.json", b"{\"version\":\"1.0.0\"}"),
];

fn dependency_files() -> [ScanFile<'static>; 2] {
    [
        ScanFile {
            path: "scripts/package.json",
            content: "{\"name\":\"synthetic\"}",
        },
        ScanFile {
            path: "scripts/package-lock.json",
            content: LOCK,
        },
    ]
}

fn native_stages(root: &std::path::Path) -> io::Result<Vec<PathBuf>> {
    stages(root)
}

#[cfg(unix)]
#[tokio::test]
async fn runtime_cancels_owned_tree_and_keeps_live_or_foreign_stage() -> Result<()> {
    let fixture = Fixture::new()?;
    let files = dependency_files();
    let published = publish_scripts(&fixture.0, &snapshot("skill-1", "example", &files))?;
    let foreign = published.root().join(".gobby-stage-deps-python");
    fs::create_dir(&foreign)?;
    fs::write(foreign.join("partial"), b"python")?;
    let modules = published.scripts_dir().join("node_modules");
    let cache = fixture.0.join("cache/puppeteer");

    // Cancelled, and the watchdog confirmed teardown: the owned stage is cleaned.
    let confirmed = FakeRunner::new(ChildEnd::Cancelled, true);
    let result = ensure_dependencies(&confirmed, &published, false, &node(), &cache).await;
    assert_eq!(result, Err(MaterializeError::Interrupted));
    assert_eq!(confirmed.calls(), 1);
    assert_eq!(native_stages(published.root())?, Vec::<PathBuf>::new());
    assert!(!modules.exists(), "cancelled install attached dependencies");

    // Cancelled without confirmation: the stage stays guarded and nothing is ready.
    let unconfirmed = FakeRunner {
        writes: vec![("node_modules/pkg/index.js", b"partial")],
        ..FakeRunner::new(ChildEnd::Cancelled, false)
    };
    let result = ensure_dependencies(&unconfirmed, &published, false, &node(), &cache).await;
    assert_eq!(result, Err(MaterializeError::Interrupted));
    let guarded = native_stages(published.root())?;
    assert_eq!(guarded.len(), 1);
    assert_eq!(
        owner_state(&guarded[0].join(STAGE_OWNER_FILE)).as_deref(),
        Some("launched")
    );
    assert!(guarded[0].join("node_modules/pkg/index.js").exists());
    assert!(!modules.exists());

    // A later run preserves the guarded stage but is not blocked by it: it installs in a
    // stage of its own.
    let later = FakeRunner {
        writes: INSTALLED.to_vec(),
        ..FakeRunner::new(ChildEnd::Exited { code: 0 }, true)
    };
    let result = ensure_dependencies(&later, &published, false, &node(), &cache).await?;
    assert_eq!(result.warning, None);
    assert!(result.ready);
    assert_eq!(later.calls(), 1);
    assert!(modules.join("pkg/package.json").exists());
    assert_eq!(native_stages(published.root())?, guarded);
    assert!(foreign.join("partial").exists(), "foreign stage touched");

    // Verified dependencies are reused beside the preserved stage without a launch.
    let reuse = FakeRunner::new(ChildEnd::Exited { code: 0 }, true);
    let result = ensure_dependencies(&reuse, &published, false, &node(), &cache).await?;
    assert!(result.ready);
    assert_eq!(reuse.calls(), 0);
    assert_eq!(native_stages(published.root())?, guarded);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn runtime_attaches_dependencies_only_after_confirmed_success() -> Result<()> {
    let fixture = Fixture::new()?;
    let files = dependency_files();
    let published = publish_scripts(&fixture.0, &snapshot("skill-1", "example", &files))?;
    let modules = published.scripts_dir().join("node_modules");
    let cache = fixture.0.join("cache/puppeteer");
    let success = || ChildEnd::Exited { code: 0 };

    let unconfirmed = FakeRunner {
        writes: INSTALLED.to_vec(),
        ..FakeRunner::new(success(), false)
    };
    let result = ensure_dependencies(&unconfirmed, &published, false, &node(), &cache).await?;
    assert!(!result.ready);
    assert!(!modules.exists(), "unconfirmed tree's output attached");
    assert_eq!(native_stages(published.root())?.len(), 1);

    // An unknown result stays guarded even when the stop was confirmed.
    let unknown = FakeRunner {
        writes: INSTALLED.to_vec(),
        ..FakeRunner::new(ChildEnd::Unknown, true)
    };
    let result = ensure_dependencies(&unknown, &published, false, &node(), &cache).await?;
    assert!(!result.ready);
    assert!(!modules.exists(), "unknown tree's output attached");
    let guarded = native_stages(published.root())?;
    assert_eq!(guarded.len(), 2);
    assert!(
        guarded
            .iter()
            .all(|stage| owner_state(&stage.join(STAGE_OWNER_FILE)).as_deref() == Some("launched"))
    );

    let fixture = Fixture::new()?;
    let published = publish_scripts(&fixture.0, &snapshot("skill-1", "example", &files))?;
    let modules = published.scripts_dir().join("node_modules");
    let lockfile = published.scripts_dir().join("package-lock.json");
    // A failed install that wrote no stderr keeps Python's fallback text.
    let failed = FakeRunner::new(ChildEnd::Exited { code: 1 }, true);
    let result = ensure_dependencies(&failed, &published, false, &node(), &cache).await?;
    assert_eq!(
        result.warning.as_deref(),
        Some("Parser dependency install failed: npm ci failed")
    );
    assert!(!modules.exists());
    assert_eq!(native_stages(published.root())?, Vec::<PathBuf>::new());

    // A reported success that leaves a locked package missing is not attached.
    let incomplete = FakeRunner {
        writes: vec![INSTALLED[0]],
        ..FakeRunner::new(success(), true)
    };
    let result = ensure_dependencies(&incomplete, &published, false, &node(), &cache).await?;
    assert_eq!(
        result.warning.as_deref(),
        Some("Parser dependency install failed: npm ci left a locked package missing")
    );
    assert!(!modules.exists());
    assert_eq!(native_stages(published.root())?, Vec::<PathBuf>::new());

    let installer = FakeRunner {
        writes: INSTALLED.to_vec(),
        ..FakeRunner::new(success(), true)
    };
    let result = ensure_dependencies(&installer, &published, false, &node(), &cache).await?;
    assert_eq!(result.warning, None);
    assert!(result.ready);
    assert!(modules.join("pkg/index.js").exists());
    assert!(dependencies_ready(&modules, &lockfile));
    assert_eq!(native_stages(published.root())?, Vec::<PathBuf>::new());

    let reuse = FakeRunner::new(success(), true);
    assert!(
        ensure_dependencies(&reuse, &published, false, &node(), &cache)
            .await?
            .ready
    );
    assert_eq!(reuse.calls(), 0, "ready dependencies reinstalled");

    let external = ensure_dependencies(&reuse, &published, true, &node(), &cache).await?;
    assert_eq!(
        external.warning.as_deref(),
        Some("External-source skills cannot install executable dependencies")
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn runtime_browser_fetch_requires_artifact_and_confirmed_teardown() -> Result<()> {
    let fixture = Fixture::new()?;
    let published = browser_published(&fixture.0)?;
    let cache = fixture.0.join("cache/puppeteer");
    let record = cache.join(BROWSER_FETCH_OWNER_FILE);
    let success = || ChildEnd::Exited { code: 0 };

    let empty = FakeRunner {
        record: Some(record.clone()),
        ..FakeRunner::new(success(), true)
    };
    let result = ensure_browser(&empty, &fixture.0, &published, true, false).await?;
    assert_eq!(
        result.warning.as_deref(),
        Some("Puppeteer reported success without a compatible browser artifact")
    );
    assert!(!cache.join(BROWSER_READY_FILE).exists());
    assert!(!record.exists());
    assert!(!generation_use_record(published.generation())?.exists());

    let unconfirmed = FakeRunner {
        record: Some(record.clone()),
        ..FakeRunner::new(success(), false)
    };
    let result = ensure_browser(&unconfirmed, &fixture.0, &published, true, false).await?;
    assert!(!result.ready);
    assert_eq!(owner_state(&record).as_deref(), Some("launched"));
    let guard = generation_use_record(published.generation())?;
    assert_eq!(owner_state(&guard).as_deref(), Some("launched"));
    let blocked = FakeRunner::new(success(), true);
    let result = ensure_browser(&blocked, &fixture.0, &published, true, false).await?;
    assert_eq!(
        result.warning.as_deref(),
        Some("A prior browser fetch process is still active")
    );
    assert_eq!(blocked.calls(), 0);
    assert_eq!(owner_state(&guard).as_deref(), Some("launched"));
    // The operator's disposition of the unsettled fetch.
    fs::remove_file(&record)?;
    fs::remove_file(&guard)?;

    // An unknown result keeps the record even when the stop was confirmed.
    let unknown = FakeRunner {
        record: Some(record.clone()),
        ..FakeRunner::new(ChildEnd::Unknown, true)
    };
    let result = ensure_browser(&unknown, &fixture.0, &published, true, false).await?;
    assert!(!result.ready);
    assert_eq!(owner_state(&record).as_deref(), Some("launched"));
    assert_eq!(owner_state(&guard).as_deref(), Some("launched"));
    fs::remove_file(&record)?;
    fs::remove_file(&guard)?;

    let artifact = cache.join("chrome/synthetic-100.0.1/bin/browser");
    fs::create_dir_all(artifact.parent().map(PathBuf::from).unwrap_or_default())?;
    fs::write(&artifact, b"binary")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&artifact, fs::Permissions::from_mode(0o755))?;
    }
    let fetcher = FakeRunner {
        record: Some(record.clone()),
        ..FakeRunner::new(success(), true)
    };
    let result = ensure_browser(&fetcher, &fixture.0, &published, true, false).await?;
    assert_eq!(result.warning, None);
    assert!(result.ready);
    assert!(cache.join(BROWSER_READY_FILE).exists());

    let reuse = FakeRunner::new(success(), true);
    assert!(
        ensure_browser(&reuse, &fixture.0, &published, true, false)
            .await?
            .ready
    );
    assert_eq!(reuse.calls(), 0, "ready browser fetched again");

    // A verified ready browser is reused even while a prior fetch's record is unfinished;
    // without readiness that record still gates a conflicting fetch.
    write_owner_state(&record, StageState::LaunchPending)?;
    let beside = FakeRunner::new(success(), true);
    assert!(
        ensure_browser(&beside, &fixture.0, &published, true, false)
            .await?
            .ready
    );
    assert_eq!(beside.calls(), 0);
    fs::remove_file(cache.join(BROWSER_READY_FILE))?;
    let gated = FakeRunner::new(success(), true);
    let result = ensure_browser(&gated, &fixture.0, &published, true, false).await?;
    assert_eq!(
        result.warning.as_deref(),
        Some("A prior browser fetch process is still active")
    );
    assert_eq!(gated.calls(), 0);
    assert_eq!(owner_state(&record).as_deref(), Some("launch_pending"));
    Ok(())
}

/// A confirmed failed exit whose stderr head is `kept`, out of `total` bytes written.
fn failed_with(kept: &[u8], total: usize) -> ChildRun {
    ChildRun {
        end: ChildEnd::Exited { code: 1 },
        teardown_confirmed: true,
        stderr: StderrHead {
            kept: kept.to_vec(),
            total: u64::try_from(total).unwrap_or(u64::MAX),
        },
    }
}

/// Python's failure warnings carry the child's trimmed stderr. Rust carries the bounded head
/// and marks a cut, so a truncated message is never taken for the whole.
#[cfg(unix)]
#[tokio::test]
async fn runtime_failure_warnings_carry_bounded_child_stderr() -> Result<()> {
    let fixture = Fixture::new()?;
    let files = dependency_files();
    let published = publish_scripts(&fixture.0, &snapshot("skill-1", "example", &files))?;
    let cache = fixture.0.join("cache/puppeteer");
    let failing = |run: ChildRun| FakeRunner {
        run,
        ..FakeRunner::new(ChildEnd::NotLaunched, true)
    };

    let stderr = b"\n  npm ERR! synthetic install failure\n";
    let install = failing(failed_with(stderr, stderr.len()));
    let result = ensure_dependencies(&install, &published, false, &node(), &cache).await?;
    assert_eq!(
        result.warning.as_deref(),
        Some("Parser dependency install failed: npm ERR! synthetic install failure")
    );
    assert!(!published.scripts_dir().join("node_modules").exists());
    assert_eq!(native_stages(published.root())?, Vec::<PathBuf>::new());

    // A cut head shows only its complete lines: the credential cut before its `@` never shows.
    let cut = failing(failed_with(
        b"npm ERR! head\nnpm ERR! https://user:synthetic-pa",
        100,
    ));
    let result = ensure_dependencies(&cut, &published, false, &node(), &cache).await?;
    assert_eq!(
        result.warning.as_deref(),
        Some("Parser dependency install failed: npm ERR! head [stderr cut: first 48 of 100 bytes]")
    );

    let fixture = Fixture::new()?;
    let published = browser_published(&fixture.0)?;
    let record = fixture
        .0
        .join("cache/puppeteer")
        .join(BROWSER_FETCH_OWNER_FILE);
    let fetching = |run: ChildRun| FakeRunner {
        record: Some(record.clone()),
        ..failing(run)
    };
    let stderr = b"synthetic browser fetch failure\n";
    let fetch = fetching(failed_with(stderr, stderr.len()));
    let result = ensure_browser(&fetch, &fixture.0, &published, true, false).await?;
    assert_eq!(
        result.warning.as_deref(),
        Some("synthetic browser fetch failure")
    );
    assert!(!record.exists());

    let cut = fetching(failed_with(
        b"synthetic head\nsynthetic tail",
        64 * 1024 + 1,
    ));
    let result = ensure_browser(&cut, &fixture.0, &published, true, false).await?;
    assert_eq!(
        result.warning.as_deref(),
        Some("synthetic head [stderr cut: first 29 of 65537 bytes]")
    );

    // Stderr that trims to nothing keeps Python's fallback text.
    let blank = fetching(failed_with(b" \n\t", 3));
    let result = ensure_browser(&blank, &fixture.0, &published, true, false).await?;
    assert_eq!(
        result.warning.as_deref(),
        Some("Puppeteer browser fetch failed")
    );
    Ok(())
}

/// Child stderr is redacted before it is trimmed, unlike Python's raw text, and the trim strips
/// Python's whitespace set. A cut head that trims to nothing keeps the fallback and the marker.
#[cfg(unix)]
#[tokio::test]
async fn runtime_failure_warnings_redact_secrets_and_mark_a_blank_cut() -> Result<()> {
    let fixture = Fixture::new()?;
    let files = dependency_files();
    let published = publish_scripts(&fixture.0, &snapshot("skill-1", "example", &files))?;
    let cache = fixture.0.join("cache/puppeteer");
    let stderr =
        b"\x1c npm ERR! fetch https://user:synthetic-pass@registry.example.invalid/pkg\n\x1f";
    let install = FakeRunner {
        run: failed_with(stderr, stderr.len()),
        ..FakeRunner::new(ChildEnd::NotLaunched, true)
    };
    let result = ensure_dependencies(&install, &published, false, &node(), &cache).await?;
    assert_eq!(
        result.warning.as_deref(),
        Some(
            "Parser dependency install failed: npm ERR! fetch \
             https://user:<redacted>@registry.example.invalid/pkg"
        )
    );

    let fixture = Fixture::new()?;
    let published = browser_published(&fixture.0)?;
    let blank = FakeRunner {
        run: failed_with(b" \n\t", 70_000),
        record: Some(
            fixture
                .0
                .join("cache/puppeteer")
                .join(BROWSER_FETCH_OWNER_FILE),
        ),
        ..FakeRunner::new(ChildEnd::NotLaunched, true)
    };
    let result = ensure_browser(&blank, &fixture.0, &published, true, false).await?;
    assert_eq!(
        result.warning.as_deref(),
        Some("Puppeteer browser fetch failed [stderr cut: first 3 of 70000 bytes]")
    );
    Ok(())
}

/// Off Unix both publication entry points are refused before any effect, until S16.
#[cfg(not(any(unix, windows)))]
#[test]
fn publication_is_refused_without_effects_off_unix() -> Result<()> {
    let fixture = Fixture::new()?;
    let files = [ScanFile {
        path: "scripts/report.py",
        content: "print('x')\n",
    }];
    let literal = publish_literal_generation(
        &fixture.0.join("generation"),
        "# Example skill",
        &files,
        |_| panic!("checkpoint reached off Unix"),
    );
    assert_eq!(literal, Err(MaterializeError::Unavailable));
    let published = publish_scripts(&fixture.0, &snapshot("skill-1", "example", &files));
    assert_eq!(published, Err(MaterializeError::Unavailable));
    assert_eq!(fs::read_dir(&fixture.0)?.count(), 0);
    Ok(())
}

#[tokio::test]
async fn node_state_compares_probe_with_floor() {
    let runner = FakeRunner::new(ChildEnd::Unknown, false);
    let cwd = std::env::temp_dir();
    let state = node_state(&runner, &cwd, Some(">=18.0.0")).await;
    assert_eq!(state.version.as_deref(), Some("20.1.0"));
    assert_eq!(state.satisfies_floor, Some(true));
    let state = node_state(&runner, &cwd, Some(">=22.0.0")).await;
    assert_eq!(state.satisfies_floor, Some(false));
    assert_eq!(
        state.warning.as_deref(),
        Some("Node 20.1.0 does not satisfy >=22.0.0")
    );
}

#[cfg(unix)]
#[test]
fn published_scripts_refuse_linked_root_without_touching_target() -> Result<()> {
    let fixture = Fixture::new()?;
    let files = [ScanFile {
        path: "scripts/report.py",
        content: "print('one')\n",
    }];
    let snapshot = snapshot("skill-1", "example", &files);
    let published = publish_scripts(&fixture.0, &snapshot)?;
    // The external target carries a valid owner record and a finished generation.
    let outside = fixture.0.join("outside-root");
    fs::rename(published.root(), &outside)?;
    std::os::unix::fs::symlink(&outside, published.root())?;
    let before = tree(&outside)?;

    let changed = [ScanFile {
        path: "scripts/report.py",
        content: "print('two')\n",
    }];
    let rebuilt = snapshot_with(&snapshot, &changed);
    for attempt in [&snapshot, &rebuilt] {
        let result = publish_scripts(&fixture.0, attempt);
        assert!(
            matches!(result, Err(MaterializeError::UnsafePath(_))),
            "linked root accepted: {result:?}"
        );
    }
    assert_eq!(tree(&outside)?, before, "external target changed");
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn runtime_refuses_root_swapped_to_link_before_preparation() -> Result<()> {
    let fixture = Fixture::new()?;
    let files = dependency_files();
    let published = publish_scripts(&fixture.0, &snapshot("skill-1", "example", &files))?;
    let outside = fixture.0.join("outside-root");
    fs::rename(published.root(), &outside)?;
    std::os::unix::fs::symlink(&outside, published.root())?;
    let before = tree(&outside)?;

    let runner = FakeRunner {
        writes: INSTALLED.to_vec(),
        ..FakeRunner::new(ChildEnd::Exited { code: 0 }, true)
    };
    let cache = fixture.0.join("cache/puppeteer");
    let result = ensure_dependencies(&runner, &published, false, &node(), &cache).await;
    assert!(
        matches!(result, Err(MaterializeError::UnsafePath(_))),
        "linked root prepared: {result:?}"
    );
    assert_eq!(
        runner.calls(),
        0,
        "installer launched through a linked root"
    );
    assert_eq!(tree(&outside)?, before, "external target changed");
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn browser_refuses_a_generation_from_another_home() -> Result<()> {
    let fixture = Fixture::new()?;
    let elsewhere = Fixture::new()?;
    let other = browser_published(&elsewhere.0)?;
    let before = tree(other.root())?;
    let runner = FakeRunner::new(ChildEnd::Exited { code: 0 }, true);
    let result = ensure_browser(&runner, &fixture.0, &other, true, false).await;
    assert!(
        matches!(result, Err(MaterializeError::UnsafePath(_))),
        "foreign home accepted: {result:?}"
    );
    assert_eq!(runner.calls(), 0);
    assert_eq!(tree(other.root())?, before, "outside generation changed");
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn browser_holds_the_root_lock_against_dependency_repair() -> Result<()> {
    let fixture = Fixture::new()?;
    let published = browser_published(&fixture.0)?;
    let root_lock = published.root().with_file_name(".skill-b.gobby-root.lock");
    let runner = FakeRunner {
        record: Some(
            fixture
                .0
                .join("cache/puppeteer")
                .join(BROWSER_FETCH_OWNER_FILE),
        ),
        contended: Some(root_lock.clone()),
        ..FakeRunner::new(ChildEnd::Exited { code: 0 }, true)
    };
    let browse = || ensure_browser(&runner, &fixture.0, &published, true, false);

    // A repair holding the root lock keeps the browser step from inspecting or launching.
    let repair = lock_root(published.root())?;
    let waited = tokio::time::timeout(Duration::from_millis(300), browse()).await;
    assert!(waited.is_err(), "browser step ran under a held root lock");
    assert_eq!(runner.calls(), 0);
    drop(repair);

    // Once free, the step holds the root lock through its launch and releases it after.
    tokio::time::timeout(Duration::from_secs(10), browse()).await??;
    assert_eq!(runner.calls(), 1);
    assert_eq!(
        runner.contention(),
        vec![true],
        "root lock free during launch"
    );
    let probe = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&root_lock)?;
    assert!(
        try_exclusive_lock(&probe)?,
        "root lock held after the step settled"
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn unsettled_browser_use_keeps_its_generation_from_repair_and_replace() -> Result<()> {
    let fixture = Fixture::new()?;
    let published = browser_published(&fixture.0)?;
    let record = fixture
        .0
        .join("cache/puppeteer")
        .join(BROWSER_FETCH_OWNER_FILE);
    let guard = generation_use_record(published.generation())?;
    let cache = fixture.0.join("cache/puppeteer");
    let repair = || FakeRunner {
        writes: INSTALLED.to_vec(),
        ..FakeRunner::new(ChildEnd::Exited { code: 0 }, true)
    };

    // A dropped future and an unknown settlement each leave the guard, and the generation's
    // packages are neither repaired nor replaced.
    for unsettled in ["dropped", "unknown"] {
        let browser = FakeRunner {
            record: Some(record.clone()),
            hang: unsettled == "dropped",
            ..FakeRunner::new(ChildEnd::Unknown, true)
        };
        let fetch = ensure_browser(&browser, &fixture.0, &published, true, false);
        let settled = tokio::time::timeout(Duration::from_millis(300), fetch).await;
        assert_eq!(settled.is_err(), unsettled == "dropped");
        assert_eq!(browser.calls(), 1);
        assert_eq!(
            owner_state(&guard).as_deref(),
            Some("launched"),
            "{unsettled}"
        );
        let before = tree(published.generation())?;
        let runner = repair();
        let result = ensure_dependencies(&runner, &published, false, &node(), &cache).await?;
        assert!(!result.ready);
        assert_eq!(
            result.warning.as_deref(),
            Some("A browser fetch using these dependencies is still active")
        );
        assert_eq!(runner.calls(), 0, "{unsettled} repair launched");
        let tampered = published.scripts_dir().join("package.json");
        let original = fs::read(&tampered)?;
        fs::write(&tampered, b"{}")?;
        let replaced = publish_scripts(
            &fixture.0,
            &snapshot("skill-b", "browser", &dependency_files()),
        );
        assert_eq!(
            replaced,
            Err(MaterializeError::InUse(
                published.generation().to_path_buf()
            ))
        );
        fs::write(&tampered, &original)?;
        assert_eq!(
            tree(published.generation())?,
            before,
            "{unsettled} generation changed"
        );
        // The operator's disposition of the unsettled fetch.
        fs::remove_file(&record)?;
        fs::remove_file(&guard)?;
    }

    // Another generation of the same root stays usable beside an unresolved guard.
    write_owner_state(&guard, StageState::LaunchPending)?;
    let [manifest, lockfile] = dependency_files();
    let changed = [
        manifest,
        lockfile,
        ScanFile {
            path: "scripts/extra.js",
            content: "console.log('y')\n",
        },
    ];
    let other = publish_scripts(&fixture.0, &snapshot("skill-b", "browser", &changed))?;
    assert_ne!(other.generation(), published.generation());
    let runner = repair();
    ensure_dependencies(&runner, &other, false, &node(), &cache).await?;
    assert_eq!(runner.calls(), 1, "unrelated generation blocked");
    fs::remove_file(&guard)?;

    // Settled control: a confirmed teardown clears the guard and repair proceeds.
    let browser = FakeRunner {
        record: Some(record.clone()),
        ..FakeRunner::new(ChildEnd::Exited { code: 1 }, true)
    };
    ensure_browser(&browser, &fixture.0, &published, true, false).await?;
    assert!(!guard.exists());
    let runner = repair();
    ensure_dependencies(&runner, &published, false, &node(), &cache).await?;
    assert_eq!(runner.calls(), 1, "settled repair blocked");
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn linked_cache_levels_are_refused_and_nothing_is_created_through_them() -> Result<()> {
    let files = [ScanFile {
        path: "scripts/report.py",
        content: "print('one')\n",
    }];
    for linked in ["cache", "cache/skill-scripts"] {
        let fixture = Fixture::new()?;
        let outside = fixture.0.join("outside");
        fs::create_dir(&outside)?;
        let link = fixture.0.join(linked);
        fs::create_dir_all(link.parent().unwrap_or(&fixture.0))?;
        std::os::unix::fs::symlink(&outside, &link)?;
        let result = publish_scripts(&fixture.0, &snapshot("skill-1", "example", &files));
        assert!(
            matches!(result, Err(MaterializeError::UnsafePath(_))),
            "linked {linked} accepted: {result:?}"
        );
        assert_eq!(
            fs::read_dir(&outside)?.count(),
            0,
            "created through {linked}"
        );
    }

    // A linked browser cache under a real cache: nothing is created through it.
    let fixture = Fixture::new()?;
    let published = browser_published(&fixture.0)?;
    let outside = fixture.0.join("outside");
    fs::create_dir(&outside)?;
    std::os::unix::fs::symlink(&outside, fixture.0.join("cache/puppeteer"))?;
    let runner = FakeRunner::new(ChildEnd::Exited { code: 0 }, true);
    let result = ensure_browser(&runner, &fixture.0, &published, true, false).await;
    assert!(
        matches!(result, Err(MaterializeError::UnsafePath(_))),
        "linked browser cache accepted: {result:?}"
    );
    assert_eq!(runner.calls(), 0);
    assert_eq!(
        fs::read_dir(&outside)?.count(),
        0,
        "created through puppeteer"
    );

    // A whole cache moved behind a link: the generation's chain is refused before any read.
    let fixture = Fixture::new()?;
    let published = browser_published(&fixture.0)?;
    let outside = fixture.0.join("outside");
    fs::rename(fixture.0.join("cache"), &outside)?;
    std::os::unix::fs::symlink(&outside, fixture.0.join("cache"))?;
    let before = tree(&outside)?;
    let runner = FakeRunner::new(ChildEnd::Exited { code: 0 }, true);
    let result = ensure_browser(&runner, &fixture.0, &published, true, false).await;
    assert!(
        matches!(result, Err(MaterializeError::UnsafePath(_))),
        "linked cache accepted: {result:?}"
    );
    assert_eq!(runner.calls(), 0);
    assert_eq!(tree(&outside)?, before, "changed through cache");
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn runtime_admits_only_contained_puppeteer_files() -> Result<()> {
    let refused = |result: Result<_, MaterializeError>, warning: &str| {
        let preparation: gobby_skills::runtime::Preparation = result.expect("refusal is a miss");
        assert!(!preparation.ready);
        assert_eq!(preparation.warning.as_deref(), Some(warning));
    };
    let unavailable = "Local Puppeteer executable is unavailable; browser fetch skipped";
    let uninspectable = "Cannot inspect local Puppeteer runtime";
    for case in [
        "regular-bin",
        "escaping-bin",
        "foreign-bin",
        "linked-package",
    ] {
        let fixture = Fixture::new()?;
        let published = browser_published(&fixture.0)?;
        let modules = published.scripts_dir().join("node_modules");
        let outside = fixture.0.join("outside.js");
        fs::write(&outside, "{\"version\":\"9.9.9\"}")?;
        let bin = modules.join(".bin/puppeteer");
        match case {
            "regular-bin" => {
                fs::remove_file(&bin)?;
                fs::write(&bin, b"synthetic")?;
            }
            "escaping-bin" => {
                fs::remove_file(&bin)?;
                std::os::unix::fs::symlink(&outside, &bin)?;
            }
            "foreign-bin" => {
                fs::remove_file(&bin)?;
                std::os::unix::fs::symlink("../puppeteer-core/lib/puppeteer/revisions.js", &bin)?;
            }
            _ => {
                let package = modules.join("puppeteer/package.json");
                fs::remove_file(&package)?;
                std::os::unix::fs::symlink(&outside, &package)?;
            }
        }
        let runner = FakeRunner::new(ChildEnd::Exited { code: 0 }, true);
        let result = ensure_browser(&runner, &fixture.0, &published, true, false).await;
        let warning = if case == "linked-package" {
            uninspectable
        } else {
            unavailable
        };
        refused(result, warning);
        assert_eq!(runner.calls(), 0, "{case} launched");
        assert_eq!(fs::read(&outside)?, b"{\"version\":\"9.9.9\"}");
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn linked_lock_files_and_package_inputs_are_refused() -> Result<()> {
    let files = dependency_files();
    let fixture = Fixture::new()?;
    let published = publish_scripts(&fixture.0, &snapshot("skill-1", "example", &files))?;
    let outside = fixture.0.join("outside-lock");
    fs::write(&outside, b"foreign")?;
    let root_lock = published.root().with_file_name(".skill-1.gobby-root.lock");
    // The first publication took only the namespace lock, so no root lock exists yet.
    assert!(!root_lock.exists());
    std::os::unix::fs::symlink(&outside, &root_lock)?;

    let result = publish_scripts(&fixture.0, &snapshot("skill-1", "example", &files));
    assert!(
        matches!(result, Err(MaterializeError::Io(_))),
        "sync: {result:?}"
    );
    let runner = FakeRunner::new(ChildEnd::Exited { code: 0 }, true);
    let cache = fixture.0.join("cache/puppeteer");
    let result = ensure_dependencies(&runner, &published, false, &node(), &cache).await;
    assert!(
        matches!(result, Err(MaterializeError::Io(_))),
        "async: {result:?}"
    );
    assert_eq!(runner.calls(), 0);
    assert_eq!(fs::read(&outside)?, b"foreign");

    // The namespace and browser cache locks refuse a link the same way.
    let fresh = Fixture::new()?;
    fs::create_dir_all(fresh.0.join("cache/skill-scripts"))?;
    std::os::unix::fs::symlink(
        &outside,
        fresh.0.join("cache/skill-scripts/.namespace.lock"),
    )?;
    let result = publish_scripts(&fresh.0, &snapshot("skill-1", "example", &files));
    assert!(
        matches!(result, Err(MaterializeError::Io(_))),
        "namespace: {result:?}"
    );
    let browser = Fixture::new()?;
    let browsing = browser_published(&browser.0)?;
    fs::create_dir(browser.0.join("cache/puppeteer"))?;
    std::os::unix::fs::symlink(
        &outside,
        browser.0.join("cache/puppeteer/..gobby-browser-cache.lock"),
    )?;
    let result = ensure_browser(&runner, &browser.0, &browsing, true, false).await;
    assert!(
        matches!(result, Err(MaterializeError::Io(_))),
        "browser: {result:?}"
    );
    assert_eq!(runner.calls(), 0);
    assert_eq!(fs::read(&outside)?, b"foreign");

    // A regular lock file left by another writer is reused as the same lock.
    fs::remove_file(&root_lock)?;
    fs::write(&root_lock, b"")?;
    assert_eq!(
        publish_scripts(&fixture.0, &snapshot("skill-1", "example", &files))?,
        published
    );

    // A linked package manifest is refused under the lock before any copy or launch.
    let manifest = published.scripts_dir().join("package.json");
    let real = fixture.0.join("outside-package.json");
    fs::rename(&manifest, &real)?;
    std::os::unix::fs::symlink(&real, &manifest)?;
    let before = fs::read(&real)?;
    let result = ensure_dependencies(&runner, &published, false, &node(), &cache).await;
    assert!(
        matches!(result, Err(MaterializeError::UnsafePath(_))),
        "linked manifest: {result:?}"
    );
    assert_eq!(runner.calls(), 0);
    assert!(native_stages(published.root())?.is_empty());
    assert_eq!(fs::read(&real)?, before);
    Ok(())
}

/// The package manager's relative `.bin` link into the installed Puppeteer package.
#[cfg(unix)]
const PUPPETEER_BIN: &str = "../puppeteer/lib/cjs/puppeteer/node/cli.js";

/// A published generation with locked package inputs and a local Puppeteer install that
/// expects chrome 100.0.1; its `node_modules` carries no readiness marker, so a dependency
/// step would repair it.
#[cfg(unix)]
fn browser_published(home: &std::path::Path) -> Result<PublishedScripts> {
    let files = dependency_files();
    let published = publish_scripts(home, &snapshot("skill-b", "browser", &files))?;
    let modules = published.scripts_dir().join("node_modules");
    fs::create_dir_all(modules.join("puppeteer/lib/cjs/puppeteer/node"))?;
    fs::create_dir_all(modules.join("puppeteer-core/lib/puppeteer"))?;
    fs::create_dir_all(modules.join(".bin"))?;
    fs::write(
        modules.join("puppeteer/package.json"),
        "{\"version\":\"1.2.3\"}",
    )?;
    fs::write(
        modules.join("puppeteer-core/lib/puppeteer/revisions.js"),
        "export const PUPPETEER_REVISIONS = { chrome: '100.0.1' };",
    )?;
    fs::write(
        modules.join("puppeteer/lib/cjs/puppeteer/node/cli.js"),
        b"synthetic",
    )?;
    std::os::unix::fs::symlink(PUPPETEER_BIN, modules.join(".bin/puppeteer"))?;
    Ok(published)
}

/// Every entry below `root` with its kind and bytes, links unfollowed, in a stable order.
#[cfg(unix)]
fn tree(root: &std::path::Path) -> io::Result<Vec<(PathBuf, Option<Vec<u8>>)>> {
    let mut entries = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir)? {
            let path = entry?.path();
            let kind = fs::symlink_metadata(&path)?.file_type();
            let relative = path.strip_prefix(root).unwrap_or(&path).to_path_buf();
            if kind.is_dir() {
                pending.push(path);
                entries.push((relative, None));
            } else if kind.is_symlink() {
                entries.push((
                    relative,
                    Some(fs::read_link(&path)?.into_os_string().into_encoded_bytes()),
                ));
            } else {
                entries.push((relative, Some(fs::read(&path)?)));
            }
        }
    }
    entries.sort();
    Ok(entries)
}
