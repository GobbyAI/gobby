//! Path resolution and sensitive-root checks shared by grants and SRT launch.

#[cfg(unix)]
mod srt;
#[cfg(unix)]
pub(super) use srt::{
    ResolvedPaths, assert_credential_read_contract, canonical_paths, compute,
    credential_read_roots, provider_credential_read_exceptions, which,
};

#[cfg(unix)]
use anyhow::{Result, bail};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    path::{Component, Path, PathBuf},
};

pub(super) fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// Keep the first occurrence of each string, in order.
pub(super) fn dedupe(items: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = HashSet::new();
    items
        .into_iter()
        .filter(|item| seen.insert(item.clone()))
        .collect()
}

fn non_empty<'a>(env: &'a BTreeMap<String, String>, key: &str) -> Option<&'a str> {
    env.get(key)
        .map(String::as_str)
        .filter(|value| !value.is_empty())
}

/// `os.path.expanduser` for the `~` and `~/...` forms the policy uses.
pub(super) fn expand_user(raw: &str, home: &Path) -> PathBuf {
    if raw == "~" {
        return home.to_path_buf();
    }
    match raw.strip_prefix("~/") {
        Some(rest) => home.join(rest),
        None => PathBuf::from(raw),
    }
}

/// `os.path.abspath`: lexical normalization with no symlink resolution.
pub(super) fn lexical_normal(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(_) | Component::RootDir | Component::Prefix(_) => {
                out.push(component.as_os_str());
            }
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                }
            }
            Component::CurDir => {}
        }
    }
    out
}

/// `Path.resolve(strict=False)`: canonicalize the longest existing prefix and
/// re-append the rest, so a path that does not exist yet still resolves.
pub(super) fn resolve_nonstrict(path: &Path) -> PathBuf {
    Resolver::default().resolve(&lexical_normal(path))
}

/// Memoizes `resolve_nonstrict` across one list of paths, so the filesystem is probed
/// once per directory rather than once per entry. Filesystem changes between calls are
/// not seen, so a resolver lives for one list only.
#[derive(Default)]
pub(super) struct Resolver {
    memo: HashMap<PathBuf, PathBuf>,
}

impl Resolver {
    /// Resolves a lexically normal path. A path that does not exist resolves as its
    /// parent does, plus its name, so each missing entry costs one `lstat`.
    pub(super) fn resolve(&mut self, path: &Path) -> PathBuf {
        if let Some(resolved) = self.memo.get(path) {
            return resolved.clone();
        }
        let resolved = self.resolve_uncached(path);
        self.memo.insert(path.to_path_buf(), resolved.clone());
        resolved
    }

    fn resolve_uncached(&mut self, path: &Path) -> PathBuf {
        let parent_and_name = path.parent().zip(path.file_name());
        if fs::symlink_metadata(path).is_err()
            && let Some((parent, name)) = parent_and_name
        {
            return self.resolve(parent).join(name);
        }
        match path.canonicalize() {
            Ok(canonical) => canonical,
            Err(_) => match parent_and_name {
                Some((parent, name)) => self.resolve(parent).join(name),
                None => path.to_path_buf(),
            },
        }
    }
}

/// `_absolute_path`: expand, anchor relative paths at `base`, and normalize.
fn absolute_path(raw: &str, base: Option<&Path>, home: &Path) -> PathBuf {
    let mut path = expand_user(raw, home);
    if !path.is_absolute()
        && let Some(base) = base
    {
        path = base.join(path);
    }
    lexical_normal(&path)
}

/// `deny_paths`: each entry's literal and symlink-resolved forms, in order.
pub(super) fn deny_paths<S: AsRef<str>>(
    raws: impl IntoIterator<Item = S>,
    base: Option<&Path>,
    home: &Path,
) -> Vec<String> {
    let mut resolver = Resolver::default();
    dedupe(raws.into_iter().flat_map(|raw| {
        let absolute = absolute_path(raw.as_ref(), base, home);
        [text(&absolute), text(&resolver.resolve(&absolute))]
    }))
}

/// `policy_subtree_prefix`: the slash-terminated directory a policy path or glob matches within.
#[cfg(unix)]
pub(super) fn subtree_prefix(entry: &str) -> String {
    let mut head = entry;
    if let Some(index) = entry.find(['*', '?', '[', '{']) {
        head = match entry[..index].rfind('/') {
            Some(slash) => &entry[..slash],
            None => "",
        };
    }
    format!("{}/", head.trim_end_matches('/'))
}

/// `credential_roots`: install credentials, the daemon's startup files, the trusted hub's
/// resolved credential authorities, and the operator's canonical bootstrap, which the oracle
/// appends last. The runtime-home break-glass pair is the no-hub stand-in for the bound pair.
/// `hub` is the Python oracle's own list, sent by the hub and never by the seat environment, so
/// with `deny_paths` keeping first occurrences the result follows the oracle's order. Without a
/// hub list, `gobby_home/bootstrap.yaml` stands in for the bound bootstrap. The capability
/// signing key (and the directory its bytes are staged in) can forge any session token, and the
/// session-credentials store holds live session tokens; a sandboxed seat presents its own run
/// token and needs neither.
fn credential_roots(
    gobby: &Path,
    hub: &[PathBuf],
    operator_bootstrap: Option<&Path>,
) -> Vec<PathBuf> {
    let mut roots = vec![
        gobby.join("bootstrap.yaml"),
        gobby.join(".secret_kek"),
        gobby.join("grants"),
        gobby.join("tools").join("srt"),
        gobby.join("break_glass"),
        gobby.join(".break_glass-staging"),
    ];
    roots.extend_from_slice(hub);
    roots.extend([
        gobby.join("session-credentials"),
        gobby.join("capability_signing_key"),
        gobby.join(".capability_signing_key-staging"),
    ]);
    // The passwd account's canonical bootstrap and the break-glass pair beside it, as the
    // oracle denies them; the hub list already carries them, so this matters without a hub.
    if let Some(bootstrap) = operator_bootstrap {
        roots.push(bootstrap.to_path_buf());
        if let Some(account_gobby) = bootstrap.parent() {
            roots.push(account_gobby.join("break_glass"));
            roots.push(account_gobby.join(".break_glass-staging"));
        }
    }
    roots
}

/// `private_srt_socket_roots`: the private SRT socket roots, including this UID's `/tmp` root.
fn private_srt_socket_roots(gobby: &Path, env: &BTreeMap<String, String>) -> Vec<PathBuf> {
    let mut roots = vec![gobby.join("runtime").join("srt-sock")];
    #[cfg(unix)]
    {
        // SAFETY: getuid cannot fail and takes no pointers.
        let uid = unsafe { libc::getuid() };
        roots.push(PathBuf::from(format!("/tmp/gobby-srt-{uid}")));
    }
    if let Some(dir) = non_empty(env, "GOBBY_SRT_SOCKET_DIR") {
        roots.push(PathBuf::from(dir));
    }
    roots
}

/// `managed_execution_root`: the daemon-owned root for credential-scoped executions.
pub(super) fn managed_execution_root(gobby: &Path) -> PathBuf {
    gobby.join("runtime").join("managed-executions")
}

/// `sensitive_roots`: Gobby roots excluded from every managed allow surface.
pub(super) fn sensitive_roots(
    gobby: &Path,
    home: &Path,
    env: &BTreeMap<String, String>,
    hub: &[PathBuf],
    operator_bootstrap: Option<&Path>,
) -> Vec<String> {
    let mut roots = credential_roots(gobby, hub, operator_bootstrap);
    roots.push(gobby.join("gcode-runtime"));
    roots.push(managed_execution_root(gobby));
    roots.extend(private_srt_socket_roots(gobby, env));
    deny_paths(roots.iter().map(|root| text(root)), None, home)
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

/// `assert_sensitive_path_contract`: reject a grant that exposes a sensitive root.
#[cfg(unix)]
pub(super) fn assert_sensitive_path_contract(
    allow_lists: &[&[String]],
    gobby: &Path,
    home: &Path,
    env: &BTreeMap<String, String>,
    hub: &[PathBuf],
    operator_bootstrap: Option<&Path>,
) -> Result<()> {
    let protected: Vec<PathBuf> = sensitive_roots(gobby, home, env, hub, operator_bootstrap)
        .into_iter()
        .map(PathBuf::from)
        .collect();
    let grant_cache: Vec<PathBuf> = deny_paths([text(&gobby.join("grants"))], None, home)
        .into_iter()
        .map(PathBuf::from)
        .collect();
    let private_sockets: Vec<PathBuf> = deny_paths(
        private_srt_socket_roots(gobby, env)
            .iter()
            .map(|root| text(root)),
        None,
        home,
    )
    .into_iter()
    .map(PathBuf::from)
    .collect();
    for allowed_text in allow_lists.iter().flat_map(|list| list.iter()) {
        let allowed = resolve_nonstrict(Path::new(&subtree_prefix(allowed_text)));
        let is_glob = allowed_text.contains(['*', '?', '[', '{']);
        for sensitive in &protected {
            let contains_sensitive = super::grant_glob::reaches(allowed_text, sensitive);
            let exposes = contains_sensitive
                || ((is_glob
                    || grant_cache.contains(sensitive)
                    || private_sockets.contains(sensitive))
                    && allowed.starts_with(sensitive));
            if exposes {
                bail!(
                    "sandbox allow path contains sensitive root: {}",
                    allowed.display()
                );
            }
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
#[path = "paths/tests.rs"]
mod tests;
