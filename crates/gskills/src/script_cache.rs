//! Script cache records: root ownership, generation provenance, private stages and runtime
//! readiness. No route or startup step uses them yet.
//!
//! Roots, generations, provenance, readiness records and lock files keep Python's names and
//! JSON so both writers share one cache. Native stages use their own prefix and owner record:
//! Python's sweep (`.gobby-stage-`) never sees them, and they are swept only here.

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

#[cfg(not(windows))]
use gobby_core::durable_file::try_exclusive_lock;
use gobby_core::durable_file::{FileLock, durable_replace};
use gobby_core::json::{self, Json, Style};
use gobby_core::process_identity::{process_birth_identity, recorded_process_is_alive};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[cfg(windows)]
pub(crate) mod windows;

pub const OWNER_FILE: &str = "owner.json";
pub const PROVENANCE_FILE: &str = "provenance.json";
pub const DEPENDENCY_READY_FILE: &str = ".gobby-dependencies-ready.json";
pub const BROWSER_READY_FILE: &str = ".gobby-browser-ready.json";
pub const STAGE_PREFIX: &str = ".gobby-native-stage-";
pub const STAGE_OWNER_FILE: &str = ".gobby-native-stage-owner.json";
/// The native browser fetch's owner record in the shared browser cache.
pub const BROWSER_FETCH_OWNER_FILE: &str = ".gobby-native-browser-fetch-owner.json";
const SCHEMA_VERSION: u64 = 1;
const FILE_MODE: u32 = 0o600;
/// Python's 0.05 s lock retry interval.
const LOCK_RETRY: std::time::Duration = std::time::Duration::from_millis(50);

/// `json.dumps(value, sort_keys=True)`.
pub(crate) const SORTED: Style = Style {
    ensure_ascii: true,
    compact: false,
    sort_keys: true,
    allow_nan: false,
};

/// The namespace holding every skill's script root.
pub fn scripts_namespace(home: &Path) -> PathBuf {
    home.join("cache").join(SCRIPTS_NAMESPACE)
}

pub const SCRIPTS_NAMESPACE: &str = "skill-scripts";

/// One skill's immutable-generation root.
pub fn scripts_root(home: &Path, skill_id: &str) -> PathBuf {
    scripts_namespace(home).join(skill_id)
}

/// A held cache lock. Sweeps and publications take one as proof of exclusion.
#[derive(Debug)]
pub struct CacheLock {
    _held: FileLock,
    #[cfg(windows)]
    _boundary: gobby_core::files_home::WindowsCacheDir,
}

#[cfg(not(windows))]
impl From<FileLock> for CacheLock {
    fn from(lock: FileLock) -> Self {
        Self { _held: lock }
    }
}

/// Lock the namespace for root discovery and first publication.
pub fn lock_namespace(namespace: &Path) -> io::Result<CacheLock> {
    lock_blocking(&lock_site(namespace, "namespace")?)
}

/// Lock one root through a sibling identity, so locking never creates the root.
pub fn lock_root(root: &Path) -> io::Result<CacheLock> {
    lock_blocking(&root_lock_site(root)?)
}

/// Lock one root from async code, polling so no runtime thread blocks on the lock.
pub async fn lock_root_async(root: &Path) -> io::Result<CacheLock> {
    lock_async(&root_lock_site(root)?).await
}

/// Lock the browser cache shared by every producer, polling from async code.
pub async fn lock_browser_cache(cache_root: &Path) -> io::Result<CacheLock> {
    lock_async(&lock_site(cache_root, ".gobby-browser-cache")?).await
}

fn root_lock_site(root: &Path) -> io::Result<LockSite> {
    let name = root
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or_else(invalid)?;
    #[cfg(windows)]
    windows::validate_lock_path(root, name)?;
    lock_site(
        root.parent().ok_or_else(invalid)?,
        &format!("{name}.gobby-root"),
    )
}

/// A `.{target}.lock` sidecar at `<cache>/<child>/`, the path `exclusive_export_file_lock`
/// and the Python writer use for the same target.
#[cfg_attr(
    not(any(unix, windows)),
    expect(
        dead_code,
        reason = "only supported platforms open the validated lock site"
    )
)]
struct LockSite {
    cache: PathBuf,
    child: String,
    name: String,
}

fn lock_site(directory: &Path, target: &str) -> io::Result<LockSite> {
    let child = directory
        .file_name()
        .and_then(OsStr::to_str)
        .filter(|child| is_plain_component(child))
        .ok_or_else(invalid)?;
    #[cfg(windows)]
    windows::validate_lock_path(directory, child)?;
    Ok(LockSite {
        cache: directory.parent().ok_or_else(invalid)?.to_path_buf(),
        child: child.to_owned(),
        name: format!(".{target}.lock"),
    })
}

#[cfg(windows)]
fn lock_blocking(site: &LockSite) -> io::Result<CacheLock> {
    windows::open_lock_file(site)?.lock_blocking()
}

/// Python's blocking `flock(LOCK_EX)` on the sidecar.
#[cfg(not(windows))]
fn lock_blocking(site: &LockSite) -> io::Result<CacheLock> {
    let file = open_lock_file(site)?;
    #[cfg(unix)]
    loop {
        match rustix::fs::flock(&file, rustix::fs::FlockOperation::LockExclusive) {
            Ok(()) => break,
            Err(rustix::io::Errno::INTR) => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(CacheLock::from(FileLock::from_locked(file)))
}

#[cfg(windows)]
async fn lock_async(site: &LockSite) -> io::Result<CacheLock> {
    windows::open_lock_file(site)?.lock_async().await
}

/// The same flock, taken with Python's 0.05 s non-blocking retry.
#[cfg(not(windows))]
async fn lock_async(site: &LockSite) -> io::Result<CacheLock> {
    let file = open_lock_file(site)?;
    while !try_exclusive_lock(&file)? {
        tokio::time::sleep(LOCK_RETRY).await;
    }
    Ok(CacheLock::from(FileLock::from_locked(file)))
}

/// macOS can answer `ENOENT` to a caller whose create meets another caller's create of the same
/// missing file. The second attempt then finds the file; the third is a margin.
#[cfg(unix)]
const CREATE_ATTEMPTS: u8 = 3;

/// Open the sidecar relative to held directories: `<cache>` and `<child>` are opened as
/// directories without following a link, the sidecar is created or opened in the held
/// `<child>` without following a link, and only a regular file is accepted. Nothing creates
/// a parent, so a lock never traverses or makes a directory.
#[cfg(unix)]
fn open_lock_file(site: &LockSite) -> io::Result<fs::File> {
    use rustix::fs::{Mode, OFlags};
    let directory = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let cache = rustix::fs::open(&site.cache, directory, Mode::empty())?;
    let held = rustix::fs::openat(&cache, site.child.as_str(), directory, Mode::empty())?;
    let leaf = OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let name = site.name.as_str();
    let mut attempt = 1;
    let fd = loop {
        match rustix::fs::openat(
            &held,
            name,
            leaf | OFlags::RDWR | OFlags::CREATE,
            Mode::RUSR | Mode::WUSR,
        ) {
            // Python opens a lock it cannot write read-only, as `exclusive_export_file_lock` does.
            Err(rustix::io::Errno::ACCESS) => {
                break rustix::fs::openat(&held, name, leaf | OFlags::RDONLY, Mode::empty())?;
            }
            Err(rustix::io::Errno::NOENT) if attempt < CREATE_ATTEMPTS => attempt += 1,
            other => break other?,
        }
    };
    let file = fs::File::from(fd);
    if file.metadata()?.is_file() {
        Ok(file)
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "cache lock is not a regular file",
        ))
    }
}

#[cfg(not(any(unix, windows)))]
fn open_lock_file(_site: &LockSite) -> io::Result<fs::File> {
    Err(io::ErrorKind::Unsupported.into())
}

/// A private stage name: `.gobby-native-stage-<kind>-<token>`.
pub fn stage_name(kind: &str, token: &str) -> io::Result<String> {
    let valid = |part: &str| !part.is_empty() && !part.contains(['/', '\\']);
    if !valid(kind) || !valid(token) {
        return Err(invalid());
    }
    Ok(format!("{STAGE_PREFIX}{kind}-{token}"))
}

pub fn is_owned_stage(name: &OsStr) -> bool {
    name.to_str()
        .is_some_and(|name| name.starts_with(STAGE_PREFIX))
}

/// Facts proving one cache root belongs to a skill.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptsOwner {
    pub skill_id: String,
    pub skill_name: String,
    pub source_origin: Option<String>,
}

#[derive(Deserialize)]
struct OwnerRecord {
    schema_version: u64,
    skill_id: String,
    skill_name: String,
    #[serde(default)]
    source_origin: Option<String>,
}

/// Read a versioned root owner; anything unreadable or malformed proves no ownership.
pub fn read_scripts_owner(root: &Path) -> Option<ScriptsOwner> {
    parse_scripts_owner(&read_plain(&root.join(OWNER_FILE))?)
}

pub(crate) fn parse_scripts_owner(bytes: &[u8]) -> Option<ScriptsOwner> {
    let record: OwnerRecord = serde_json::from_slice(bytes).ok()?;
    (record.schema_version == SCHEMA_VERSION
        && !record.skill_id.is_empty()
        && !record.skill_name.is_empty())
    .then_some(ScriptsOwner {
        skill_id: record.skill_id,
        skill_name: record.skill_name,
        source_origin: record.source_origin,
    })
}

pub fn write_scripts_owner(root: &Path, owner: &ScriptsOwner) -> io::Result<()> {
    write_json(&root.join(OWNER_FILE), &scripts_owner_value(owner), SORTED)
}

pub(crate) fn scripts_owner_value(owner: &ScriptsOwner) -> Json {
    let origin = owner.source_origin.clone().map_or(Json::Null, Json::Str);
    Json::Object(vec![
        (
            "schema_version".into(),
            Json::Int(SCHEMA_VERSION.to_string()),
        ),
        ("skill_id".into(), Json::Str(owner.skill_id.clone())),
        ("skill_name".into(), Json::Str(owner.skill_name.clone())),
        ("source_origin".into(), origin),
    ])
}

/// Publish normalized revision provenance beside one generation.
pub fn write_provenance(generation: &Path, value: &Json) -> io::Result<()> {
    write_json(&generation.join(PROVENANCE_FILE), value, json::CANONICAL)
}

/// The launch state of whatever may write into a native stage.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum StageState {
    /// Only the writer touches the stage; no launch was attempted.
    Prelaunch,
    /// A launch was or is being attempted; a child may exist without a recorded identity.
    LaunchPending,
    /// A child with this identity may still write.
    Launched {
        child_pid: u32,
        child_created_at: f64,
    },
    /// The shared watchdog confirmed the child tree is gone.
    TeardownConfirmed,
}

#[derive(Debug, Serialize, Deserialize)]
struct StageOwner {
    schema_version: u64,
    writer_pid: u32,
    writer_created_at: f64,
    #[serde(flatten)]
    state: StageState,
}

/// Durably record this process as the stage's writer, in `state`.
pub fn write_stage_state(stage: &Path, state: StageState) -> io::Result<()> {
    write_owner_state(&stage.join(STAGE_OWNER_FILE), state)
}

/// Durably record this process as the writer named by the owner record at `record`.
pub fn write_owner_state(record: &Path, state: StageState) -> io::Result<()> {
    let writer_pid = std::process::id();
    let identity = process_birth_identity(writer_pid)
        .ok_or_else(|| io::Error::other("cannot record writer identity"))?;
    let owner = StageOwner {
        schema_version: SCHEMA_VERSION,
        writer_pid,
        writer_created_at: identity.created_at,
        state,
    };
    let bytes = serde_json::to_vec(&owner).map_err(io::Error::other)?;
    durable_replace(record, &bytes, FILE_MODE)
}

/// Whether a native stage may be removed now; see [`owner_finished`].
pub fn stage_is_removable(stage: &Path) -> bool {
    owner_finished(&stage.join(STAGE_OWNER_FILE))
}

/// Whether the owner record at `record` positively proves nothing can still write: a confirmed
/// teardown, or a prelaunch record whose writer is gone. Live, launch-pending, launched,
/// missing and malformed records prove nothing.
pub fn owner_finished(record: &Path) -> bool {
    let Some(record) =
        read_plain(record).and_then(|bytes| serde_json::from_slice::<StageOwner>(&bytes).ok())
    else {
        return false;
    };
    if record.schema_version != SCHEMA_VERSION {
        return false;
    }
    match record.state {
        StageState::TeardownConfirmed => true,
        StageState::Prelaunch => {
            !recorded_process_is_alive(record.writer_pid, record.writer_created_at)
        }
        StageState::LaunchPending | StageState::Launched { .. } => false,
    }
}

/// Remove removable native stages directly under `parent` and return the preserved ones.
/// The caller holds the lock that owns `parent`.
pub fn sweep_stages(_held: &CacheLock, parent: &Path) -> io::Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(parent) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut preserved = Vec::new();
    for entry in entries {
        let entry = entry?;
        if !is_owned_stage(&entry.file_name()) {
            continue;
        }
        let path = entry.path();
        if entry.file_type()?.is_dir() && stage_is_removable(&path) {
            fs::remove_dir_all(&path)?;
        } else {
            preserved.push(path);
        }
    }
    preserved.sort();
    Ok(preserved)
}

pub fn preserved_stage_warning(path: &Path) -> String {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    format!("Preserved active cache stage: {name}")
}

/// Mark staged dependencies as installed from the lockfile with `lock_hash`.
pub fn write_dependency_ready(node_modules: &Path, lock_hash: &str) -> io::Result<()> {
    write_json(
        &node_modules.join(DEPENDENCY_READY_FILE),
        &Json::Object(vec![
            ("lock_hash".into(), Json::Str(lock_hash.to_owned())),
            (
                "schema_version".into(),
                Json::Int(SCHEMA_VERSION.to_string()),
            ),
        ]),
        SORTED,
    )
}

/// Installed dependencies are reusable only as a real directory whose marker names the hash of
/// the lockfile that is actually present.
pub fn dependencies_ready(node_modules: &Path, lockfile: &Path) -> bool {
    #[derive(Deserialize, PartialEq)]
    #[serde(deny_unknown_fields)]
    struct Ready {
        lock_hash: String,
        schema_version: u64,
    }
    let real_dir = fs::symlink_metadata(node_modules).is_ok_and(|meta| meta.is_dir());
    let (Some(marker), Some(lock)) = (
        read_plain(&node_modules.join(DEPENDENCY_READY_FILE)),
        read_plain(lockfile),
    ) else {
        return false;
    };
    real_dir
        && serde_json::from_slice::<Ready>(&marker).is_ok_and(|ready| {
            ready
                == Ready {
                    lock_hash: sha256_bytes(&lock),
                    schema_version: SCHEMA_VERSION,
                }
        })
        && locked_packages_present(node_modules, &lock)
}

/// Every package the lockfile requires is installed as a real, contained directory whose
/// manifest carries the locked version. Optional, development, peer, extraneous and linked
/// entries may be absent after a correct install (npm's omit settings), so they are not required. Lockfile versions 2 and 3 list `packages` by path;
/// version 1 nests `dependencies` the way the tree is laid out.
fn locked_packages_present(node_modules: &Path, lock: &[u8]) -> bool {
    let Ok(Value::Object(lock)) = serde_json::from_slice::<Value>(lock) else {
        return false;
    };
    let mut required = Vec::new();
    match (lock.get("packages"), lock.get("lockfileVersion")) {
        (Some(Value::Object(packages)), _) => {
            for (key, entry) in packages {
                if key.is_empty() || !key.starts_with("node_modules/") {
                    continue; // the root project and workspace sources
                }
                let Some(parts) = key.strip_prefix("node_modules/") else {
                    continue;
                };
                required.push((parts.split('/').map(str::to_owned).collect(), entry));
            }
        }
        (None, Some(version)) if version.as_u64() == Some(1) => {
            collect_v1(lock.get("dependencies"), &[], &mut required);
        }
        _ => return false,
    }
    required.into_iter().all(|(parts, entry)| {
        let skipped = [
            "optional",
            "dev",
            "devOptional",
            "peer",
            "extraneous",
            "link",
        ]
        .iter()
        .any(|flag| entry.get(flag).and_then(Value::as_bool) == Some(true));
        let locked = entry.get("version").and_then(Value::as_str);
        if skipped || locked.is_some_and(|version| version.starts_with("file:")) {
            return true;
        }
        let parts: Vec<&str> = parts.iter().map(String::as_str).collect();
        if !contained(node_modules, &parts, true) {
            return false;
        }
        // A git, tarball or alias source records a URL here, not the manifest's version.
        let Some(locked) = locked.filter(|version| !version.contains(':')) else {
            return true;
        };
        let directory: PathBuf = parts
            .iter()
            .fold(node_modules.to_path_buf(), |path, part| path.join(part));
        read_plain(&directory.join("package.json"))
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .is_some_and(|manifest| manifest.get("version").and_then(Value::as_str) == Some(locked))
    })
}

fn collect_v1<'a>(
    dependencies: Option<&'a Value>,
    parent: &[String],
    required: &mut Vec<(Vec<String>, &'a Value)>,
) {
    let Some(Value::Object(dependencies)) = dependencies else {
        return;
    };
    for (name, entry) in dependencies {
        let mut parts = parent.to_vec();
        parts.extend(name.split('/').map(str::to_owned));
        let mut nested = parts.clone();
        nested.push("node_modules".to_owned());
        collect_v1(entry.get("dependencies"), &nested, required);
        required.push((parts, entry));
    }
}

/// Whether `parts` under the real directory `base` name a real entry (a directory when
/// `directory`, else a file) reached only through real directories, never through a link.
pub(crate) fn contained(base: &Path, parts: &[&str], directory: bool) -> bool {
    let mut path = base.to_path_buf();
    if !fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_dir()) || parts.is_empty() {
        return false;
    }
    parts.iter().enumerate().all(|(index, part)| {
        path.push(part);
        let last = index + 1 == parts.len();
        is_plain_component(part)
            && fs::symlink_metadata(&path).is_ok_and(|meta| {
                if last && !directory {
                    meta.is_file()
                } else {
                    meta.is_dir()
                }
            })
    })
}

/// One native normal path component that cannot escape, alias or name a native stage. A colon
/// is refused on every platform, so a drive-prefixed or stream name is never root-relative.
pub(crate) fn is_plain_component(name: &str) -> bool {
    let mut components = Path::new(name).components();
    matches!(components.next(), Some(std::path::Component::Normal(_)))
        && components.next().is_none()
        && !name.contains(['/', '\\', ':', '\0'])
        && !is_owned_stage(name.as_ref())
}

/// Whether the cache path `root` (`<home>/cache/skill-scripts/<id>`) and `below` it are real
/// directories from `<home>/cache` down, with no link anywhere in that chain. Links above
/// `<home>` resolve once.
pub(crate) fn root_contained(root: &Path, below: &[&str]) -> bool {
    let namespace = root.parent();
    let cache = namespace.and_then(Path::parent);
    let (Some(namespace), Some(cache), Some(id)) = (namespace, cache, root.file_name()) else {
        return false;
    };
    let (Some(namespace_name), Some(id)) = (namespace.file_name(), id.to_str()) else {
        return false;
    };
    let mut parts = vec![namespace_name.to_str().unwrap_or_default(), id];
    parts.extend_from_slice(below);
    contained(cache, &parts, true)
}

/// Make `<home>/cache/<child>` exist as real directories before any lock file or parent is
/// created inside it: each missing level is created privately from its real parent, and an
/// existing link (std reports Windows symlinks and junctions as links too) answers `false`,
/// so nothing traverses it.
pub fn prepare_cache_dir(cache: &Path, child: &str) -> io::Result<bool> {
    for (directory, name) in [(cache, None), (&cache.join(child), Some(child))] {
        if name.is_some_and(|name| !is_plain_component(name)) {
            return Ok(false);
        }
        let meta = match fs::symlink_metadata(directory) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                match create_private_dir(directory) {
                    Ok(()) => continue,
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                        fs::symlink_metadata(directory)?
                    }
                    Err(error) => return Err(error),
                }
            }
            other => other?,
        };
        if !meta.is_dir() {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Whether `namespace` (`<home>/cache/skill-scripts`) is a real directory under a real
/// `<home>/cache`.
pub(crate) fn namespace_contained(namespace: &Path) -> bool {
    match (
        namespace.parent(),
        namespace.file_name().and_then(OsStr::to_str),
    ) {
        (Some(cache), Some(name)) => contained(cache, &[name], true),
        _ => false,
    }
}

/// Identity of browser artifacts compatible with one installed Puppeteer runtime.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct BrowserReadiness {
    pub platform: String,
    pub puppeteer_version: String,
    pub browser_build: String,
    pub channel: String,
}

pub fn read_browser_readiness(cache_root: &Path) -> Option<BrowserReadiness> {
    let value: BrowserReadiness =
        serde_json::from_slice(&read_plain(&cache_root.join(BROWSER_READY_FILE))?).ok()?;
    [
        &value.platform,
        &value.puppeteer_version,
        &value.browser_build,
        &value.channel,
    ]
    .iter()
    .all(|field| !field.is_empty())
    .then_some(value)
}

pub fn write_browser_readiness(cache_root: &Path, readiness: &BrowserReadiness) -> io::Result<()> {
    let value = Json::Object(vec![
        (
            "browser_build".into(),
            Json::Str(readiness.browser_build.clone()),
        ),
        ("channel".into(), Json::Str(readiness.channel.clone())),
        ("platform".into(), Json::Str(readiness.platform.clone())),
        (
            "puppeteer_version".into(),
            Json::Str(readiness.puppeteer_version.clone()),
        ),
    ]);
    write_json(&cache_root.join(BROWSER_READY_FILE), &value, SORTED)
}

/// The browser cache is reusable only when its record matches `expected` and a real
/// executable artifact for that build exists.
pub fn browser_ready(cache_root: &Path, expected: &BrowserReadiness) -> bool {
    read_browser_readiness(cache_root).as_ref() == Some(expected)
        && browser_artifact_present(cache_root, expected)
}

/// Whether `<cache>/<channel>/` holds a build directory naming the expected build with an
/// executable regular file inside. Links are never followed.
pub fn browser_artifact_present(cache_root: &Path, expected: &BrowserReadiness) -> bool {
    let Ok(builds) = fs::read_dir(cache_root.join(&expected.channel)) else {
        return false;
    };
    builds.flatten().any(|build| {
        build
            .file_name()
            .to_string_lossy()
            .contains(&expected.browser_build)
            && build.file_type().is_ok_and(|kind| kind.is_dir())
            && holds_executable(&build.path())
    })
}

/// Python's `_browser_expectation`, from the installed Puppeteer's own files, each read only as
/// a regular file reached from a real `node_modules` without a link.
pub fn browser_expectation(scripts_dir: &Path) -> Result<BrowserReadiness, &'static str> {
    let modules = scripts_dir.join("node_modules");
    let read = |parts: &[&str]| {
        contained(&modules, parts, false)
            .then(|| {
                fs::read(
                    parts
                        .iter()
                        .fold(modules.clone(), |path, part| path.join(part)),
                )
            })
            .and_then(Result::ok)
    };
    let inspected = (|| {
        let package: serde_json::Value =
            serde_json::from_slice(&read(&["puppeteer", "package.json"])?).ok()?;
        let version = package.get("version")?.clone();
        let revisions = read(&["puppeteer-core", "lib", "puppeteer", "revisions.js"])?;
        Some((version, String::from_utf8(revisions).ok()?))
    })();
    let (version, revisions) = inspected.ok_or("Cannot inspect local Puppeteer runtime")?;
    let undetermined = "Cannot determine local Puppeteer compatibility";
    let version = version
        .as_str()
        .filter(|version| !version.is_empty())
        .ok_or(undetermined)?;
    let pattern = fancy_regex::Regex::new(r#"chrome\s*:\s*['"](?P<build>[^'"]+)['"]"#)
        .map_err(|_| undetermined)?;
    let build = pattern
        .captures(&revisions)
        .ok()
        .flatten()
        .and_then(|captures| captures.name("build"))
        .ok_or(undetermined)?
        .as_str()
        .to_owned();
    Ok(BrowserReadiness {
        platform: python_platform().to_owned(),
        puppeteer_version: version.to_owned(),
        browser_build: build,
        channel: "chrome".to_owned(),
    })
}

/// The local Puppeteer CLI: `node_modules/.bin/puppeteer` must be the package manager's
/// relative link into the installed `puppeteer` package, and its target a regular file reached
/// from a real `node_modules` without another link. The verified target is what runs.
pub fn puppeteer_executable(scripts_dir: &Path) -> Option<PathBuf> {
    let modules = scripts_dir.join("node_modules");
    if !contained(&modules, &[".bin"], true) {
        return None;
    }
    let link = fs::read_link(modules.join(".bin").join("puppeteer")).ok()?;
    let mut components = link.components();
    if components.next() != Some(std::path::Component::ParentDir) {
        return None;
    }
    let parts = components
        .map(|component| match component {
            std::path::Component::Normal(part) => part.to_str(),
            _ => None,
        })
        .collect::<Option<Vec<&str>>>()?;
    (parts.first() == Some(&"puppeteer") && contained(&modules, &parts, false))
        .then(|| parts.iter().fold(modules, |path, part| path.join(part)))
}

pub(crate) fn remove_entry(path: &Path) -> io::Result<()> {
    if fs::symlink_metadata(path)?.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

/// Whether anything, a link included, is at `path`.
pub(crate) fn exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

pub(crate) fn create_private_dir(path: &Path) -> io::Result<()> {
    let builder = &mut fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(builder, 0o700);
    builder.create(path)
}

/// Create the missing directories between `base` (which exists) and `path`.
pub(crate) fn create_private_dirs(base: &Path, path: &Path) -> io::Result<()> {
    if path == base || path.is_dir() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        create_private_dirs(base, parent)?;
    }
    create_private_dir(path)
}

fn holds_executable(directory: &Path) -> bool {
    let Ok(entries) = fs::read_dir(directory) else {
        return false;
    };
    entries.flatten().any(|entry| match entry.file_type() {
        Ok(kind) if kind.is_dir() => holds_executable(&entry.path()),
        Ok(kind) if kind.is_file() => entry.metadata().is_ok_and(|meta| is_executable(&meta)),
        _ => false,
    })
}

#[cfg(unix)]
fn is_executable(meta: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    meta.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable(_meta: &fs::Metadata) -> bool {
    true
}

/// Python's `sys.platform` for this host.
pub fn python_platform() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    }
}

/// Fsync every file and directory beneath `root`, then `root` itself. Links are not followed.
pub fn fsync_tree(root: &Path) -> io::Result<()> {
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            fsync_tree(&entry.path())?;
        } else if kind.is_file() {
            fs::File::open(entry.path())?.sync_all()?;
        }
    }
    fsync_directory(root)
}

#[cfg(unix)]
pub fn fsync_directory(path: &Path) -> io::Result<()> {
    fs::File::open(path)?.sync_all()
}

#[cfg(not(unix))]
pub fn fsync_directory(_path: &Path) -> io::Result<()> {
    Ok(())
}

pub fn sha256_bytes(bytes: &[u8]) -> String {
    use sha2::{Digest as _, Sha256};
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Read a regular file that is not a link; anything else reads as absent.
fn read_plain(path: &Path) -> Option<Vec<u8>> {
    fs::symlink_metadata(path)
        .ok()
        .filter(fs::Metadata::is_file)
        .and_then(|_| fs::read(path).ok())
}

fn write_json(path: &Path, value: &Json, style: Style) -> io::Result<()> {
    durable_replace(path, json_line(value, style)?.as_bytes(), FILE_MODE)
}

pub(crate) fn json_line(value: &Json, style: Style) -> io::Result<String> {
    let mut text = json::dumps(value, style).map_err(|_| invalid())?;
    text.push('\n');
    Ok(text)
}

fn invalid() -> io::Error {
    io::Error::from(io::ErrorKind::InvalidInput)
}

/// Run one filesystem phase on the blocking pool. What the phase owns, a held cache lock
/// included, stays owned until the phase finishes, even when the caller is dropped.
pub(crate) async fn blocking<T: Send + 'static>(
    phase: impl FnOnce() -> T + Send + 'static,
) -> io::Result<T> {
    tokio::task::spawn_blocking(phase)
        .await
        .map_err(io::Error::other)
}

/// Attach a confirmed install's `node_modules` only when it holds every locked package.
pub(crate) fn attach_dependencies(stage: &Path, target: &Path, lockfile: &Path) -> io::Result<()> {
    let staged = stage.join("node_modules");
    if !fs::symlink_metadata(&staged).is_ok_and(|meta| meta.is_dir()) {
        return Err(io::Error::other("npm ci produced no node_modules"));
    }
    let lock_hash = sha256_bytes(&fs::read(lockfile)?);
    write_dependency_ready(&staged, &lock_hash)?;
    if !dependencies_ready(&staged, lockfile) {
        return Err(io::Error::other("npm ci left a locked package missing"));
    }
    fsync_tree(&staged)?;
    fs::rename(&staged, target)?;
    fsync_directory(target.parent().unwrap_or(target))
}

/// The native use guard of one generation, `<root>/.gobby-native-use-<digest>.json`: an owner
/// record in the stage state model, written launch-pending under the root lock before a child
/// runs from the generation and removed only after its teardown is confirmed.
pub fn generation_use_record(generation: &Path) -> io::Result<PathBuf> {
    let digest = generation.file_name().and_then(OsStr::to_str);
    let digest = digest
        .filter(|digest| is_plain_component(digest))
        .ok_or_else(invalid)?;
    Ok(generation.with_file_name(format!(".gobby-native-use-{digest}.json")))
}

/// Whether a child may still be using `generation`: its guard exists and does not prove the
/// child gone. Read under the root lock; another generation's guard never applies.
pub fn generation_in_use(generation: &Path) -> bool {
    generation_use_record(generation)
        .map_or(true, |record| exists(&record) && !owner_finished(&record))
}

/// Record a launched child's identity. A failure leaves the record launch-pending, which
/// guards the stage just the same.
pub(crate) fn record_launch(record: &Path, pid: u32) {
    if let Some(identity) = process_birth_identity(pid) {
        let _ = write_owner_state(
            record,
            StageState::Launched {
                child_pid: pid,
                child_created_at: identity.created_at,
            },
        );
    }
}
