//! Child environments and executable lookup for every native family.
//!
//! A family builds a child's environment from an approved snapshot under an [`EnvPolicy`] and
//! never forwards the daemon's own environment. Windows matches keys without regard to ASCII
//! case for selection, overlay, removal and lookup, and keeps each key's native spelling.

use std::ffi::{OsStr, OsString};
use std::path::{Component, Path, PathBuf};

use super::ProviderEnvironment;

/// The variables a child may take from the approved snapshot by default: the per-OS list the
/// MCP SDK passes to stdio servers (`DEFAULT_INHERITED_ENV_VARS`). None carries a credential.
#[cfg(windows)]
pub const BASE_ENV_ALLOW: &[&str] = &[
    "APPDATA",
    "HOMEDRIVE",
    "HOMEPATH",
    "LOCALAPPDATA",
    "PATH",
    "PATHEXT",
    "PROCESSOR_ARCHITECTURE",
    "SYSTEMDRIVE",
    "SYSTEMROOT",
    "TEMP",
    "USERNAME",
    "USERPROFILE",
];

/// The variables a child may take from the approved snapshot by default: the per-OS list the
/// MCP SDK passes to stdio servers (`DEFAULT_INHERITED_ENV_VARS`). None carries a credential.
#[cfg(not(windows))]
pub const BASE_ENV_ALLOW: &[&str] = &["HOME", "LOGNAME", "PATH", "SHELL", "TERM", "USER"];

/// How a child's environment is built from the approved snapshot.
pub enum EnvPolicy<'a> {
    /// Only `allow` keys from the snapshot, then the explicitly authorized `overlay`.
    Clear {
        allow: &'a [&'a str],
        overlay: ProviderEnvironment,
    },
    /// The whole snapshot, then `overlay`, then `remove`, so a removal always wins.
    Inherit {
        remove: &'a [&'a str],
        overlay: ProviderEnvironment,
    },
}

/// How environment keys compare.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyCase {
    /// Byte-exact, as on macOS and Linux.
    Exact,
    /// Without regard to ASCII case, as on Windows.
    Insensitive,
}

impl KeyCase {
    /// This host's rule.
    pub const HOST: Self = if cfg!(windows) {
        Self::Insensitive
    } else {
        Self::Exact
    };

    fn matches(self, left: &OsStr, right: &OsStr) -> bool {
        match self {
            Self::Exact => left == right,
            Self::Insensitive => left
                .to_string_lossy()
                .eq_ignore_ascii_case(&right.to_string_lossy()),
        }
    }
}

/// Builds a child environment under this host's key rule.
#[must_use]
pub fn compose_env(snapshot: &ProviderEnvironment, policy: &EnvPolicy<'_>) -> ProviderEnvironment {
    compose_env_with(snapshot, policy, KeyCase::HOST)
}

/// Builds a child environment under `case`, keeping each key's spelling from where it came.
#[must_use]
pub fn compose_env_with(
    snapshot: &ProviderEnvironment,
    policy: &EnvPolicy<'_>,
    case: KeyCase,
) -> ProviderEnvironment {
    let mut env = ProviderEnvironment::new();
    let (overlay, remove) = match policy {
        EnvPolicy::Clear { allow, overlay } => {
            for (key, value) in snapshot {
                if allow.iter().any(|name| case.matches(key, OsStr::new(name))) {
                    insert(&mut env, key.clone(), value.clone(), case);
                }
            }
            (overlay, &[][..])
        }
        EnvPolicy::Inherit { remove, overlay } => {
            for (key, value) in snapshot {
                insert(&mut env, key.clone(), value.clone(), case);
            }
            (overlay, *remove)
        }
    };
    for (key, value) in overlay {
        insert(&mut env, key.clone(), value.clone(), case);
    }
    for name in remove {
        env.retain(|key, _| !case.matches(key, OsStr::new(name)));
    }
    env
}

fn insert(env: &mut ProviderEnvironment, key: OsString, value: OsString, case: KeyCase) {
    env.retain(|name, _| !case.matches(name, &key));
    env.insert(key, value);
}

/// True when two keys name the same variable on this host.
#[cfg(feature = "acp-client")]
pub(crate) fn env_key_eq(left: &OsStr, right: &OsStr) -> bool {
    KeyCase::HOST.matches(left, right)
}

#[cfg(feature = "acp-client")]
pub(crate) fn remove_key(env: &mut ProviderEnvironment, key: &str) {
    env.retain(|name, _| !env_key_eq(name, OsStr::new(key)));
}

#[cfg(feature = "acp-client")]
pub(crate) fn set_key(env: &mut ProviderEnvironment, key: OsString, value: OsString) {
    insert(env, key, value, KeyCase::HOST);
}

#[cfg(feature = "acp-client")]
pub(crate) fn env_get<'a>(env: &'a ProviderEnvironment, key: &str) -> Option<&'a OsStr> {
    env.iter()
        .find(|(name, _)| env_key_eq(name, OsStr::new(key)))
        .map(|(_, value)| value.as_os_str())
}

/// How a bare program name is found on `PATH`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LookupMode {
    /// The established ACP rule: empty and relative entries count, and a miss leaves the name
    /// as given.
    Compatible,
    /// Only absolute entries count, and a miss finds nothing.
    AbsolutePathOnly,
}

/// The executable `program` names, looked up in `path` from `cwd`. [`LookupMode::Compatible`]
/// always answers. [`LookupMode::AbsolutePathOnly`] answers only a checked absolute executable:
/// it skips empty, relative and drive-relative entries and never looks up a name that carries a
/// directory unless that name is itself absolute.
#[must_use]
pub fn resolve_executable(
    program: &OsStr,
    cwd: &Path,
    path: Option<&OsStr>,
    mode: LookupMode,
) -> Option<OsString> {
    match mode {
        LookupMode::Compatible => Some(compatible(program, cwd, path)),
        LookupMode::AbsolutePathOnly => absolute_only(program, path),
    }
}

/// True for a Windows path that names a drive or root without being absolute: `C:`, `C:bin`,
/// `\bin` or `/bin`. Pure, so any host can check the Windows rule.
#[must_use]
pub fn is_drive_relative(entry: &OsStr) -> bool {
    let bytes = entry.as_encoded_bytes();
    let separator = |byte: Option<&u8>| matches!(byte, Some(b'\\' | b'/'));
    match bytes {
        [drive, b':', ..] if drive.is_ascii_alphabetic() => !separator(bytes.get(2)),
        [first, ..] if separator(Some(first)) => !separator(bytes.get(1)),
        _ => false,
    }
}

fn extensions() -> &'static [&'static str] {
    if cfg!(windows) {
        &["", ".exe", ".cmd", ".bat"]
    } else {
        &[""]
    }
}

fn compatible(program: &OsStr, cwd: &Path, path: Option<&OsStr>) -> OsString {
    let candidate = Path::new(program);
    if candidate.is_absolute() {
        return program.to_owned();
    }
    if candidate.components().count() > 1 {
        return lexical_normalize(&cwd.join(candidate)).into_os_string();
    }
    for directory in path.map(std::env::split_paths).into_iter().flatten() {
        for extension in extensions() {
            let mut name = program.to_owned();
            name.push(extension);
            if let Ok(file) = std::path::absolute(directory.join(&name))
                && is_executable(&file)
            {
                return file.into_os_string();
            }
        }
    }
    program.to_owned()
}

fn absolute_only(program: &OsStr, path: Option<&OsStr>) -> Option<OsString> {
    let candidate = Path::new(program);
    if candidate.is_absolute() {
        return is_executable(candidate).then(|| program.to_owned());
    }
    if candidate.components().count() != 1 {
        return None;
    }
    let absolute = |directory: &Path| {
        directory.is_absolute() && !(cfg!(windows) && is_drive_relative(directory.as_os_str()))
    };
    for directory in path.map(std::env::split_paths).into_iter().flatten() {
        if !absolute(&directory) {
            continue;
        }
        for extension in extensions() {
            let mut name = program.to_owned();
            name.push(extension);
            let file = directory.join(&name);
            if is_executable(&file) {
                return Some(file.into_os_string());
            }
        }
    }
    None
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

/// `path` with `.` dropped and each `..` removing the component before it, without touching the
/// filesystem.
pub(crate) fn lexical_normalize(path: &Path) -> PathBuf {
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
