//! Spawn-time grants and the run layout. Ports the spawn-time steps of
//! `spawn_cache_policy.py` (`sandbox_config_for_spawn`, the cache and PATH fill),
//! `sandbox_run_environment.py`, `sandbox_policy.prepare_sandbox_run_paths`, and
//! `cargo_target.py`, plus the nextest and project write grants.

use super::{
    PolicyInputs,
    paths::{dedupe, expand_user, resolve_nonstrict, text},
    safe_component,
};
use crate::node_commands::{Sandbox, SandboxBackend};
use anyhow::{Result, anyhow, bail};
use gobby_core::project_metadata;
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

const UV_CACHE_DIR: &str = "UV_CACHE_DIR";
const CARGO_HOME: &str = "CARGO_HOME";
const CARGO_TARGET_DIR: &str = "CARGO_TARGET_DIR";
const PATH: &str = "PATH";
const SESSION_ENV: &str = "GOBBY_SESSION_ID";
/// The shared sandbox cache folder that holds the run's Zig package mirror.
pub(super) const ZIG_CACHE: &str = "zig-packages";

/// `SANDBOX_CACHE_POLICY`: each toolchain cache variable and its `<tmp>/gobby/` directory.
const SANDBOX_CACHE_POLICY: &[(&str, &str)] = &[
    ("GOCACHE", "go-cache"),
    ("GOMODCACHE", "go-mod-cache"),
    ("npm_config_cache", "npm-cache"),
    ("YARN_CACHE_FOLDER", "yarn-cache"),
    ("PNPM_HOME", "pnpm-home"),
    ("PIP_CACHE_DIR", "pip-cache"),
    ("GRADLE_USER_HOME", "gradle-home"),
    ("COURSIER_CACHE", "coursier-cache"),
    ("NUGET_PACKAGES", "nuget-packages"),
    ("COMPOSER_CACHE_DIR", "composer-cache"),
    ("PUB_CACHE", "pub-cache"),
    ("GEM_HOME", "gem-home"),
    ("BUNDLE_PATH", "bundle-path"),
    ("HEX_HOME", "hex-home"),
    ("MIX_HOME", "mix-home"),
];

/// `RUN_CACHE_ENV_VARS`: each points into the run's cache directory.
const RUN_CACHE_ENV_VARS: &[&str] = &[
    "UV_CACHE_DIR",
    "GOCACHE",
    "GOMODCACHE",
    "npm_config_cache",
    "YARN_CACHE_FOLDER",
    "PNPM_HOME",
    "PIP_CACHE_DIR",
    "GRADLE_USER_HOME",
    "COURSIER_CACHE",
    "NUGET_PACKAGES",
    "COMPOSER_CACHE_DIR",
    "PUB_CACHE",
    "GEM_HOME",
    "BUNDLE_PATH",
    "HEX_HOME",
    "MIX_HOME",
    "XDG_CACHE_HOME",
    "ZIG_GLOBAL_CACHE_DIR",
];

fn non_empty<'a>(env: &'a BTreeMap<String, String>, key: &str) -> Option<&'a str> {
    env.get(key)
        .map(String::as_str)
        .filter(|value| !value.is_empty())
}

/// The temp root Python reads from `TMPDIR`, falling back to `/tmp`.
fn temp_root(env: &BTreeMap<String, String>) -> PathBuf {
    PathBuf::from(non_empty(env, "TMPDIR").unwrap_or("/tmp"))
}

/// The spawn's session id. A spawn without one is refused: a fallback directory would be
/// shared by every such session.
fn session_of(env: &BTreeMap<String, String>) -> Result<String> {
    non_empty(env, SESSION_ENV)
        .map(str::to_string)
        .ok_or_else(|| {
            anyhow!("sandboxed spawn has no {SESSION_ENV}; refusing a shared cache directory")
        })
}

/// `get_agent_session_cache_dir`: `<tmp>/gobby/<dir>/<safe session>-<digest>`. A session id with
/// no safe characters is refused rather than mapped to a name every such session shares.
fn session_cache_dir(tmp: &Path, dir: &str, session: &str) -> Result<PathBuf> {
    let prefix = safe_component(session, 80, "");
    if prefix.is_empty() {
        bail!("Agent cache needs a session id with safe characters");
    }
    Ok(tmp
        .join("gobby")
        .join(dir)
        .join(format!("{prefix}-{}", super::hash16(session.as_bytes()))))
}

fn shared_cargo_home(gobby: &Path) -> PathBuf {
    gobby.join("cache").join("cargo-home")
}

/// `native_bin_dir`: the managed native-tool directory, from the daemon's own environment.
fn managed_tool_bin(inputs: &PolicyInputs) -> String {
    text(&gobby_core::installed_set::native_bin_dir_for(&inputs.home))
}

/// `merge_spawn_path`: keep the preferred entries, drop duplicates, and put the managed
/// tool bin ahead of other isolated `.gobby/bin` entries. The payload env is the only
/// PATH source; the daemon's PATH is not merged.
fn merge_spawn_path(preferred: Option<&str>, inputs: &PolicyInputs) -> String {
    let managed = managed_tool_bin(inputs);
    let mut entries = dedupe(
        preferred
            .unwrap_or_default()
            .split(':')
            .filter(|entry| !entry.is_empty())
            .map(str::to_string),
    );
    entries.retain(|entry| *entry != managed);
    let isolated = |entry: &str| {
        let path = expand_user(entry, &inputs.home);
        path.file_name().is_some_and(|name| name == "bin")
            && path
                .parent()
                .and_then(Path::file_name)
                .is_some_and(|name| name == ".gobby")
    };
    let insert_at = entries.iter().take_while(|entry| isolated(entry)).count();
    entries.insert(insert_at, managed);
    entries.join(":")
}

/// `apply_spawn_cache_policy` and `_apply_sandbox_cache_policy`: fill each missing cache and PATH entry.
fn fill_spawn_env(env: &mut BTreeMap<String, String>, inputs: &PolicyInputs) -> Result<()> {
    let session = session_of(env)?;
    let tmp = temp_root(env);
    let defaults = [
        (
            UV_CACHE_DIR,
            text(&session_cache_dir(&tmp, "uv-cache", &session)?),
        ),
        (CARGO_HOME, text(&shared_cargo_home(&inputs.gobby_home))),
    ];
    for (name, value) in defaults {
        if env.get(name).is_none_or(String::is_empty) {
            env.insert(name.to_string(), value);
        }
    }
    let merged = merge_spawn_path(env.get(PATH).map(String::as_str), inputs);
    env.insert(PATH.to_string(), merged);
    for (name, dir) in SANDBOX_CACHE_POLICY {
        if env.get(*name).is_none_or(String::is_empty) {
            env.insert(
                name.to_string(),
                text(&session_cache_dir(&tmp, dir, &session)?),
            );
        }
    }
    Ok(())
}

/// `sandbox_write_paths`: the per-toolchain cache and hook inbox paths a sandboxed run writes. The
/// session uv cache is never granted, because unsandboxed agents install into it; the run's own uv
/// cache is granted with its writable directories. The spawn env's `CARGO_HOME` and
/// `CARGO_TARGET_DIR` belong to the unsandboxed trust domain, so neither is granted here; the run's
/// own cargo home and target are granted by `run_grants`.
fn sandbox_write_paths(env: &BTreeMap<String, String>, inputs: &PolicyInputs) -> Vec<String> {
    let mut paths: Vec<String> = SANDBOX_CACHE_POLICY
        .iter()
        .map(|(name, _)| env.get(*name).cloned().unwrap_or_default())
        .collect();
    paths.push(text(
        &inputs.home.join(".gobby").join("hooks").join("inbox"),
    ));
    dedupe(paths)
}

/// `get_project_sandbox_config(root).extra_write_paths`: the checkout's declared write
/// roots, each resolved and required to be a strict descendant of the checkout.
pub(super) fn project_write_paths(root: &Path) -> Result<Vec<String>> {
    let metadata = project_metadata::read(root, project_metadata::MAX_LOCK_WAIT)
        .map_err(|refusal| anyhow!("project metadata of {} refused: {refusal:?}", text(root)))?;
    let Some(section) = metadata.as_ref().and_then(|data| data.get("sandbox")) else {
        return Ok(Vec::new());
    };
    let invalid = || {
        anyhow!(
            "Invalid project sandbox entry '<sandbox section>' for project root {:?}: \
             sandbox must be an object containing only extra_write_paths as a list of strings",
            text(root)
        )
    };
    let object = section.as_object().ok_or_else(invalid)?;
    if object.keys().any(|key| key != "extra_write_paths") {
        return Err(invalid());
    }
    let entries: Vec<String> = match object.get("extra_write_paths") {
        None => Vec::new(),
        Some(list) => list
            .as_array()
            .ok_or_else(invalid)?
            .iter()
            .map(|entry| entry.as_str().map(str::to_string).ok_or_else(invalid))
            .collect::<Result<_>>()?,
    };
    let project = resolve_nonstrict(root);
    let mut resolved = Vec::new();
    for entry in entries {
        let candidate = PathBuf::from(&entry);
        let candidate = if candidate.is_absolute() {
            candidate
        } else {
            project.join(candidate)
        };
        let path = resolve_nonstrict(&candidate);
        if path == project || !path.starts_with(&project) {
            bail!(
                "Invalid project sandbox extra_write_paths entry {entry:?} for project root {:?}: \
                 resolved path {:?}; entries must resolve to a strict descendant of the project root",
                text(&project),
                text(&path)
            );
        }
        resolved.push(text(&path));
    }
    Ok(dedupe(resolved))
}

/// The nextest store grant: added when the source checkout declares `<checkout>/.nextest`.
pub(super) fn grant_declared_nextest(config: &mut Sandbox, source_root: &Path, project: &[String]) {
    let store = text(&resolve_nonstrict(source_root).join(".nextest"));
    if project.contains(&store) && !config.extra_write_paths.contains(&store) {
        config.extra_write_paths.push(store);
    }
}

/// `ensure_agent_cargo_target_dir`: the unsandboxed agent target for this checkout.
pub(super) fn agent_cargo_target_dir(inputs: &PolicyInputs) -> String {
    let project_root = inputs
        .build_root
        .join("cargo-target-v2")
        .join(safe_component(&inputs.project_id, 80, "unknown-project"));
    let checkout = super::checkout_component(&inputs.workspace);
    text(&project_root.join(format!("{checkout}-agent")))
}

/// What a native launch gets for its builds: the run tmp as a Unix socket root where
/// `srt_runtime.py` grants it (srt on darwin with the socket grant, #21752), and the Cargo
/// variables.
pub(super) fn native_cargo_grants(
    inputs: &PolicyInputs,
    layout: &RunLayout,
) -> (Option<String>, BTreeMap<String, String>) {
    let socket_root = grants_run_sockets(inputs).then(|| text(&resolve_nonstrict(&layout.tmp)));
    (socket_root, cargo_environment())
}

fn grants_run_sockets(inputs: &PolicyInputs) -> bool {
    inputs.allow_run_unix_sockets
        && inputs.sandbox.backend == SandboxBackend::Srt
        && inputs.platform == "darwin"
}

/// Mirrors `cargo_environment.cargo_environment`: agent builds are plain incremental builds,
/// so a launch sets only the job limit. The provider env removes the wrapper and
/// incremental keys at exec.
pub(super) fn cargo_environment() -> BTreeMap<String, String> {
    BTreeMap::from([("CARGO_BUILD_JOBS".to_string(), "4".to_string())])
}

/// The seat's workspace grant: `agent_workspaces.py::spawn_workspace_write_paths`, added
/// right after the nextest grant so the order matches the Python chain.
pub(super) fn grant_workspace_folders(
    config: &mut Sandbox,
    inputs: &PolicyInputs,
) -> Result<super::workspace_scope::WorkspaceScope> {
    let scope = super::workspace_scope::WorkspaceScope::resolve(inputs)?;
    // Validate the whole scope before creating Linux bind targets.
    for folder in &scope.writes {
        fs::create_dir_all(folder)?;
    }
    config.extra_write_paths.retain(|path| {
        let expanded = expand_user(path, &inputs.home);
        let absolute = if expanded.is_absolute() {
            expanded
        } else {
            inputs.workspace.join(expanded)
        };
        !resolve_nonstrict(&absolute).starts_with(&scope.root)
    });
    config
        .extra_write_paths
        .extend(scope.writes.iter().map(|path| text(path)));
    Ok(scope)
}

/// `sandbox_config_for_spawn`: fill the spawn caches and PATH, then grant the project
/// roots, the cache paths, the Cargo target, and the hook inbox, and force registries on.
pub(super) fn spawn_grants(
    mut config: Sandbox,
    project: &[String],
    env: &mut BTreeMap<String, String>,
    inputs: &PolicyInputs,
) -> Result<Sandbox> {
    fill_spawn_env(env, inputs)?;
    let mut extra = config.extra_write_paths.clone();
    for path in project
        .iter()
        .cloned()
        .chain(sandbox_write_paths(env, inputs))
    {
        if !path.is_empty() && !extra.contains(&path) {
            extra.push(path);
        }
    }
    config.extra_write_paths = extra;
    config.allow_package_registries = true;
    Ok(config)
}

/// Mirror Python's launch filter: run-local caches replace the spawn env's grants.
pub(super) fn retained_launch_write_paths(
    grants: Vec<String>,
    env: &BTreeMap<String, String>,
    inputs: &PolicyInputs,
) -> Vec<String> {
    let superseded = super::paths::canonical_paths(
        RUN_CACHE_ENV_VARS
            .iter()
            .copied()
            .chain([CARGO_HOME, CARGO_TARGET_DIR])
            .filter_map(|name| non_empty(env, name)),
        Some(&inputs.workspace),
        &inputs.home,
    );
    grants
        .into_iter()
        .filter(|path| {
            !super::paths::canonical_paths([path], Some(&inputs.workspace), &inputs.home)
                .iter()
                .any(|canonical| superseded.contains(canonical))
        })
        .collect()
}

/// `sandbox_policy.py::secure_policy_directory`: the per-run policy directory.
fn secure_policy_directory(gobby: &Path, run_id: &str) -> Result<PathBuf> {
    let safe: String = run_id
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    if safe.is_empty() {
        bail!("agent run ID has no safe policy-directory characters");
    }
    Ok(gobby.join("run").join("sandbox").join(safe))
}

/// `prepare_short_run_tmp`: the run's short temporary directory outside the Gobby home, so its
/// Unix socket paths stay within the length limit. The run root registers it, so a later layout
/// uses the same one and the reaper removes it.
fn prepare_short_run_tmp(root: &Path) -> Result<PathBuf> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(root)?;
    if let Some(path) = super::reaper::registered_run_tmp(root)? {
        // The reaper check above refused anything but this user's real directory here.
        if !path.exists() {
            fs::DirBuilder::new().mode(0o700).create(&path)?;
        }
        return Ok(path);
    }
    let path = tempfile::Builder::new()
        .prefix("gobby-")
        .rand_bytes(8)
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(std::env::temp_dir().canonicalize()?)?
        .keep();
    let registered = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(root.join(super::reaper::RUN_TMP_REGISTRATION))
        .and_then(|mut file| file.write_all(text(&path).as_bytes()));
    if let Err(error) = registered {
        // Only the empty directory made above goes.
        let _ = fs::remove_dir(&path);
        return Err(anyhow!("register the run temp directory: {error}"));
    }
    Ok(path)
}

/// `sandbox_cache_path`: refuse a cache path reached through a link, because a run
/// could plant one for the next run's grant to follow.
fn check_cache_path(shared: &Path, path: &Path) -> Result<()> {
    let cache_root = shared.parent().unwrap_or(shared);
    let relative = path.strip_prefix(cache_root).unwrap_or(path);
    let expected = resolve_nonstrict(cache_root).join(relative);
    if resolve_nonstrict(path) != expected {
        bail!(
            "Sandbox cache path {} resolves outside the sandbox cache {}; remove it",
            path.display(),
            shared.display()
        );
    }
    Ok(())
}

/// `SandboxRunPaths`: one run's root, its writable siblings, and its cache layout.
#[derive(Debug, Clone)]
pub(super) struct RunLayout {
    pub root: PathBuf,
    pub tmp: PathBuf,
    pub hooks: PathBuf,
    pub logs: PathBuf,
    pub cache: PathBuf,
    pub shared_cache: PathBuf,
    /// The build root's `sandbox` folder. `cargo_target` must resolve under it.
    pub build_sandbox: PathBuf,
    pub cargo_target: PathBuf,
    /// The run's `LIBGHOSTTY_VT_ZIG_SYSTEM_DIR`, set once the Zig mirror is complete.
    pub zig_system_dir: Option<PathBuf>,
}

impl RunLayout {
    /// The four writable run directories, in the oracle's order.
    pub(super) fn writable(&self) -> [PathBuf; 4] {
        [
            self.tmp.clone(),
            self.hooks.clone(),
            self.logs.clone(),
            self.cache.clone(),
        ]
    }

    pub(super) fn cargo_home(&self) -> PathBuf {
        self.shared_cache.join("cargo-home")
    }

    /// `SandboxRunPaths.environment`. The Cargo job key comes from
    /// [`cargo_environment`] and is merged over these values by the caller.
    pub(super) fn environment(&self, provider: &str) -> BTreeMap<String, String> {
        let mut values: BTreeMap<String, String> = RUN_CACHE_ENV_VARS
            .iter()
            .map(|name| {
                let dir = name.replace('_', "-").to_lowercase();
                (name.to_string(), text(&self.cache.join(dir)))
            })
            .collect();
        values.insert(CARGO_HOME.to_string(), text(&self.cargo_home()));
        values.insert(CARGO_TARGET_DIR.to_string(), text(&self.cargo_target));
        // uv uses the checkout's seeded .venv; empty also clears an inherited value.
        values.insert("UV_PROJECT_ENVIRONMENT".to_string(), String::new());
        values.insert("ZDOTDIR".to_string(), text(&self.root.join("assets")));
        values.insert("TMPDIR".to_string(), text(&self.tmp));
        if provider == "claude" {
            values.insert("CLAUDE_CODE_TMPDIR".to_string(), text(&self.tmp));
        }
        values.insert("TMPPREFIX".to_string(), text(&self.tmp.join("zsh")));
        values.insert("GOBBY_LOG_DIR".to_string(), text(&self.logs));
        values.insert("OCR_NO_UPDATE".to_string(), "1".to_string());
        if let Some(dir) = &self.zig_system_dir {
            values.insert("LIBGHOSTTY_VT_ZIG_SYSTEM_DIR".to_string(), text(dir));
        }
        values
    }
}

/// Validate the build root against this node's own filesystem.
///
/// The hub's validator cannot see this machine's volumes or links, so the node refuses a root
/// that is not absolute, is missing (an unmounted volume must never be recreated on the boot
/// disk), is a symbolic link, or is not spelled canonically. Only the default, this node's own
/// Gobby cache, is created when missing, as in Python. The canonical path is returned.
fn node_build_root(raw: &Path, gobby_home: &Path) -> Result<PathBuf> {
    if !raw.is_absolute() {
        bail!(
            "Agent build root {} is not absolute; the hub sends the canonical configured root",
            raw.display()
        );
    }
    if raw == gobby_home.join("cache")
        && let Err(error) = fs::create_dir(raw)
        && error.kind() != std::io::ErrorKind::AlreadyExists
    {
        return Err(anyhow!(
            "create agent build root {}: {error}",
            raw.display()
        ));
    }
    let meta = match fs::symlink_metadata(raw) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => bail!(
            "Agent build root {} is missing on this node; its volume may be unmounted, and the node will not create it",
            raw.display()
        ),
        Err(error) => {
            return Err(anyhow!("stat agent build root {}: {error}", raw.display()));
        }
    };
    if meta.file_type().is_symlink() {
        bail!(
            "Agent build root {} is a symbolic link; the node refuses to follow it",
            raw.display()
        );
    }
    if !meta.is_dir() {
        bail!("Agent build root {} is not a directory", raw.display());
    }
    let canonical = raw
        .canonicalize()
        .map_err(|error| anyhow!("resolve agent build root {}: {error}", raw.display()))?;
    if canonical != raw {
        bail!(
            "Agent build root {} is not canonical on this node; it resolves to {}",
            raw.display(),
            canonical.display()
        );
    }
    Ok(canonical)
}

/// `prepare_sandbox_run_paths`: the run root, its subdirectories, and the shared and
/// per-checkout Cargo targets. The caller creates the directories. Two side effects: what
/// an earlier run with the same id left for the exec grace is removed first, without
/// following links, so the run lays out over nothing kept (Python has no grace; launch files
/// written after the mark stay); and the pre-commit prewarm.
pub(super) fn run_layout(
    inputs: &PolicyInputs,
    env: &BTreeMap<String, String>,
) -> Result<RunLayout> {
    let gobby = inputs.gobby_home.as_path();
    let build_root = node_build_root(&inputs.build_root, gobby)?;
    let managed = resolve_nonstrict(&gobby.join("runtime").join("managed-executions"));
    let bootstrap_root = non_empty(env, "GOBBY_MANAGED_EXECUTION_BOOTSTRAP")
        .map(|raw| resolve_nonstrict(Path::new(raw)))
        .and_then(|bootstrap| {
            let parent = bootstrap.parent()?.to_path_buf();
            parent.starts_with(&managed).then_some(parent)
        });
    let root = match bootstrap_root {
        Some(root) => root,
        None => secure_policy_directory(gobby, &inputs.run_id)?,
    };
    super::reaper::remove_kept_root(&root)?;
    let shared_cache = gobby.join("cache").join("sandbox");
    let build_sandbox = build_root.join("sandbox");
    let cargo_target = build_sandbox
        .join("cargo-target")
        .join(super::checkout_component(&inputs.workspace));
    check_cache_path(&shared_cache, &shared_cache.join("cargo-home"))?;
    check_cache_path(&build_sandbox, &cargo_target)?;
    check_cache_path(&shared_cache, &shared_cache.join(ZIG_CACHE))?;
    let srt_on_linux = inputs.sandbox.backend == SandboxBackend::Srt && inputs.platform == "linux";
    let tmp = if grants_run_sockets(inputs) || srt_on_linux {
        prepare_short_run_tmp(&root)?
    } else {
        root.join("tmp")
    };
    Ok(RunLayout {
        root: root.clone(),
        tmp,
        hooks: root.join("hooks"),
        logs: root.join("logs"),
        cache: root.join("cache"),
        shared_cache,
        build_sandbox,
        cargo_target,
        zig_system_dir: None,
    })
}

/// Re-checks the cargo grants once `compile_policy` has rendered them, so a link
/// swapped in during compilation is refused as one present at layout time would be.
pub(super) fn recheck_cache_grants(layout: &RunLayout, write_paths: &[String]) -> Result<()> {
    for (shared, path) in [
        (&layout.shared_cache, layout.cargo_home()),
        (&layout.build_sandbox, layout.cargo_target.clone()),
    ] {
        check_cache_path(shared, &path)?;
        if !write_paths.contains(&text(&resolve_nonstrict(&path))) {
            bail!(
                "Sandbox cache grant {} resolved outside the sandbox cache",
                path.display()
            );
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "caches/tests.rs"]
mod tests;
