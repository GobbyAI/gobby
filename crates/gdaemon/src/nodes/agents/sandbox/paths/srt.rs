//! Grants and host probes for an SRT launch.

use super::super::{PolicyInputs, tables};
use super::{
    Resolver, absolute_path, assert_sensitive_path_contract, credential_roots, dedupe, deny_paths,
    expand_user, non_empty, private_srt_socket_roots, resolve_nonstrict, sensitive_roots, text,
};
use crate::node_commands::Sandbox;
use crate::nodes::agents::provider_env::endpoint_variables;
use anyhow::{Context, Result, bail};
use gobby_core::git_child::{GitExit, run_git};
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    iter::once,
    os::unix::fs::PermissionsExt,
    path::{Component, Path, PathBuf},
    time::Duration,
};

/// A credential env var the sandbox masks for one provider's API hosts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::nodes::agents::sandbox) struct CredentialEnv {
    pub name: String,
    pub inject_hosts: Vec<String>,
}

/// The resolved grant lists that `settings::render` turns into SRT settings.
#[derive(Debug, Clone, Default)]
pub(in crate::nodes::agents::sandbox) struct ResolvedPaths {
    pub read_paths: Vec<String>,
    pub write_paths: Vec<String>,
    pub deny_read_paths: Vec<String>,
    pub deny_write_paths: Vec<String>,
    pub literal_deny_write_paths: Vec<String>,
    pub allowed_domains: Vec<String>,
    pub denied_domains: Vec<String>,
    pub allow_unix_sockets: Vec<String>,
    pub credential_env_vars: Vec<CredentialEnv>,
    pub provider: String,
}

/// RTK's narrow grants; both lists are empty when RTK is absent.
#[derive(Debug, Default)]
pub(in crate::nodes::agents::sandbox) struct RtkGrants {
    pub read: Vec<PathBuf>,
    pub write: Vec<PathBuf>,
}

fn dedupe_paths(items: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for item in items {
        if !out.contains(&item) {
            out.push(item);
        }
    }
    out
}

/// `canonical_path`: an absolute, symlink-resolved policy path.
fn canonical_pathbuf(raw: &str, base: Option<&Path>, home: &Path) -> PathBuf {
    resolve_nonstrict(&absolute_path(raw, base, home))
}

/// `canonical_paths`: canonicalize and de-duplicate, preserving order.
pub(in crate::nodes::agents::sandbox) fn canonical_paths<S: AsRef<str>>(
    raws: impl IntoIterator<Item = S>,
    base: Option<&Path>,
    home: &Path,
) -> Vec<String> {
    let mut resolver = Resolver::default();
    dedupe(
        raws.into_iter()
            .map(|raw| text(&resolver.resolve(&absolute_path(raw.as_ref(), base, home)))),
    )
}

/// `_existing_home_roots`-style filter applied to home-relative roots.
fn existing_home_roots(roots: &[&str], home: &Path) -> Vec<String> {
    canonical_paths(
        roots
            .iter()
            .map(|root| home.join(root))
            .filter(|path| path.exists())
            .map(|path| text(&path)),
        None,
        home,
    )
}

/// `sensitive_write_roots`: credential and daemon-state roots no write grant may override.
pub(super) fn sensitive_write_roots(
    gobby: &Path,
    home: &Path,
    env: &BTreeMap<String, String>,
    hub: &[PathBuf],
    operator_bootstrap: Option<&Path>,
) -> Vec<String> {
    let mut roots = vec![
        home.join(".ssh"),
        home.join(".aws"),
        home.join(".gnupg"),
        home.join(".kube"),
        home.join(".config").join("gcloud"),
    ];
    roots.extend(credential_roots(gobby, hub, operator_bootstrap));
    roots.extend(private_srt_socket_roots(gobby, env));
    deny_paths(roots.iter().map(|root| text(root)), None, home)
}

/// `credential_read_roots`: user and every provider's credentials, denied for all providers.
pub(in crate::nodes::agents::sandbox) fn credential_read_roots(home: &Path) -> Vec<String> {
    let paths = tables::USER_CREDENTIAL_READ_PATHS
        .iter()
        .copied()
        .chain(
            tables::AUTH_PATHS
                .iter()
                .flat_map(|(_, paths)| paths.iter().copied()),
        )
        .chain(
            tables::AUTH_READ_ONLY_PATHS
                .iter()
                .flat_map(|(_, paths)| paths.iter().copied()),
        );
    deny_paths(paths, None, home)
}

/// `provider_credential_read_exceptions`: the active provider's declared necessities.
pub(in crate::nodes::agents::sandbox) fn provider_credential_read_exceptions(
    provider: &str,
    home: &Path,
) -> Vec<String> {
    canonical_paths(
        tables::lookup(tables::AUTH_PATHS, provider)
            .iter()
            .chain(tables::lookup(tables::AUTH_READ_ONLY_PATHS, provider))
            .copied(),
        None,
        home,
    )
}

/// `gcode_runtime_write_exceptions`: renewal writes inside this workspace's gcode home.
fn gcode_runtime_write_exceptions(workspace: &Path, gobby: &Path, home: &Path) -> Vec<String> {
    let digest = super::super::gcode_runtime_digest(workspace);
    canonical_paths(
        [text(&gobby.join("gcode-runtime").join(digest))],
        None,
        home,
    )
}

/// `provider_write_exceptions`: provider-owned state roots the CLI writes at runtime.
fn provider_write_exceptions(provider: &str, home: &Path) -> Vec<String> {
    if provider == "grok" {
        return canonical_paths(
            tables::GROK_RUNTIME_DIRECTORIES
                .iter()
                .map(|name| format!("~/.grok/{name}")),
            None,
            home,
        );
    }
    canonical_paths(tables::lookup(tables::AUTH_PATHS, provider), None, home)
}

/// `_nearest_package_root`: the first package.json among the executable's two nearest parents.
fn nearest_package_root(target: &Path, home: &Path) -> Option<PathBuf> {
    let home = resolve_nonstrict(home);
    for parent in target.ancestors().skip(1).take(2) {
        if parent == home {
            break;
        }
        if parent.join("package.json").is_file() {
            return Some(parent.to_path_buf());
        }
    }
    None
}

/// `shutil.which` over an explicit search path: the first executable regular file.
pub(in crate::nodes::agents::sandbox) fn which(
    name: &str,
    search: Option<&str>,
) -> Option<PathBuf> {
    search?
        .split(':')
        .filter(|dir| !dir.is_empty())
        .map(|dir| Path::new(dir).join(name))
        .find(|candidate| {
            candidate
                .metadata()
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        })
}

/// `provider_read_exceptions`: auth and config roots plus the provider and node executables.
fn provider_read_exceptions(
    provider: &str,
    env: &BTreeMap<String, String>,
    provider_executable: Option<&Path>,
    home: &Path,
) -> Vec<String> {
    let mut paths: Vec<String> = Vec::new();
    paths.extend(
        tables::lookup(tables::AUTH_PATHS, provider)
            .iter()
            .map(|path| path.to_string()),
    );
    paths.extend(
        tables::lookup(tables::AUTH_READ_ONLY_PATHS, provider)
            .iter()
            .map(|path| path.to_string()),
    );
    paths.push("~/.gitconfig".to_string());
    paths.push("~/.config/git".to_string());

    let search = env.get("PATH").map(String::as_str);
    let provider_exe = provider_executable
        .filter(|path| !path.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .or_else(|| which(provider, search));
    for executable in [provider_exe, which("node", search)].into_iter().flatten() {
        let absolute = std::path::absolute(expand_user(&text(&executable), home))
            .unwrap_or_else(|_| executable.clone());
        paths.push(text(&absolute));
        let target = resolve_nonstrict(&absolute);
        paths.push(text(&target));
        if let Some(root) = nearest_package_root(&target, home) {
            paths.push(text(&root));
        }
    }
    canonical_paths(paths, None, home)
}

/// `gobby_read_exceptions`: Gobby state, runtime, prompt, and uv resources agents need.
fn gobby_read_exceptions(env: &BTreeMap<String, String>, home: &Path) -> Vec<String> {
    let mut paths = vec![
        home.join(".cache").join("uv"),
        home.join("Library").join("Caches").join("uv"),
    ];
    for key in [
        "GOBBY_CODE_INDEX_RUNTIME_HOME",
        "GOBBY_MANAGED_EXECUTION_BOOTSTRAP",
        "GOBBY_PROMPT_FILE",
    ] {
        if let Some(value) = non_empty(env, key) {
            paths.push(PathBuf::from(value));
        }
    }
    if let Some(uv) = which("uv", env.get("PATH").map(String::as_str)) {
        let absolute = std::path::absolute(&uv).unwrap_or_else(|_| uv.clone());
        paths.push(resolve_nonstrict(&absolute));
        paths.push(absolute);
    }
    paths.push(home.join(".local").join("share").join("uv"));
    canonical_paths(paths.iter().map(|path| text(path)), None, home)
}

/// `toolchain_read_roots`: existing compiler, SDK, package, and shared-cache roots.
fn toolchain_read_roots(home: &Path) -> Vec<String> {
    existing_home_roots(
        &[
            tables::TOOLCHAIN_READ_ROOTS,
            tables::TOOLCHAIN_SHARED_READ_ROOTS,
        ]
        .concat(),
        home,
    )
}

/// `toolchain_credential_paths`: registry credentials nested inside granted toolchain roots.
fn toolchain_credential_paths(home: &Path) -> Vec<String> {
    canonical_paths(
        tables::TOOLCHAIN_CREDENTIAL_PATHS
            .iter()
            .map(|path| text(&home.join(path))),
        None,
        home,
    )
}

/// `provider_control_write_paths`: host and inherited control files, including alternate homes.
fn provider_control_write_paths(
    workspace: &Path,
    env: &BTreeMap<String, String>,
    explicit: &BTreeMap<String, String>,
    extra_roots: &[PathBuf],
    home: &Path,
) -> Vec<String> {
    let mut paths = vec![text(&home.join(".claude.json"))];
    let mut auth_files: Vec<PathBuf> = Vec::new();
    for configured in [env, explicit]
        .into_iter()
        .filter_map(|values| non_empty(values, "GROK_AUTH_PATH"))
    {
        let auth = resolve_nonstrict(&expand_user(configured, home));
        auth_files.push(auth.with_file_name("auth.json.lock"));
        auth_files.push(auth);
    }

    let mut control_roots: Vec<PathBuf> = Vec::new();
    for extra in extra_roots {
        // File and glob grants are not configuration directories: stop at the first
        // magic component and, for a file, climb to its directory.
        let components: Vec<Component<'_>> = extra.components().collect();
        let mut extra = match components.iter().position(|component| {
            component
                .as_os_str()
                .to_string_lossy()
                .contains(['*', '?', '['])
        }) {
            Some(index) => components[..index].iter().collect::<PathBuf>(),
            None => extra.clone(),
        };
        if extra.is_file() || auth_files.contains(&resolve_nonstrict(&extra)) {
            extra = extra.parent().map_or(extra.clone(), Path::to_path_buf);
        }
        control_roots.push(extra.clone());
        control_roots.extend(extra.ancestors().skip(1).map(Path::to_path_buf));
    }

    let roots = dedupe_paths(
        [home.to_path_buf(), workspace.to_path_buf()]
            .into_iter()
            .chain(workspace.ancestors().skip(1).map(Path::to_path_buf))
            .chain(control_roots),
    );
    for root in &roots {
        paths.push(text(&root.join(".mcp.json")));
        for (directory, controls) in tables::PROVIDER_CONTROLS {
            paths.extend(
                controls
                    .iter()
                    .map(|name| text(&root.join(directory).join(name))),
            );
        }
    }

    for values in [env, explicit] {
        for (variable, directory) in tables::CONFIG_HOME_ENV {
            if let Some(configured) = non_empty(values, variable) {
                let root = expand_user(configured, home);
                for name in tables::lookup(tables::PROVIDER_CONTROLS, directory) {
                    paths.push(text(&root.join(name)));
                }
                if *variable == "CLAUDE_CONFIG_DIR" {
                    paths.push(text(&root.join(".claude.json")));
                }
            }
        }
        if let Some(configured) = non_empty(values, "GOBBY_DROID_HOOKS_FILE") {
            paths.push(configured.to_string());
        }
        if let Some(configured) = non_empty(values, "GOBBY_HOOKS_DIR") {
            paths.push(text(&expand_user(configured, home).join("hooks.json")));
        }
    }
    dedupe(paths)
}

/// `allowed_domains`: provider, operator, endpoint, Git, registry, and loopback domains.
fn allowed_domains(config: &Sandbox, provider: &str, endpoint: Option<&str>) -> Vec<String> {
    let mut domains: Vec<String> = tables::provider_domains(provider)
        .iter()
        .chain(tables::provider_auth_domains(provider))
        .map(|domain| domain.to_string())
        .collect();
    domains.extend(config.allowed_domains.iter().cloned());
    domains.extend(endpoint.map(str::to_owned));
    if config.allow_git_network {
        domains.extend(tables::GIT_DOMAINS.iter().map(|domain| domain.to_string()));
    }
    if config.allow_package_registries {
        domains.extend(
            tables::PACKAGE_REGISTRY_DOMAINS
                .iter()
                .map(|domain| domain.to_string()),
        );
    }
    domains.extend(["localhost", "127.0.0.1"].map(String::from));
    dedupe(
        domains
            .into_iter()
            .filter(|domain| !domain.is_empty())
            .map(|domain| domain.to_lowercase()),
    )
}

/// `credential_env_vars` filtered to the names the run environment actually carries. The key of
/// the run's endpoint goes only to that host, and every other key only to the provider's hosts.
fn credential_env_vars(
    provider: &str,
    env: &BTreeMap<String, String>,
    endpoint: Option<&str>,
) -> Vec<CredentialEnv> {
    let endpoint_key = endpoint_variables(provider).map(|(_, key)| key);
    tables::credential_env(provider)
        .iter()
        .filter(|name| env.contains_key(**name))
        .map(|name| CredentialEnv {
            name: name.to_string(),
            inject_hosts: match endpoint {
                Some(host) if endpoint_key == Some(*name) => vec![host.to_lowercase()],
                _ => tables::provider_domains(provider)
                    .iter()
                    .map(|host| host.to_string())
                    .collect(),
            },
        })
        .collect()
}

/// `gobby_home/run`'s counterpart for RTK: resolve `rtk` binaries and state directories.
fn rtk_platform_paths(
    env: &BTreeMap<String, String>,
    home: &Path,
) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
    let (config_root, data_root) = if cfg!(target_os = "macos") {
        let root = home.join("Library").join("Application Support");
        (root.clone(), root)
    } else {
        (
            env.get("XDG_CONFIG_HOME")
                .map_or_else(|| home.join(".config"), PathBuf::from),
            env.get("XDG_DATA_HOME")
                .map_or_else(|| home.join(".local").join("share"), PathBuf::from),
        )
    };
    let config_dir = config_root.join("rtk");
    let data_dir = data_root.join("rtk");
    let mut database = env
        .get("RTK_DB_PATH")
        .map_or_else(|| data_dir.join("history.db"), PathBuf::from);
    let mut tee = env
        .get("RTK_TEE_DIR")
        .map_or_else(|| data_dir.join("tee"), PathBuf::from);

    let config_path = config_dir.join("config.toml");
    if config_path.is_file() {
        let config = fs::read_to_string(&config_path)
            .ok()
            .and_then(|raw| toml::from_str::<toml::Table>(&raw).ok())
            .unwrap_or_default();
        let section = |name: &str| {
            config
                .get(name)
                .and_then(toml::Value::as_table)
                .cloned()
                .unwrap_or_default()
        };
        if !env.contains_key("RTK_DB_PATH")
            && let Some(value) = section("tracking")
                .get("database_path")
                .and_then(toml::Value::as_str)
                .filter(|value| !value.is_empty())
        {
            database = expand_user(value, home);
        }
        if !env.contains_key("RTK_TEE_DIR")
            && let Some(value) = section("tee")
                .get("directory")
                .and_then(toml::Value::as_str)
                .filter(|value| !value.is_empty())
        {
            tee = expand_user(value, home);
        }
    }
    (config_dir, data_dir, database, tee)
}

/// `rtk_candidates`: the explicit override, Gobby's managed binary, and `PATH`'s `rtk`.
fn rtk_candidates(env: &BTreeMap<String, String>, home: &Path) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(explicit) = non_empty(env, "GOBBY_RTK_BIN") {
        candidates.push(PathBuf::from(explicit));
    }
    candidates.push(home.join(".gobby").join("bin").join("rtk"));
    if let Some(found) = which("rtk", env.get("PATH").map(String::as_str)) {
        candidates.push(found);
    }
    let mut seen = HashSet::new();
    candidates
        .into_iter()
        .filter(|candidate| seen.insert(text(&expand_user(&text(candidate), home))))
        .collect()
}

/// `integrations/rtk.py::sandbox_paths`: grants only when RTK's state or binary exists.
fn rtk_sandbox_paths(env: &BTreeMap<String, String>, home: &Path) -> RtkGrants {
    let (config_dir, data_dir, database, tee) = rtk_platform_paths(env, home);
    let binaries: Vec<PathBuf> = rtk_candidates(env, home)
        .iter()
        .map(|candidate| expand_user(&text(candidate), home))
        .filter(|candidate| candidate.is_file())
        .map(|candidate| resolve_nonstrict(&candidate))
        .collect();
    let has_state = config_dir.exists() || data_dir.exists();
    if !has_state && binaries.is_empty() {
        return RtkGrants::default();
    }
    let database_dir = database
        .parent()
        .map_or_else(PathBuf::new, Path::to_path_buf);
    RtkGrants {
        read: dedupe_paths(binaries.into_iter().chain([config_dir, data_dir.clone()])),
        write: dedupe_paths([data_dir, database_dir, tee]),
    }
}

#[derive(Default)]
struct GitMetadataPaths {
    writable: Vec<String>,
    protected: Vec<String>,
    future_worktree_patterns: Vec<String>,
}

fn git_metadata_paths(workspace: &Path, home: &Path, platform: &str) -> Result<GitMetadataPaths> {
    const WORKTREE_CONTROL_FILES: [&str; 3] = ["config.worktree", "commondir", "gitdir"];
    let output = run_git(
        workspace,
        &["rev-parse", "--git-dir", "--git-common-dir"].map(Into::into),
        None,
        Duration::from_secs(10),
    )
    .context("Failed to resolve Git metadata for sandbox")?;
    if !matches!(output.status, GitExit::Code(0)) {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        if stderr.to_lowercase().contains("not a git repository") {
            return Ok(GitMetadataPaths::default());
        }
        let detail = if stderr.is_empty() {
            format!("{:?}", output.status)
        } else {
            stderr
        };
        bail!("Failed to resolve Git metadata for sandbox: {detail}");
    }
    let stdout = std::str::from_utf8(&output.stdout).context("Git metadata paths are not UTF-8")?;
    let lines: Vec<_> = stdout.lines().collect();
    let [git_dir, common_dir] = lines.as_slice() else {
        bail!("Git returned an unexpected number of metadata paths");
    };
    if git_dir.is_empty() || common_dir.is_empty() {
        bail!("Git returned an empty metadata path");
    }
    let metadata_dir = |raw: &str| {
        let mut path = expand_user(raw, home);
        if !path.is_absolute() {
            path = workspace.join(path);
        }
        resolve_nonstrict(&path)
    };
    let git_dir = metadata_dir(git_dir);
    let common_dir = metadata_dir(common_dir);
    let mut protected: Vec<_> = ["config", "config.worktree", "hooks", "commondir"]
        .map(|name| common_dir.join(name))
        .into();
    let dot_git = workspace.join(".git");
    match fs::metadata(&dot_git) {
        Ok(metadata) if metadata.is_file() => protected.push(dot_git),
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("Failed to inspect workspace Git metadata"),
    }
    let mut worktree_dirs = vec![git_dir.clone()];
    let worktrees = common_dir.join("worktrees");
    match fs::read_dir(&worktrees) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry.context("Failed to list Git worktree metadata")?;
                if entry.file_type()?.is_dir() {
                    let path = entry.path();
                    if path.to_str().is_none() {
                        bail!("Git worktree metadata path is not UTF-8");
                    }
                    worktree_dirs.push(path);
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("Failed to read Git worktree metadata"),
    }
    worktree_dirs.sort();
    worktree_dirs.dedup();
    for dir in worktree_dirs {
        protected.extend(WORKTREE_CONTROL_FILES.map(|name| dir.join(name)));
    }
    // Darwin can enforce a wildcard against paths added after launch. Keep
    // the parent literal by using this form only when it has no glob syntax.
    let future_worktree_patterns = if platform == "darwin"
        && !text(&worktrees).contains(['*', '?', '[', ']', '{', '}', '\\'])
    {
        WORKTREE_CONTROL_FILES
            .map(|name| text(&worktrees.join("*").join(name)))
            .into()
    } else {
        Vec::new()
    };
    Ok(GitMetadataPaths {
        writable: dedupe([text(&git_dir), text(&common_dir)]),
        protected: deny_paths(protected.iter().map(|path| text(path)), None, home),
        future_worktree_patterns,
    })
}

/// `sandbox_policy.py::default_write_paths`: the workspace plus explicit write roots.
fn default_write_paths(config: &Sandbox, workspace: &Path, home: &Path) -> Vec<String> {
    canonical_paths(
        once(text(workspace)).chain(config.extra_write_paths.iter().cloned()),
        Some(workspace),
        home,
    )
}

/// `assert_credential_read_contract`: a read grant may not shadow a credential deny
/// unless it is a declared necessity.
pub(in crate::nodes::agents::sandbox) fn assert_credential_read_contract(
    read_paths: &[String],
    credential_roots: &[String],
    required: &[String],
    home: &Path,
) -> Result<()> {
    let required: Vec<PathBuf> = required.iter().map(PathBuf::from).collect();
    let mut safe_user_reads = vec![resolve_nonstrict(&home.join(".ssh")).join("known_hosts")];
    let keychain =
        resolve_nonstrict(&home.join("Library").join("Keychains")).join("login.keychain-db");
    if required.contains(&keychain) {
        safe_user_reads.push(keychain);
    }
    let user_roots: Vec<PathBuf> = tables::USER_CREDENTIAL_READ_PATHS
        .iter()
        .map(|path| resolve_nonstrict(&expand_user(path, home)))
        .collect();
    for raw_allowed in read_paths {
        let allowed = PathBuf::from(raw_allowed);
        let safe = safe_user_reads.contains(&allowed);
        for root in &user_roots {
            if (allowed.starts_with(root) || root.starts_with(&allowed)) && !safe {
                bail!(
                    "sandbox read grant shadows credential deny: {}",
                    allowed.display()
                );
            }
        }
        for raw_root in credential_roots {
            let root = PathBuf::from(raw_root);
            let needed = required.iter().any(|needed| allowed.starts_with(needed));
            if (allowed.starts_with(&root) || root.starts_with(&allowed)) && !safe && !needed {
                bail!(
                    "sandbox read grant shadows credential deny: {}",
                    allowed.display()
                );
            }
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn darwin_user_dirs() -> Result<[PathBuf; 2]> {
    fn location(key: libc::c_int) -> Result<PathBuf> {
        // SAFETY: confstr permits a null buffer when querying the required size.
        let length = unsafe { libc::confstr(key, std::ptr::null_mut(), 0) };
        if length == 0 {
            bail!("Darwin toolchain cache location unavailable for confstr {key}");
        }
        let mut buffer = vec![0_u8; length];
        // SAFETY: the buffer owns length writable bytes, as requested by confstr.
        let written = unsafe { libc::confstr(key, buffer.as_mut_ptr().cast(), buffer.len()) };
        if written == 0 || written > buffer.len() {
            bail!("Darwin toolchain cache location changed for confstr {key}");
        }
        buffer.truncate(written);
        Ok(PathBuf::from(
            std::ffi::CStr::from_bytes_with_nul(&buffer)?.to_str()?,
        ))
    }
    Ok([location(65537)?, location(65538)?])
}

#[cfg(not(target_os = "macos"))]
fn darwin_user_dirs() -> Result<[PathBuf; 2]> {
    bail!("Darwin toolchain directories require a Darwin host")
}

fn darwin_toolchain_write_paths(inputs: &PolicyInputs) -> Result<Vec<String>> {
    if inputs.platform != "darwin" {
        return Ok(Vec::new());
    }
    let roots = match &inputs.darwin_user_dirs {
        Some(roots) => roots.clone(),
        None => darwin_user_dirs()?,
    };
    // Josh approved only these two cache grants for #25295 on 2026-10-28.
    roots
        .iter()
        .zip(["xcrun_db-*", "com.apple.DeveloperTools"])
        .map(|(root, child)| {
            if !root.is_absolute() || root == Path::new("/") {
                bail!("invalid Darwin toolchain cache root");
            }
            Ok(text(&resolve_nonstrict(&root.join(child))))
        })
        .collect()
}

/// `compute_sandbox_paths`: the resolved grants for one `srt` run, from the
/// effective sandbox config and the run environment.
pub(in crate::nodes::agents::sandbox) fn compute(
    config: &Sandbox,
    inputs: &PolicyInputs,
    env: &BTreeMap<String, String>,
    workspace_scope: &super::super::workspace_scope::WorkspaceScope,
) -> Result<ResolvedPaths> {
    let home = inputs.home.as_path();
    let gobby = inputs.gobby_home.as_path();
    let hub = inputs.credential_authority_roots.as_slice();
    let operator_bootstrap = inputs.operator_bootstrap.as_deref();
    let provider = inputs.provider.as_str();
    let workspace = canonical_pathbuf(&text(&inputs.workspace), None, home);

    let provider_reads =
        provider_read_exceptions(provider, env, inputs.provider_executable.as_deref(), home);
    let credential_denies = credential_read_roots(home);
    let git_paths = git_metadata_paths(&workspace, home, &inputs.platform)?;
    let rtk = rtk_sandbox_paths(env, home);
    let write_paths = canonical_paths(
        default_write_paths(config, &workspace, home)
            .into_iter()
            .chain(darwin_toolchain_write_paths(inputs)?)
            .chain(git_paths.writable)
            .chain(gcode_runtime_write_exceptions(&workspace, gobby, home))
            .chain(provider_write_exceptions(provider, home))
            .chain(rtk.write.iter().map(|path| text(path))),
        None,
        home,
    );
    let read_paths = canonical_paths(
        once(text(&workspace))
            .chain(write_paths.iter().cloned())
            .chain(gobby_read_exceptions(env, home))
            .chain(rtk.read.iter().map(|path| text(path)))
            .chain(toolchain_read_roots(home))
            .chain(provider_reads)
            .chain(once("~/.ssh/known_hosts".to_string()))
            .chain(config.extra_read_paths.iter().cloned()),
        Some(&workspace),
        home,
    );
    let mut deny_read_paths = deny_paths(
        sensitive_roots(gobby, home, env, hub, operator_bootstrap)
            .into_iter()
            .chain(credential_denies.iter().cloned())
            .chain(toolchain_credential_paths(home))
            .chain(config.extra_deny_read_paths.iter().cloned()),
        Some(&workspace),
        home,
    );
    let control_roots: Vec<PathBuf> = config
        .extra_write_paths
        .iter()
        .map(|path| canonical_pathbuf(path, Some(&workspace), home))
        .collect();
    let deny_write_paths = deny_paths(
        sensitive_write_roots(gobby, home, env, hub, operator_bootstrap)
            .into_iter()
            .chain(provider_control_write_paths(
                &workspace,
                env,
                &inputs.explicit_provider_controls,
                &control_roots,
                home,
            ))
            .chain(toolchain_credential_paths(home))
            // Seats sharing this checkout run its .venv Python; only the pre-spawn seed writes it.
            .chain(std::iter::once(text(&workspace.join(".venv"))))
            .chain(git_paths.future_worktree_patterns)
            .chain(config.extra_deny_write_paths.iter().cloned()),
        Some(&workspace),
        home,
    );
    let allow_unix_sockets =
        canonical_paths(config.allow_unix_sockets.iter(), Some(&workspace), home);

    assert_sensitive_path_contract(
        &[
            read_paths.as_slice(),
            write_paths.as_slice(),
            allow_unix_sockets.as_slice(),
        ],
        gobby,
        home,
        env,
        hub,
        operator_bootstrap,
    )?;
    assert_credential_read_contract(
        &read_paths,
        &credential_denies,
        &provider_credential_read_exceptions(provider, home),
        home,
    )?;
    let read_paths = workspace_scope.restrict(read_paths, &write_paths)?;
    deny_read_paths = dedupe(
        deny_read_paths
            .into_iter()
            .chain(once(text(&workspace_scope.root))),
    );

    Ok(ResolvedPaths {
        read_paths,
        write_paths,
        deny_read_paths,
        deny_write_paths,
        literal_deny_write_paths: git_paths.protected,
        allowed_domains: allowed_domains(config, provider, inputs.endpoint_host.as_deref()),
        denied_domains: dedupe(
            config
                .denied_domains
                .iter()
                .filter(|domain| !domain.is_empty())
                .map(|domain| domain.to_lowercase()),
        ),
        allow_unix_sockets,
        credential_env_vars: credential_env_vars(provider, env, inputs.endpoint_host.as_deref()),
        provider: provider.to_string(),
    })
}
