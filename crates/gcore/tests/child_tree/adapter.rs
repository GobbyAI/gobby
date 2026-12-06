//! Test-only adapter: the closest behavior before the shared child environment existed. ACP's
//! landed composition (`crates/gcore/src/acp/launch.rs` at c9361bc4a1, `compose_env`,
//! `env_key_eq`, `set_key`, `resolve_executable`) drops only the agent token and pane identity
//! from its base, applies overrides with the host's key rule and forces its child markers. It
//! has no allowlist, no removal list, no case choice, no drive-relative rule and one lookup.
//! Green repoints this module to `gobby_core::child`.

use std::ffi::{OsStr, OsString};
use std::path::{Component, Path, PathBuf};

pub use gobby_core::child::ProviderEnvironment;

/// No shared list existed.
pub const BASE_ENV_ALLOW: &[&str] = &[];

const AGENT_TOKEN: &str = "GOBBY_AGENT_API_TOKEN";
const IDENTITY_KEYS: [&str; 7] = [
    "GOBBY_TERMINAL_ID",
    "GOBBY_NODE_ID",
    "GOBBY_NODE_REF",
    "GOBBY_WORKSPACE_ID",
    "GOBBY_TAB_ID",
    "GOBBY_PANE_ID",
    "GOBBY_PANE_REF",
];

#[expect(
    dead_code,
    reason = "the prior composition had no allowlist or removal list"
)]
pub enum EnvPolicy<'a> {
    Clear {
        allow: &'a [&'a str],
        overlay: ProviderEnvironment,
    },
    Inherit {
        remove: &'a [&'a str],
        overlay: ProviderEnvironment,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyCase {
    Exact,
    Insensitive,
}

impl KeyCase {
    pub const HOST: Self = if cfg!(windows) {
        Self::Insensitive
    } else {
        Self::Exact
    };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LookupMode {
    Compatible,
    AbsolutePathOnly,
}

fn env_key_eq(left: &OsStr, right: &OsStr) -> bool {
    if cfg!(windows) {
        left.to_string_lossy()
            .eq_ignore_ascii_case(&right.to_string_lossy())
    } else {
        left == right
    }
}

fn set_key(env: &mut ProviderEnvironment, key: OsString, value: OsString) {
    env.retain(|name, _| !env_key_eq(name, &key));
    env.insert(key, value);
}

pub fn compose_env(snapshot: &ProviderEnvironment, policy: &EnvPolicy<'_>) -> ProviderEnvironment {
    let overlay = match policy {
        EnvPolicy::Clear { overlay, .. } | EnvPolicy::Inherit { overlay, .. } => overlay,
    };
    let mut env = snapshot.clone();
    for key in IDENTITY_KEYS.iter().chain([&AGENT_TOKEN]) {
        env.retain(|name, _| !env_key_eq(name, OsStr::new(key)));
    }
    for (key, value) in overlay {
        set_key(&mut env, key.clone(), value.clone());
    }
    set_key(&mut env, "GOBBY_HOOKS_DISABLED".into(), "1".into());
    set_key(&mut env, "GOBBY_ACP_CHILD".into(), "1".into());
    env
}

/// The host's key rule was the only one.
pub fn compose_env_with(
    snapshot: &ProviderEnvironment,
    policy: &EnvPolicy<'_>,
    _case: KeyCase,
) -> ProviderEnvironment {
    compose_env(snapshot, policy)
}

/// One lookup rule: absolute stays, a name with a separator joins `cwd`, a bare name takes
/// the first executable on `path` (empty and relative entries included), and a miss keeps
/// the name.
pub fn resolve_executable(
    program: &OsStr,
    cwd: &Path,
    path: Option<&OsStr>,
    _mode: LookupMode,
) -> Option<OsString> {
    let candidate = Path::new(program);
    if candidate.is_absolute() {
        return Some(program.to_owned());
    }
    if candidate.components().count() > 1 {
        return Some(lexical_normalize(&cwd.join(candidate)).into_os_string());
    }
    let extensions: &[&str] = if cfg!(windows) {
        &["", ".exe", ".cmd", ".bat"]
    } else {
        &[""]
    };
    for directory in path.map(std::env::split_paths).into_iter().flatten() {
        for extension in extensions {
            let mut name = program.to_owned();
            name.push(extension);
            if let Ok(file) = std::path::absolute(directory.join(&name))
                && is_executable(&file)
            {
                return Some(file.into_os_string());
            }
        }
    }
    Some(program.to_owned())
}

/// No drive-relative rule existed: every entry was searched.
pub fn is_drive_relative(_entry: &OsStr) -> bool {
    false
}

fn is_executable(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        metadata.is_file()
    }
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other),
        }
    }
    normalized
}
