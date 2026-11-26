//! Which Zig builds the vendored libghostty-vt. `build.rs` and
//! `tests/build_env.rs` include this file.

use std::env;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Homebrew's keg-only Zig 0.16, for a machine whose PATH zig moved on: the
/// Apple silicon prefix, then the Intel one.
const HOMEBREW_ZIG_016: [&str; 2] = [
    "/opt/homebrew/opt/zig@0.16/bin/zig",
    "/usr/local/opt/zig@0.16/bin/zig",
];

/// Stages `vendored` as a Zig build root at `root`. Zig writes `zig-pkg`
/// beside `build.zig`, so the manifests are copied in and every other entry
/// is linked; the vendored tree is only read. Zig's own outputs there are
/// never staged, and restaging keeps the ones under `root`.
pub fn stage_build_root(vendored: &Path, root: &Path) -> io::Result<()> {
    fs::create_dir_all(root)?;
    for entry in fs::read_dir(vendored)? {
        let entry = entry?;
        let name = entry.file_name();
        let staged = root.join(&name);
        if name == "build.zig" || name == "build.zig.zon" {
            fs::copy(entry.path(), &staged)?;
        } else if !ZIG_OUTPUTS.iter().any(|output| name == *output) {
            relink(&entry.path(), &staged)?;
        }
    }
    Ok(())
}

/// Points `staged` at `original`, replacing any earlier link.
#[cfg(unix)]
fn relink(original: &Path, staged: &Path) -> io::Result<()> {
    unless_missing(fs::remove_file(staged))?;
    std::os::unix::fs::symlink(original, staged)
}

/// Points `staged` at `original`, replacing any earlier link. Windows links
/// a directory and a file with different calls, and removes them that way.
#[cfg(windows)]
fn relink(original: &Path, staged: &Path) -> io::Result<()> {
    use std::os::windows::fs::{symlink_dir, symlink_file};
    if original.is_dir() {
        unless_missing(fs::remove_dir(staged))?;
        symlink_dir(original, staged)
    } else {
        unless_missing(fs::remove_file(staged))?;
        symlink_file(original, staged)
    }
}

fn unless_missing(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// What Zig writes under its build root; never staged from the vendored tree.
const ZIG_OUTPUTS: [&str; 3] = [".zig-cache", "zig-out", "zig-pkg"];

/// This machine's Zig for libghostty-vt, per `resolve_zig`.
pub fn machine_zig() -> Result<OsString, String> {
    resolve_zig(
        env::var_os("ZIG"),
        path_zig_version,
        &HOMEBREW_ZIG_016.map(Path::new),
    )
}

/// `ZIG` when set; else the PATH `zig` when it reports 0.16.x; else the
/// first of `homebrew_kegs` that exists; else an error naming the fix.
/// `path_zig_version` runs only when `ZIG` is unset.
pub fn resolve_zig(
    env_zig: Option<OsString>,
    path_zig_version: impl FnOnce() -> Option<String>,
    homebrew_kegs: &[&Path],
) -> Result<OsString, String> {
    if let Some(zig) = env_zig {
        return Ok(zig);
    }
    let version = path_zig_version();
    let version = version.as_deref().map(str::trim);
    if version.is_some_and(|version| version.starts_with("0.16.")) {
        return Ok("zig".into());
    }
    if let Some(keg) = homebrew_kegs.iter().find(|keg| keg.exists()) {
        return Ok(keg.into());
    }
    let kegs: Vec<String> = homebrew_kegs
        .iter()
        .map(|keg| keg.display().to_string())
        .collect();
    Err(format!(
        "Zig 0.16 is required, but the PATH zig is {} and no keg exists at {}. \
         Run `brew install zig@0.16`, or set ZIG to a Zig 0.16 binary.",
        version.unwrap_or("missing"),
        kegs.join(" or ")
    ))
}

/// Non-lazy package ids pinned from `manifest`, its non-lazy path
/// dependencies and each resolved package's own manifest, that `packages`
/// cannot resolve. Lazy tables are neither required nor walked.
pub fn missing_pins(manifest: &Path, packages: &Path) -> Vec<String> {
    let mut missing: Vec<String> = Vec::new();
    let mut seen: Vec<PathBuf> = Vec::new();
    let mut pending = vec![manifest.to_path_buf()];
    while let Some(zon) = pending.pop() {
        if seen.contains(&zon) || !zon.is_file() {
            continue;
        }
        let Ok(text) = fs::read_to_string(&zon) else {
            continue;
        };
        seen.push(zon.clone());
        let parent = zon.parent().unwrap_or(Path::new(""));
        for table in zon_tables(&text) {
            if zon_is_lazy(table) {
                continue;
            }
            for path in zon_strings(table, "path") {
                pending.push(parent.join(path).join("build.zig.zon"));
            }
            for pkgid in zon_strings(table, "hash") {
                let package = packages.join(pkgid);
                if resolves(&package) {
                    pending.push(package.join("build.zig.zon"));
                } else if !missing.iter().any(|known| known == pkgid) {
                    missing.push(pkgid.to_string());
                }
            }
        }
    }
    missing
}

/// Whether an unpacked package is a directory whose every entry still
/// resolves, so a dangling link does not count as present.
fn resolves(package: &Path) -> bool {
    let Ok(entries) = fs::read_dir(package) else {
        return false;
    };
    entries
        .into_iter()
        .all(|entry| entry.is_ok_and(|entry| entry.path().exists()))
}

/// A manifest's innermost `.{ ... }` groups: its flat per-dependency tables.
fn zon_tables(text: &str) -> Vec<&str> {
    let bytes = text.as_bytes();
    let mut tables = Vec::new();
    let mut open: Option<usize> = None;
    for (index, byte) in bytes.iter().enumerate() {
        match byte {
            b'{' => open = Some(index),
            b'}' => match open.take() {
                Some(start) if start > 0 && bytes[start - 1] == b'.' => {
                    tables.push(&text[start + 1..index]);
                }
                _ => {}
            },
            _ => {}
        }
    }
    tables
}

/// The value text of each `.key =` assignment in `table`, from the first
/// non-space character after the `=`. A longer field name such as `.paths`
/// is not `.path`.
fn zon_values<'a>(table: &'a str, key: &str) -> Vec<&'a str> {
    let field = format!(".{key}");
    table
        .match_indices(field.as_str())
        .filter_map(|(at, _)| {
            let rest = table[at + field.len()..].trim_start();
            rest.strip_prefix('=').map(str::trim_start)
        })
        .collect()
}

/// Every non-empty string `.key = "..."` assigns in `table`.
fn zon_strings<'a>(table: &'a str, key: &str) -> Vec<&'a str> {
    zon_values(table, key)
        .into_iter()
        .filter_map(|value| {
            let value = value.strip_prefix('"')?;
            let end = value.find('"')?;
            (end > 0).then(|| &value[..end])
        })
        .collect()
}

/// Whether `table` sets `.lazy = true`.
fn zon_is_lazy(table: &str) -> bool {
    zon_values(table, "lazy")
        .into_iter()
        .any(|value| value.starts_with("true"))
}

/// The first local Zig package dir a build of `vendored` tries:
/// `vendored/zig-pkg`, then this machine's Zig package cache, whichever
/// first holds every non-lazy pin. Only the tests read it; build.rs tries
/// every attempt of `system_dir_attempts`.
#[allow(dead_code)]
pub fn default_system_dir(vendored: &Path) -> Option<PathBuf> {
    let global_cache = zig_global_cache_dir(|name| env::var_os(name), cfg!(windows));
    system_dir_among(vendored, global_cache.as_deref())
}

/// The first local dir among the automatic attempts for `vendored`. Only
/// the tests read it.
#[allow(dead_code)]
pub fn system_dir_among(vendored: &Path, global_cache: Option<&Path>) -> Option<PathBuf> {
    system_dir_attempts(None, vendored, global_cache)
        .into_iter()
        .flatten()
        .next()
}

/// The Zig package dirs a build of `vendored` tries, in order, `None` being
/// a fetch: only `explicit` when set; else every candidate of
/// `package_dir_candidates` that resolves every non-lazy pin of
/// `vendored/build.zig.zon`, then `None`. Such a candidate can still lack a
/// lazy pin the build requests, which only Zig can tell.
pub fn system_dir_attempts(
    explicit: Option<PathBuf>,
    vendored: &Path,
    global_cache: Option<&Path>,
) -> Vec<Option<PathBuf>> {
    if let Some(explicit) = explicit {
        return vec![Some(explicit)];
    }
    let manifest = vendored.join("build.zig.zon");
    package_dir_candidates(vendored, global_cache)
        .into_iter()
        .filter(|candidate| candidate.is_dir() && missing_pins(&manifest, candidate).is_empty())
        .map(Some)
        .chain([None])
        .collect()
}

/// Runs `attempts` in order until `run` succeeds and returns that attempt;
/// when every attempt fails, returns each with its error, in order.
pub fn first_success<E>(
    attempts: &[Option<PathBuf>],
    mut run: impl FnMut(Option<&Path>) -> Result<(), E>,
) -> Result<Option<PathBuf>, Vec<(Option<PathBuf>, E)>> {
    let mut failures = Vec::new();
    for attempt in attempts {
        match run(attempt.as_deref()) {
            Ok(()) => return Ok(attempt.clone()),
            Err(error) => failures.push((attempt.clone(), error)),
        }
    }
    Err(failures)
}

/// The Zig package dirs a `--system` build of `vendored` may use, in order:
/// `vendored/zig-pkg`, then `global_cache/p`.
pub fn package_dir_candidates(vendored: &Path, global_cache: Option<&Path>) -> Vec<PathBuf> {
    let mut candidates = vec![vendored.join("zig-pkg")];
    candidates.extend(global_cache.map(|global| global.join("p")));
    candidates
}

/// Zig's global cache dir from the environment `var` reads:
/// `ZIG_GLOBAL_CACHE_DIR`, else `%LOCALAPPDATA%\zig` on Windows, else
/// `$XDG_CACHE_HOME/zig`, else `$HOME/.cache/zig`.
pub fn zig_global_cache_dir(
    var: impl Fn(&str) -> Option<OsString>,
    windows: bool,
) -> Option<PathBuf> {
    let set = |name: &str| {
        var(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    if let Some(global) = set("ZIG_GLOBAL_CACHE_DIR") {
        return Some(global);
    }
    if windows {
        if let Some(local) = set("LOCALAPPDATA") {
            return Some(local.join("zig"));
        }
    }
    if let Some(xdg) = set("XDG_CACHE_HOME") {
        return Some(xdg.join("zig"));
    }
    set("HOME").map(|home| home.join(".cache").join("zig"))
}

/// What the PATH `zig` reports as its version, if it runs.
fn path_zig_version() -> Option<String> {
    let output = Command::new("zig").arg("version").output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}
