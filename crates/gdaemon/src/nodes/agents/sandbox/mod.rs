//! Spawn-time SRT policy for node runs (plan 2.4). Ports the Python oracle's
//! spawn-time grants, run paths, `compute_sandbox_paths`, and `render_srt_settings`.
//! Each submodule owns one step; `resolve_srt_policy` runs them in oracle order.

#[cfg(unix)]
mod caches;
#[cfg(unix)]
mod cargo;
#[cfg(unix)]
pub mod chat;
pub mod external_roots;
#[cfg(unix)]
mod grant_glob;
#[cfg(unix)]
mod grok_home;
#[cfg(unix)]
mod monitor;
#[cfg(unix)]
pub use monitor::snapshot as monitor_snapshot;
#[cfg(unix)]
pub(crate) use monitor::started::{MONITORS, MONITORS_END};
mod operator_account;
mod paths;
#[cfg(unix)]
mod prewarm;
#[cfg(unix)]
mod ps_shim;
#[cfg(unix)]
pub mod reaper;
#[cfg(unix)]
pub mod run_temp;
#[cfg(unix)]
pub mod runner_reap;
pub mod runtime;
#[cfg(unix)]
mod settings;
#[cfg(unix)]
mod tables;
#[cfg(unix)]
mod verify;
#[cfg(unix)]
pub(crate) use verify::read_srt_status;
#[cfg(unix)]
mod workspace_scope;
#[cfg(unix)]
mod zig;
#[cfg(unix)]
mod zig_tar;

pub use operator_account::operator_bootstrap_path;

#[cfg(unix)]
pub(crate) fn srt_runner_path(home: &std::path::Path) -> std::path::PathBuf {
    verify::install_root(home).join("runner.mjs")
}

use crate::node_commands::Sandbox;
#[cfg(unix)]
use crate::node_commands::SandboxBackend;
#[cfg(unix)]
use anyhow::{Result, bail};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};
#[cfg(unix)]
use std::{
    io,
    process::{Child, ExitStatus},
    thread,
    time::{Duration, Instant},
};

/// Every input the policy reads. Filesystem probes resolve against `home` and
/// `env`, never the process environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyInputs {
    /// Registered project name supplied by the trusted hub, independent of its UUID.
    pub project_name: String,
    pub provider: String,
    pub sandbox: Sandbox,
    pub source_root: PathBuf,
    pub project_id: String,
    pub session_id: String,
    pub workspace: PathBuf,
    pub home: PathBuf,
    pub gobby_home: PathBuf,
    /// The configured build-output root, canonical. Cargo target folders live under it.
    pub build_root: PathBuf,
    /// Additional credential roots resolved by the trusted hub, never by the seat environment.
    pub credential_authority_roots: Vec<PathBuf>,
    /// The operator account's bootstrap credential, from the passwd entry (see
    /// `operator_bootstrap_path`). `None` when the account has no passwd entry. The policy denies
    /// it whatever HOME or GOBBY_HOME name, so the environment never supplies it.
    pub operator_bootstrap: Option<PathBuf>,
    pub env: BTreeMap<String, String>,
    /// Explicit provider control paths that must be protected alongside ambient paths.
    pub explicit_provider_controls: BTreeMap<String, String>,
    pub provider_executable: Option<PathBuf>,
    /// Whether the launch is granted its run tmp as a Unix socket root. Native spawns and
    /// resumes grant it, as the Python spawn path does.
    pub allow_run_unix_sockets: bool,
    pub daemon_port: u16,
    pub websocket_port: u16,
    pub run_id: String,
    pub prewarm_pre_commit_store: bool,
    /// `sys.platform` spelling of the host: `darwin` or `linux`.
    pub platform: String,
    /// Trusted host-resolved Darwin temp/cache roots; absent means query confstr.
    pub darwin_user_dirs: Option<[PathBuf; 2]>,
    /// The seat's definition, its session sequence number, and its epic sequence number
    /// when it shares an epic folder. They name the workspace folders the spawn grants
    /// (#25148); an absent value grants nothing for that folder.
    pub definition: Option<String>,
    pub session_seq: Option<u64>,
    pub epic_seq: Option<u64>,
    /// Stored definition policy; a persistent owner writes its stable current folder.
    pub persistent_workspace: bool,
    /// Authority resolved from the stored definition by the hub at launch/resume.
    pub read_all_agent_workspaces: bool,
    /// Existing same-definition predecessors selected by the hub's persistence,
    /// sequence and live-holder checks. Refresh at every launch/resume.
    pub predecessor_workspace_folders: Vec<PathBuf>,
    /// The host of the model server the provider is pointed at. The run may reach it, and the
    /// provider's key is injected there.
    pub endpoint_host: Option<String>,
}

/// The resolved policy for one `srt` run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SrtPolicy {
    /// Sandbox settings serialized with sorted keys and no spaces.
    pub settings: Vec<u8>,
    /// Environment additions the run receives: spawn caches, run root, cargo.
    pub env: BTreeMap<String, String>,
    /// Effective sandbox after the spawn-time grants.
    pub sandbox: Sandbox,
}

/// Resolve the `srt` policy for one run.
///
/// Refuses a grant under a sensitive or credential root with the Python
/// contract's message. Runs the pre-commit prewarm only when
/// `prewarm_pre_commit_store` is set.
#[cfg(unix)]
pub fn resolve_srt_policy(inputs: &PolicyInputs) -> Result<SrtPolicy> {
    if !inputs.sandbox.enabled || !matches!(inputs.sandbox.backend, SandboxBackend::Srt) {
        bail!("resolve_srt_policy requires an enabled srt sandbox");
    }
    let compiled = compile_policy(inputs, &[], &[])?;
    let settings =
        settings::canonical_json(&settings::render(&compiled.resolved, &inputs.home)).into_bytes();
    let additions = compiled
        .env
        .into_iter()
        .filter(|(key, value)| inputs.env.get(key) != Some(value))
        .collect();
    Ok(SrtPolicy {
        settings,
        env: additions,
        sandbox: compiled.sandbox,
    })
}

/// One run's compiled policy, before its settings are rendered.
#[cfg(unix)]
pub(super) struct CompiledPolicy {
    resolved: paths::ResolvedPaths,
    sandbox: Sandbox,
    env: BTreeMap<String, String>,
    /// Values this sandbox sets, even when they equal the operator's policy inputs.
    launch_env: BTreeMap<String, String>,
}

#[cfg(unix)]
pub(super) fn explicit_provider_controls(
    env: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>> {
    let names = tables::CONFIG_HOME_ENV
        .iter()
        .map(|(name, _)| *name)
        .chain([
            "GOBBY_HOOKS_DIR",
            "GOBBY_DROID_HOOKS_FILE",
            "GROK_AUTH_PATH",
        ]);
    let mut controls = BTreeMap::new();
    for name in names {
        if let Some(value) = env.get(name) {
            let path = Path::new(value);
            // The child can traverse a symlink before "..", unlike lexical policy normalization.
            anyhow::ensure!(
                path.is_absolute()
                    && !value.contains('\0')
                    && !path
                        .components()
                        .any(|part| part == std::path::Component::ParentDir),
                "explicit {name} must name an absolute path without parent traversal"
            );
            controls.insert(name.to_owned(), value.clone());
        }
    }
    Ok(controls)
}

/// The compile step both launch paths share. `home_writes` and `home_denies` are a
/// private provider home's grants, added before the sandbox paths are computed.
#[cfg(unix)]
pub(super) fn compile_policy(
    inputs: &PolicyInputs,
    home_writes: &[String],
    home_denies: &[String],
) -> Result<CompiledPolicy> {
    let mut env = inputs.env.clone();
    let project = caches::project_write_paths(&inputs.source_root)?;
    let mut config = inputs.sandbox.clone();
    caches::grant_declared_nextest(&mut config, &inputs.source_root, &project);
    let workspace_scope = caches::grant_workspace_folders(&mut config, inputs)?;
    env.insert(
        "CARGO_TARGET_DIR".to_string(),
        caches::agent_cargo_target_dir(inputs),
    );
    let spawned = caches::spawn_grants(config, &project, &mut env, inputs)?;
    let mut layout = caches::run_layout(inputs, &env)?;
    if inputs.prewarm_pre_commit_store {
        prewarm::prewarm(
            &inputs.workspace,
            &layout.cache.join("xdg-cache-home").join("pre-commit"),
            &paths::managed_execution_root(&inputs.gobby_home),
            &env,
            &inputs.home,
        );
    }
    // Stable across runs: gterminal's build script reruns whenever the dir changes.
    layout.zig_system_dir = zig::prepare_zig_system_dir(
        &inputs.workspace,
        &inputs.home.join(".cache/zig").join(zig::ZIG_PACKAGES),
        &layout.shared_cache.join(caches::ZIG_CACHE),
        &mut |message| {
            tracing::warn!(target: "gobby.nodes.agents.sandbox", "gdaemon: {message}");
        },
    );

    let mut effective = spawned;
    // The run tmp is granted as a Unix socket root wherever `srt_runtime.py` grants it.
    let (socket_root, cargo_env) = caches::native_cargo_grants(inputs, &layout);
    if let Some(root) = socket_root.filter(|root| !effective.allow_unix_sockets.contains(root)) {
        effective.allow_unix_sockets.push(root);
    }
    let run_grants = layout
        .writable()
        .into_iter()
        .map(|path| paths::text(&path))
        .chain([
            paths::text(&layout.cargo_home()),
            paths::text(&layout.cargo_target),
        ]);
    effective.extra_write_paths = paths::dedupe(
        caches::retained_launch_write_paths(effective.extra_write_paths, &env, inputs)
            .into_iter()
            .chain(run_grants)
            .chain(home_writes.iter().cloned()),
    );
    effective.extra_deny_write_paths = paths::dedupe(
        effective
            .extra_deny_write_paths
            .into_iter()
            .chain(home_denies.iter().cloned()),
    );

    let mut launch_env = layout.environment(&inputs.provider);
    launch_env.extend(cargo_env);
    if let Some(path) = env.get("PATH") {
        launch_env.insert("PATH".to_owned(), path.clone());
    }
    env.extend(launch_env.clone());
    let resolved = paths::compute(&effective, inputs, &env, &workspace_scope)?;
    Ok(CompiledPolicy {
        resolved,
        sandbox: effective,
        env,
        launch_env,
    })
}

/// `_safe_component`: replace unsafe characters, trim dashes, and cap the length.
pub(crate) fn safe_component(value: &str, limit: usize, fallback: &str) -> String {
    let safe: String = value
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed: String = safe.trim_matches('-').chars().take(limit).collect();
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed
    }
}

/// The cargo target component for a checkout combines its name and a digest of its resolved path.
pub fn checkout_component(checkout: &Path) -> String {
    let canonical = paths::resolve_nonstrict(checkout);
    checkout_component_for_canonical(&canonical)
}

pub(crate) fn checkout_component_for_canonical(canonical: &Path) -> String {
    let name = canonical
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    format!(
        "{}-{}",
        safe_component(&name, 64, "checkout"),
        hash16(canonical.as_os_str().as_encoded_bytes())
    )
}

/// The sixteen-hex digest that names one workspace's gcode runtime home.
pub fn gcode_runtime_digest(workspace: &Path) -> String {
    hash16(
        paths::resolve_nonstrict(workspace)
            .as_os_str()
            .as_encoded_bytes(),
    )
}

/// The first sixteen lowercase hex digits of `sha256(bytes)`.
fn hash16(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Waits for `child` up to `timeout`. On expiry the child is killed and reaped, and
/// `None` comes back.
#[cfg(unix)]
fn wait_bounded(child: &mut Child, timeout: Duration) -> io::Result<Option<ExitStatus>> {
    let started = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        if started.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(None);
        }
        thread::sleep(Duration::from_millis(20));
    }
}
