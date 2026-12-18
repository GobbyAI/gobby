//! Script runtime preparation for a published generation: Node probing, locked `npm ci`
//! dependency attachment, browser fetches, and the shared child owner that runs them.

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::{Pin, pin};
use std::time::{Duration, Instant};

use tokio::io::{AsyncRead, ReadBuf};

use gobby_core::child::{
    self, CancelSignal, Capture, ChildSpec, EnvPolicy, LeaderExit, LookupMode, OwnedChild,
    OwnerLoss, ProviderEnvironment, RunOutcome, RunSpec, StdioSpec, StopLadder, Watchdog,
    resolve_executable,
};
use gobby_core::degradation::redact_terminal_output;
use uuid::Uuid;

use crate::materialize::{MaterializeError, PublishedScripts, SCRIPTS_DIR};
use crate::script_cache::{
    self as cache, CacheLock, StageState, attach_dependencies, blocking, create_private_dir,
    exists, record_launch, remove_entry,
};

/// How one child run ended, as the shared child owner reported it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChildEnd {
    /// A failed exit's warning carries the head of the child's stderr, as Python's does.
    Exited {
        code: i32,
    },
    Cancelled,
    TimedOut,
    /// The launch or its result is unknown, so a child may exist.
    Unknown,
    /// Nothing was launched; reported with `teardown_confirmed`.
    NotLaunched,
}

/// One owned run: its end, whether the shared watchdog confirmed the whole tree is gone, and
/// the head of its stderr.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildRun {
    pub end: ChildEnd,
    pub teardown_confirmed: bool,
    pub stderr: StderrHead,
}

/// The head of a child's stderr: at most the bound is kept and every byte is counted, so a
/// cut stays visible. The bound keeps a child's unbounded output out of daemon memory and out
/// of one MCP reply.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StderrHead {
    pub kept: Vec<u8>,
    pub total: u64,
}

/// The buffer one read fills; the head's bound is the caller's `limit`.
const READ_CHUNK: usize = 8 * 1024;

/// Reads `reader` to its end, keeping the first `limit` bytes and counting the rest. A read
/// error discards the head: its last line may be incomplete and nothing would mark it.
pub async fn read_head(mut reader: impl AsyncRead + Unpin, limit: usize) -> StderrHead {
    let mut head = StderrHead::default();
    let mut chunk = vec![0; READ_CHUNK];
    loop {
        let mut buf = ReadBuf::new(&mut chunk);
        let read = std::future::poll_fn(|cx| Pin::new(&mut reader).poll_read(cx, &mut buf)).await;
        match read {
            Ok(()) if buf.filled().is_empty() => break,
            Ok(()) => {
                let filled = buf.filled();
                let room = limit.saturating_sub(head.kept.len());
                head.kept
                    .extend_from_slice(&filled[..filled.len().min(room)]);
                head.total = head
                    .total
                    .saturating_add(u64::try_from(filled.len()).unwrap_or(u64::MAX));
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return StderrHead::default(),
        }
    }
    head
}

/// Runs `work` while `reading` drains the child's stderr, so a full pipe never stalls the
/// child, then gives the drain at most `grace` to reach its end: a process outside the reaped
/// tree may still hold the pipe. A drain that does not end in time yields no stderr. Both
/// futures are owned here, so dropping the caller drops the drain with it.
async fn with_drain<T>(
    reading: impl Future<Output = StderrHead>,
    work: impl Future<Output = T>,
    grace: Duration,
) -> (T, StderrHead) {
    let mut reading = pin!(reading);
    let mut work = pin!(work);
    let mut drained = None;
    let done = loop {
        tokio::select! {
            done = &mut work => break done,
            head = &mut reading, if drained.is_none() => drained = Some(head),
        }
    };
    let head = match drained {
        Some(head) => head,
        None => tokio::time::timeout(grace, reading)
            .await
            .unwrap_or_default(),
    };
    (done, head)
}

/// Python's failure text: the child's stderr, redacted and trimmed, or `fallback` when nothing
/// is left. A cut head shows only its complete lines, since redaction cannot recognize a
/// secret whose end was cut off, and ends with a marker naming how much was kept.
fn child_output(stderr: &StderrHead, fallback: &str) -> String {
    let kept = u64::try_from(stderr.kept.len()).unwrap_or(u64::MAX);
    let cut = stderr.total > kept;
    let shown = if cut {
        stderr
            .kept
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map_or(&[][..], |end| &stderr.kept[..=end])
    } else {
        &stderr.kept[..]
    };
    let redacted = redact_terminal_output(&String::from_utf8_lossy(shown));
    let text = match redacted.trim_matches(is_python_space) {
        "" => fallback,
        text => text,
    };
    if cut {
        format!(
            "{text} [stderr cut: first {kept} of {} bytes]",
            stderr.total
        )
    } else {
        text.to_owned()
    }
}

/// Python `str.isspace`, which `str.strip()` strips: Unicode `White_Space` plus the separators
/// U+001C to U+001F.
fn is_python_space(character: char) -> bool {
    character.is_whitespace() || matches!(character, '\u{1c}'..='\u{1f}')
}

/// One command for the shared child owner. `overlay` is added to its environment.
pub struct ChildCommand<'a> {
    pub program: &'a Path,
    pub args: &'a [&'a str],
    pub cwd: &'a Path,
    pub overlay: &'a [(&'a str, &'a Path)],
}

impl ChildCommand<'_> {
    fn display(&self) -> String {
        std::iter::once(self.program.display().to_string())
            .chain(self.args.iter().map(|arg| (*arg).to_owned()))
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// The shared child owner as Skills consumes it. Skills launches, stops and reaps nothing itself.
pub trait ChildRunner {
    /// The executable `program` resolves to on the children's PATH.
    fn which(&self, program: &str) -> Option<PathBuf>;
    /// A short run that writes nothing: its exit code and stdout, or `None` when it did not
    /// exit within `limit`.
    fn probe(
        &self,
        command: ChildCommand<'_>,
        limit: Duration,
    ) -> impl Future<Output = Option<(i32, String)>> + Send;
    /// A run that may write into Skills-owned state. `spawned` receives the child's pid as
    /// soon as it exists.
    fn run_owned(
        &self,
        command: ChildCommand<'_>,
        spawned: &(dyn Fn(u32) + Sync),
    ) -> impl Future<Output = ChildRun> + Send;
}

/// The Node runtime found for a skill.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeState {
    pub version: Option<String>,
    pub satisfies_floor: Option<bool>,
    pub warning: Option<String>,
}

/// An optional runtime preparation and the warning that explains a miss.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preparation {
    pub ready: bool,
    pub warning: Option<String>,
}

impl Preparation {
    fn ready() -> Self {
        Self {
            ready: true,
            warning: None,
        }
    }

    fn missed(warning: impl Into<String>) -> Self {
        Self {
            ready: false,
            warning: Some(warning.into()),
        }
    }
}

/// Python's `_node_state`.
pub async fn node_state(runner: &impl ChildRunner, cwd: &Path, floor: Option<&str>) -> NodeState {
    let missing = |warning: &str| NodeState {
        version: None,
        satisfies_floor: None,
        warning: Some(warning.to_owned()),
    };
    let Some(node) = runner.which("node") else {
        return missing("Node executable is unavailable");
    };
    let command = ChildCommand {
        program: &node,
        args: &["--version"],
        cwd,
        overlay: &[],
    };
    let version = match runner.probe(command, NODE_PROBE_LIMIT).await {
        Some((0, stdout)) => {
            let trimmed = stdout.trim();
            let bare = trimmed.strip_prefix('v').unwrap_or(trimmed);
            parse_version(bare).map(|_| bare.to_owned())
        }
        _ => None,
    };
    let Some(version) = version else {
        return missing("Node version could not be determined");
    };
    let Some(floor) = floor else {
        return NodeState {
            version: Some(version),
            satisfies_floor: None,
            warning: None,
        };
    };
    let satisfies = parse_version(&version)
        .zip(parse_version(floor.strip_prefix(">=").unwrap_or(floor)))
        .is_some_and(|(found, wanted)| found >= wanted);
    NodeState {
        warning: (!satisfies).then(|| format!("Node {version} does not satisfy {floor}")),
        version: Some(version),
        satisfies_floor: Some(satisfies),
    }
}

/// Python probes `node --version` with `timeout=5`.
const NODE_PROBE_LIMIT: Duration = Duration::from_secs(5);
const GENERATION_IN_USE: &str = "A browser fetch using these dependencies is still active";
const PACKAGE_MANIFEST: &str = "package.json";
const PACKAGE_LOCK: &str = "package-lock.json";
const NPM_CI_ARGS: &[&str] = &["ci", "--ignore-scripts", "--no-audit", "--no-fund"];

fn parse_version(value: &str) -> Option<(u64, u64, u64)> {
    let mut parts = value.split('.');
    let mut next = || {
        let part = parts
            .next()
            .filter(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))?;
        part.parse::<u64>().ok()
    };
    let version = (next()?, next()?, next()?);
    parts.next().is_none().then_some(version)
}

/// The published scripts directory, accepted only when its generation sits directly in its
/// root, so every effect path derives from the root the boundary checks walk. A value whose
/// generation or scripts directory points elsewhere is refused before anything is read.
fn bound_scripts(published: &PublishedScripts) -> Result<&Path, MaterializeError> {
    let scripts = published.scripts_dir.as_path();
    if published.generation.parent() == Some(published.root.as_path())
        && scripts == published.generation.join(SCRIPTS_DIR)
    {
        Ok(scripts)
    } else {
        Err(MaterializeError::UnsafePath(scripts.display().to_string()))
    }
}

/// Python's `_ensure_dependencies`: install the generation's locked dependencies in an owned
/// stage and attach them only after the child tree's teardown is confirmed.
pub async fn ensure_dependencies(
    runner: &impl ChildRunner,
    published: &PublishedScripts,
    external: bool,
    node: &NodeState,
    browser_cache: &Path,
) -> Result<Preparation, MaterializeError> {
    let scripts = bound_scripts(published)?;
    let manifest = scripts.join(PACKAGE_MANIFEST);
    let lockfile = scripts.join(PACKAGE_LOCK);
    let target = scripts.join("node_modules");
    if external {
        return Ok(Preparation::missed(
            "External-source skills cannot install executable dependencies",
        ));
    }
    if cfg!(windows) {
        return Ok(Preparation::missed(
            "Managed script dependencies are unavailable on native win32",
        ));
    }
    // Presence only; the locked boundary check admits regular files and refuses links.
    if !exists(&manifest) {
        return Ok(Preparation {
            ready: false,
            warning: None,
        });
    }
    if !exists(&lockfile) {
        return Ok(Preparation::missed(
            "Script package-lock.json is unavailable",
        ));
    }
    if node.version.is_none() {
        return Ok(Preparation::missed(
            "Node is unavailable; parser dependencies were not installed",
        ));
    }
    let Some(npm) = runner.which("npm") else {
        return Ok(Preparation::missed(
            "npm is unavailable; scripts remain usable in line-based mode",
        ));
    };
    // The root lock file is created in the namespace, so the namespace is checked first.
    if !published
        .root
        .parent()
        .is_some_and(cache::namespace_contained)
    {
        return Err(MaterializeError::UnsafePath(
            published.root.display().to_string(),
        ));
    }
    let lock = cache::lock_root_async(&published.root).await?;
    let paths = DependencyPaths {
        root: published.root.clone(),
        generation: published.generation.clone(),
        stage: published.root.join(cache::stage_name(
            "deps",
            &Uuid::new_v4().simple().to_string(),
        )?),
        manifest,
        lockfile,
        target,
    };
    let (lock, early) = blocking({
        let paths = paths.clone();
        move || prepare_dependencies(lock, &paths)
    })
    .await??;
    if let Some(early) = early {
        return Ok(early);
    }
    let command = ChildCommand {
        program: &npm,
        args: NPM_CI_ARGS,
        cwd: &paths.stage,
        overlay: &[("PUPPETEER_CACHE_DIR", browser_cache)],
    };
    let display = command.display();
    let run = runner
        .run_owned(command, &|pid| {
            record_launch(&paths.stage.join(cache::STAGE_OWNER_FILE), pid)
        })
        .await;
    if !run.teardown_confirmed || run.end == ChildEnd::Unknown {
        // The tree may still write here, or its result is unknown: the stage stays
        // launch-pending or launched, guarded, even when a stop was confirmed.
        return match run.end {
            ChildEnd::Cancelled => Err(MaterializeError::Interrupted),
            _ => Ok(Preparation::missed(cache::preserved_stage_warning(
                &paths.stage,
            ))),
        };
    }
    blocking(move || finish_dependencies(lock, &paths, run, &display)).await?
}

#[derive(Clone)]
struct DependencyPaths {
    root: PathBuf,
    generation: PathBuf,
    stage: PathBuf,
    manifest: PathBuf,
    lockfile: PathBuf,
    target: PathBuf,
}

impl DependencyPaths {
    /// The selected root, generation and scripts directory are real directories under a real
    /// cache, with no link in the chain, and the package inputs are regular files in it.
    /// Checked under the held root lock.
    fn check_boundary(&self) -> Result<(), MaterializeError> {
        let digest = self.generation.file_name().and_then(OsStr::to_str);
        let scripts = self.generation.join(SCRIPTS_DIR);
        let inputs = [PACKAGE_MANIFEST, PACKAGE_LOCK]
            .iter()
            .all(|name| cache::contained(&scripts, &[name], false));
        if cache::root_contained(&self.root, &[digest.unwrap_or_default(), SCRIPTS_DIR]) && inputs {
            Ok(())
        } else {
            Err(MaterializeError::UnsafePath(
                self.root.display().to_string(),
            ))
        }
    }
}

fn install_failed(error: &dyn fmt::Display) -> Preparation {
    Preparation::missed(format!("Parser dependency install failed: {error}"))
}

/// Readiness first, then a launch-pending stage of this writer's own. Preserved stages stay
/// as they are and block nothing, since every install writes only its own stage.
fn prepare_dependencies(
    lock: CacheLock,
    paths: &DependencyPaths,
) -> Result<(CacheLock, Option<Preparation>), MaterializeError> {
    if !exists(&paths.generation) {
        return Err(MaterializeError::Unavailable);
    }
    paths.check_boundary()?;
    if cache::dependencies_ready(&paths.target, &paths.lockfile) {
        return Ok((lock, Some(Preparation::ready())));
    }
    // A browser child that may still run from this generation's packages keeps them in place.
    if cache::generation_in_use(&paths.generation) {
        return Ok((lock, Some(Preparation::missed(GENERATION_IN_USE))));
    }
    cache::sweep_stages(&lock, &paths.root)?;
    if exists(&paths.target) {
        remove_entry(&paths.target)?;
    }
    let stage = &paths.stage;
    let prepared = (|| {
        create_private_dir(stage)?;
        cache::write_stage_state(stage, StageState::Prelaunch)?;
        fs::copy(&paths.manifest, stage.join(PACKAGE_MANIFEST))?;
        fs::copy(&paths.lockfile, stage.join(PACKAGE_LOCK))?;
        cache::write_stage_state(stage, StageState::LaunchPending)
    })();
    if let Err(error) = prepared {
        // No launch was attempted, so the stage holds only this writer's files.
        let _ = fs::remove_dir_all(stage);
        return Ok((lock, Some(install_failed(&error))));
    }
    Ok((lock, None))
}

fn finish_dependencies(
    _lock: CacheLock,
    paths: &DependencyPaths,
    run: ChildRun,
    display: &str,
) -> Result<Preparation, MaterializeError> {
    // The boundary is checked again before the stage is touched; a failure keeps it guarded.
    paths.check_boundary()?;
    // Recorded before any further work, so a crash after this point leaves a sweepable stage.
    cache::write_stage_state(&paths.stage, StageState::TeardownConfirmed)?;
    let outcome = match run.end {
        ChildEnd::Exited { code: 0 } => {
            attach_dependencies(&paths.stage, &paths.target, &paths.lockfile)
                .map(|()| Preparation::ready())
                .or_else(|error| Ok(install_failed(&error)))
        }
        ChildEnd::TimedOut => Ok(install_failed(&format!("Timed out running {display}"))),
        ChildEnd::Cancelled => Err(MaterializeError::Interrupted),
        ChildEnd::Exited { .. } | ChildEnd::Unknown | ChildEnd::NotLaunched => {
            Ok(install_failed(&child_output(&run.stderr, "npm ci failed")))
        }
    };
    fs::remove_dir_all(&paths.stage)?;
    outcome
}

/// Python's `_ensure_browser`: fetch the browser build the installed Puppeteer expects into
/// the shared cache, and report readiness only with a real artifact and a matching record.
pub async fn ensure_browser(
    runner: &impl ChildRunner,
    home: &Path,
    published: &PublishedScripts,
    dependencies_ready: bool,
    external: bool,
) -> Result<Preparation, MaterializeError> {
    if external {
        return Ok(Preparation::missed(
            "External-source skills cannot execute browser installers",
        ));
    }
    if cfg!(windows) {
        return Ok(Preparation::missed(
            "Managed browser setup is unavailable on native win32",
        ));
    }
    if !dependencies_ready {
        return Ok(Preparation::missed(
            "Browser setup requires installed parser dependencies",
        ));
    }
    // The same installed generation the dependency step verified: bound to its root in this
    // home's namespace. The root lock is held from inspection through the fetch's finish, so
    // no writer replaces the generation meanwhile; it is always taken before the browser
    // cache lock, and the dependency step never takes the browser lock.
    let scripts_dir = bound_scripts(published)?;
    let namespace = cache::scripts_namespace(home);
    let unsafe_root = || MaterializeError::UnsafePath(published.root.display().to_string());
    if published.root.parent() != Some(namespace.as_path())
        || !cache::namespace_contained(&namespace)
    {
        return Err(unsafe_root());
    }
    let _root_lock = cache::lock_root_async(&published.root).await?;
    let digest = published.generation.file_name().and_then(OsStr::to_str);
    if !cache::root_contained(&published.root, &[digest.unwrap_or_default(), SCRIPTS_DIR]) {
        return Err(unsafe_root());
    }
    let expected = match cache::browser_expectation(scripts_dir) {
        Ok(expected) => expected,
        Err(warning) => return Ok(Preparation::missed(warning)),
    };
    let Some(executable) = cache::puppeteer_executable(scripts_dir) else {
        return Ok(Preparation::missed(
            "Local Puppeteer executable is unavailable; browser fetch skipped",
        ));
    };
    let cache_root = home.join("cache").join(BROWSER_CACHE);
    if !cache::prepare_cache_dir(&home.join("cache"), BROWSER_CACHE)? {
        return Err(MaterializeError::UnsafePath(
            cache_root.display().to_string(),
        ));
    }
    let lock = cache::lock_browser_cache(&cache_root).await?;
    let record = cache_root.join(cache::BROWSER_FETCH_OWNER_FILE);
    // The generation's use guard outlives this call: a dropped future or an unsettled child
    // leaves it in place, so repair and replacement of this generation stay refused until a
    // confirmed teardown clears it.
    let guard = cache::generation_use_record(&published.generation)?;
    let (lock, early) = blocking({
        let (cache_root, record, expected) = (cache_root.clone(), record.clone(), expected.clone());
        let (generation, guard) = (published.generation.clone(), guard.clone());
        move || guarded_browser(lock, &cache_root, &record, &expected, &generation, &guard)
    })
    .await??;
    if let Some(early) = early {
        return Ok(early);
    }
    let command = ChildCommand {
        program: &executable,
        args: &["browsers", "install", "chrome"],
        cwd: scripts_dir,
        overlay: &[("PUPPETEER_CACHE_DIR", &cache_root)],
    };
    let display = command.display();
    let run = runner
        .run_owned(command, &|pid| {
            record_launch(&record, pid);
            record_launch(&guard, pid);
        })
        .await;
    if !run.teardown_confirmed || run.end == ChildEnd::Unknown {
        return match run.end {
            ChildEnd::Cancelled => Err(MaterializeError::Interrupted),
            _ => Ok(Preparation::missed(
                "A prior browser fetch process is still active",
            )),
        };
    }
    let ChildRun { end, stderr, .. } = run;
    blocking(move || {
        let _lock = lock;
        browser_boundary(&cache_root)?;
        fs::remove_file(&record)?;
        fs::remove_file(&guard)?;
        match end {
            ChildEnd::Exited { code: 0 } => {
                if !cache::browser_artifact_present(&cache_root, &expected) {
                    return Ok(Preparation::missed(
                        "Puppeteer reported success without a compatible browser artifact",
                    ));
                }
                cache::write_browser_readiness(&cache_root, &expected)?;
                Ok(Preparation::ready())
            }
            ChildEnd::TimedOut => Err(MaterializeError::TimedOut(display)),
            ChildEnd::Cancelled => Err(MaterializeError::Interrupted),
            ChildEnd::Exited { .. } | ChildEnd::Unknown | ChildEnd::NotLaunched => Ok(
                Preparation::missed(child_output(&stderr, "Puppeteer browser fetch failed")),
            ),
        }
    })
    .await?
}

/// [`prepare_browser`] under the generation's use guard, all under the root and browser locks.
/// An unresolved guard from an earlier fetch is never replaced: a ready browser is still
/// reused, and nothing launches. Otherwise the guard is written launch-pending before any
/// launch and removed again when preparation decides not to launch.
fn guarded_browser(
    lock: CacheLock,
    cache_root: &Path,
    record: &Path,
    expected: &cache::BrowserReadiness,
    generation: &Path,
    guard: &Path,
) -> Result<(CacheLock, Option<Preparation>), MaterializeError> {
    if cache::generation_in_use(generation) {
        let early = if cache::browser_ready(cache_root, expected) {
            Preparation::ready()
        } else {
            Preparation::missed("A prior browser fetch process is still active")
        };
        return Ok((lock, Some(early)));
    }
    cache::write_owner_state(guard, StageState::LaunchPending)?;
    match prepare_browser(lock, cache_root, record, expected) {
        Ok((lock, None)) => Ok((lock, None)),
        Ok((lock, Some(early))) => {
            fs::remove_file(guard)?;
            Ok((lock, Some(early)))
        }
        Err(error) => {
            let _ = fs::remove_file(guard);
            Err(error)
        }
    }
}

/// A verified ready browser is reused even beside a prior fetch's record; otherwise an
/// unfinished prior fetch still gates a conflicting one.
fn prepare_browser(
    lock: CacheLock,
    cache_root: &Path,
    record: &Path,
    expected: &cache::BrowserReadiness,
) -> Result<(CacheLock, Option<Preparation>), MaterializeError> {
    browser_boundary(cache_root)?;
    if cache::browser_ready(cache_root, expected) {
        return Ok((lock, Some(Preparation::ready())));
    }
    if exists(record) {
        if !cache::owner_finished(record) {
            let active = "A prior browser fetch process is still active";
            return Ok((lock, Some(Preparation::missed(active))));
        }
        fs::remove_file(record)?;
    }
    cache::write_owner_state(record, StageState::LaunchPending)?;
    Ok((lock, None))
}

/// The browser cache is a real directory under a real `<home>/cache`, checked under its lock.
fn browser_boundary(cache_root: &Path) -> Result<(), MaterializeError> {
    match cache_root.parent() {
        Some(cache) if cache::contained(cache, &[BROWSER_CACHE], true) => Ok(()),
        _ => Err(MaterializeError::UnsafePath(
            cache_root.display().to_string(),
        )),
    }
}

const BROWSER_CACHE: &str = "puppeteer";

/// Python's `_TERMINATE_GRACE_SECONDS`, for each rung of the stop ladder.
const TERMINATE_GRACE: Duration = Duration::from_secs(5);
/// How quickly a cancellation is noticed; `CancelSignal` exposes no awaitable.
const CANCEL_POLL: Duration = Duration::from_millis(50);
/// The most child output kept: the node probe's stdout, which is one short line, and the head
/// of an owned run's stderr.
const PROBE_OUTPUT: usize = 64 * 1024;

/// The production [`ChildRunner`]: owned runs start under the shared watchdog, which reaps the
/// tree if this process dies, and probes use the shared one-shot run.
pub struct SharedChildren {
    watchdog: PathBuf,
    environment: ProviderEnvironment,
    cancel: CancelSignal,
    run_limit: Option<Duration>,
}

impl SharedChildren {
    /// `watchdog` is the host executable serving the shared watchdog dispatch; `environment`
    /// is the approved snapshot children start from. `run_limit` is the deadline the
    /// composing host gives each installer run, which holds the shared cache lock while it
    /// runs; `None` lets a run continue until it exits or `cancel` fires.
    pub fn new(
        watchdog: PathBuf,
        environment: ProviderEnvironment,
        cancel: CancelSignal,
        run_limit: Option<Duration>,
    ) -> Self {
        Self {
            watchdog,
            environment,
            cancel,
            run_limit,
        }
    }

    fn spec<'a>(&self, command: &ChildCommand<'a>) -> ChildSpec<'a> {
        let overlay = command
            .overlay
            .iter()
            .map(|(key, value)| (OsString::from(key), value.as_os_str().to_owned()))
            .collect();
        ChildSpec::new(command.program, command.cwd)
            .args(command.args.iter().copied())
            .env(
                self.environment.clone(),
                EnvPolicy::Inherit {
                    remove: &[],
                    overlay,
                },
            )
            .stop(StopLadder::graceful(TERMINATE_GRACE, TERMINATE_GRACE))
    }
}

impl ChildRunner for SharedChildren {
    fn which(&self, program: &str) -> Option<PathBuf> {
        let path = self
            .environment
            .get(OsStr::new("PATH"))
            .map(OsString::as_os_str);
        let cwd = Path::new("/");
        resolve_executable(OsStr::new(program), cwd, path, LookupMode::AbsolutePathOnly)
            .map(PathBuf::from)
    }

    async fn probe(&self, command: ChildCommand<'_>, limit: Duration) -> Option<(i32, String)> {
        let spec = RunSpec {
            child: self.spec(&command),
            stdin: None,
            stdout: Capture::Head(PROBE_OUTPUT),
            stderr: Capture::Head(0),
            leader_exit: LeaderExit::AwaitEof,
        };
        match child::run(spec, Instant::now() + limit, self.cancel.clone()).await {
            RunOutcome::Exited { code, capture, .. } => {
                Some((code, String::from_utf8_lossy(&capture.stdout).into_owned()))
            }
            _ => None,
        }
    }

    async fn run_owned(
        &self,
        command: ChildCommand<'_>,
        spawned: &(dyn Fn(u32) + Sync),
    ) -> ChildRun {
        let spec = self
            .spec(&command)
            .stdin(StdioSpec::Null)
            .stdout(StdioSpec::Null)
            .stderr(StdioSpec::Piped);
        let loss = OwnerLoss::ReapTree {
            watchdog: Watchdog::new(&self.watchdog),
        };
        // A failed launch may still have started the watchdog, so its result is unknown.
        let Ok(mut child) = OwnedChild::spawn(spec, loss).await else {
            return ChildRun {
                end: ChildEnd::Unknown,
                teardown_confirmed: false,
                stderr: StderrHead::default(),
            };
        };
        if let Some(pid) = child.id() {
            spawned(pid);
        }
        let pipe = child.take_stderr();
        let reading = async move {
            match pipe {
                Some(pipe) => read_head(pipe, PROBE_OUTPUT).await,
                None => StderrHead::default(),
            }
        };
        let work = async {
            let ended = tokio::select! {
                status = child.wait() => match status {
                    Ok(status) => Ok(status.code().unwrap_or(-1)),
                    Err(_) => Err(ChildEnd::Unknown),
                },
                () = expired(self.run_limit) => Err(ChildEnd::TimedOut),
                () = cancelled(&self.cancel) => Err(ChildEnd::Cancelled),
            };
            // Only the watchdog's answer proves the whole tree is gone, after an exit too.
            let teardown_confirmed = child
                .stop(StopLadder::graceful(TERMINATE_GRACE, TERMINATE_GRACE))
                .await
                .is_ok();
            (ended, teardown_confirmed)
        };
        let ((ended, teardown_confirmed), stderr) =
            with_drain(reading, work, TERMINATE_GRACE).await;
        let end = match ended {
            Ok(code) => ChildEnd::Exited { code },
            Err(end) => end,
        };
        ChildRun {
            end,
            teardown_confirmed,
            stderr,
        }
    }
}

async fn cancelled(signal: &CancelSignal) {
    while !signal.is_cancelled() {
        tokio::time::sleep(CANCEL_POLL).await;
    }
}

async fn expired(limit: Option<Duration>) {
    match limit {
        Some(limit) => tokio::time::sleep(limit).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn published(root: &str, generation: &str, scripts_dir: &str) -> PublishedScripts {
        PublishedScripts {
            root: PathBuf::from(root),
            generation: PathBuf::from(generation),
            scripts_dir: PathBuf::from(scripts_dir),
            files_written: 0,
            node_floor: None,
            runtime_warning: None,
            warnings: Vec::new(),
        }
    }

    /// The mutation boundary refuses a value whose effect paths leave its root, even though
    /// only the publisher can build one.
    #[test]
    fn bound_scripts_refuses_effect_paths_outside_the_root() {
        let bound = published("/c/r", "/c/r/g", "/c/r/g/scripts");
        assert_eq!(
            bound_scripts(&bound).ok(),
            Some(Path::new("/c/r/g/scripts"))
        );
        for unbound in [
            published("/c/r", "/c/r/g", "/x/g/scripts"),
            published("/c/r", "/x/g", "/x/g/scripts"),
            published("/c/r", "/c/r/g/deeper", "/c/r/g/deeper/scripts"),
            published("/c/r", "/c/r/g", "/c/r/g/other"),
        ] {
            assert!(
                matches!(
                    bound_scripts(&unbound),
                    Err(MaterializeError::UnsafePath(_))
                ),
                "accepted {unbound:?}"
            );
        }
    }

    /// The head stops at the bound across reads, and every byte past it is still counted.
    #[tokio::test]
    async fn read_head_keeps_the_bound_and_counts_the_rest() {
        let text = b"0123456789";
        assert_eq!(
            read_head(&text[..], 4).await,
            StderrHead {
                kept: b"0123".to_vec(),
                total: 10
            }
        );
        assert_eq!(
            read_head(&text[..], 64).await,
            StderrHead {
                kept: text.to_vec(),
                total: 10
            }
        );
        assert_eq!(
            read_head(&text[..], 0).await,
            StderrHead {
                kept: Vec::new(),
                total: 10
            }
        );
        let long = vec![b'x'; 3 * 8192 + 5];
        let head = read_head(&long[..], 8192 + 3).await;
        assert_eq!((head.kept.len(), head.total), (8192 + 3, 3 * 8192 + 5));
    }

    /// A reader that yields its bytes once, then fails.
    struct FailingAfter(&'static [u8], bool);

    impl AsyncRead for FailingAfter {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> std::task::Poll<io::Result<()>> {
            if self.1 {
                return std::task::Poll::Ready(Err(io::Error::other("synthetic read failure")));
            }
            self.1 = true;
            buf.put_slice(self.0);
            std::task::Poll::Ready(Ok(()))
        }
    }

    /// A read error discards the head, whose last line nothing would mark as incomplete.
    #[tokio::test]
    async fn read_head_discards_a_head_ended_by_a_read_error() {
        let head = read_head(FailingAfter(b"npm ERR! https://user:partial", false), 64).await;
        assert_eq!(head, StderrHead::default());
    }

    /// A drain still open after the work ends gets only the grace: a pipe held by a process
    /// outside the tree yields no stderr instead of a stalled run. One that ends in time is kept.
    #[tokio::test]
    async fn with_drain_bounds_the_join_after_the_work() {
        let held = with_drain(
            std::future::pending::<StderrHead>(),
            async { 7 },
            Duration::from_millis(20),
        )
        .await;
        assert_eq!(held, (7, StderrHead::default()));
        let late = StderrHead {
            kept: b"late".to_vec(),
            total: 4,
        };
        let finished = with_drain(
            async {
                tokio::task::yield_now().await;
                late.clone()
            },
            async { 8 },
            Duration::from_secs(5),
        )
        .await;
        assert_eq!(finished, (8, late));
    }
}
