//! The launch environment of a stdio server on the machine that runs it (plan 1.2), ported from
//! Python's stdio transport (`src/gobby/mcp_proxy/transports/stdio.py`):
//!
//! - a stored `runtime_launch` declaration is checked first, and a malformed one refuses the
//!   launch without repeating it;
//! - the runtime hook then runs on the literal args (`mcp_proxy/bundled.py`). The
//!   `loopback_browser` hook is refused unless the server declares its config file, so no browser
//!   runs without that confinement;
//! - `${VAR}` and `${VAR:-default}` then expand in the args and the env values, as
//!   `utils/env.py::expand_env_variables` does: one pass, an empty value counts as unset, and an
//!   unset variable with no default stays literal. The command is never expanded;
//! - after expansion, a declared config file is passed once, as `<argument>=<file>`: older copies
//!   of the flag are dropped, and the file lives in the trusted root, owner-only. It never reaches
//!   the environment;
//! - a bare `npx` command prefers the local npm cache unless the spec's env says otherwise;
//! - the child inherits only the MCP SDK's default variables, with the spec's env over them.

use std::collections::BTreeMap;
use std::fmt;
#[cfg(unix)]
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use gobby_templates::sync::mcp_templates::{
    LaunchConfig, LaunchConfigSource, runtime_launch_config,
};
use regex::{Captures, Regex};

use super::wire::ServerSpec;

/// The MCP SDK's `DEFAULT_INHERITED_ENV_VARS` on POSIX.
const INHERITED: [&str; 6] = ["HOME", "LOGNAME", "PATH", "SHELL", "TERM", "USER"];
const CHROME_HOOK: &str = "chrome_executable_path";
const LOOPBACK_HOOK: &str = "loopback_browser";

static VARIABLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\$\{([A-Za-z_][A-Za-z0-9_]*)(?::-([^}]*))?\}").expect("a valid pattern")
});

/// The executing machine as a launch sees it. [`Host::current`] is this process; tests build one
/// over a synthetic tree. Its `Debug` names the variables and never shows a value.
#[derive(Clone)]
pub struct Host {
    /// The environment that `${VAR}` and the inherited variables read.
    pub env: BTreeMap<String, String>,
    /// The user's home, for `~` and the browser caches.
    pub home: PathBuf,
    /// The filesystem root the fixed browser paths sit under.
    pub root: PathBuf,
    /// The trusted directory a `runtime_launch` config file is written to or read from:
    /// `<gobby_home>/mcp`. Without one, a declared config refuses the launch.
    pub launch_root: Option<PathBuf>,
}

impl Host {
    /// This process's environment, home and root. Variables that are not Unicode are skipped.
    #[must_use]
    pub fn current() -> Self {
        let env = std::env::vars_os()
            .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)))
            .collect();
        let root = PathBuf::from(std::path::MAIN_SEPARATOR_STR);
        Self {
            env,
            home: std::env::home_dir().unwrap_or_else(|| root.clone()),
            root,
            launch_root: gobby_core::gobby_home().ok().map(|home| home.join("mcp")),
        }
    }

    fn var(&self, name: &str) -> Option<String> {
        self.env.get(name).cloned()
    }
}

impl fmt::Debug for Host {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Host")
            .field("env_keys", &self.env.keys().collect::<Vec<_>>())
            .field("home", &self.home)
            .field("root", &self.root)
            .finish()
    }
}

/// A server's launch after its hook, expansion and environment rules. Expanded args and env
/// values can carry resolved secrets, so its `Debug` shows only the command, the arg count and
/// the variable names.
#[derive(Clone, PartialEq, Eq)]
pub struct Prepared {
    pub command: String,
    pub args: Vec<String>,
    /// The child's whole environment.
    pub env: BTreeMap<String, String>,
}

impl fmt::Debug for Prepared {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Prepared")
            .field("command", &self.command)
            .field("args", &self.args.len())
            .field("env_keys", &self.env.keys().collect::<Vec<_>>())
            .finish()
    }
}

/// Expands every `${VAR}` and `${VAR:-default}` in `value` once, reading `lookup`.
pub fn expand(value: &str, lookup: impl Fn(&str) -> Option<String>) -> String {
    VARIABLE
        .replace_all(value, |captures: &Captures<'_>| {
            match lookup(&captures[1]) {
                Some(found) if !found.is_empty() => found,
                _ => captures.get(2).map_or_else(
                    || captures[0].to_owned(),
                    |default| default.as_str().to_owned(),
                ),
            }
        })
        .into_owned()
}

/// Prepares `spec` for launch on `host`. It fails when the spec has no command or its hook is
/// refused.
pub fn prepare(spec: &ServerSpec, host: &Host) -> io::Result<Prepared> {
    let config = match runtime_launch_config(spec.runtime_launch.as_ref()) {
        Ok(config) => config,
        // The accessor's message is fixed text: it never repeats the declaration.
        Err(reason) => return Err(io::Error::new(io::ErrorKind::InvalidInput, reason)),
    };
    let command = spec.command.clone().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "a stdio server needs a command",
        )
    })?;
    let lookup = |name: &str| host.var(name);
    let hooked = match (spec.runtime_hook.as_deref(), &config) {
        // Python's loopback hook adds the Chrome path; the declared config confines the browser.
        (Some(LOOPBACK_HOOK), Some(_)) => with_chrome(&spec.args, host),
        (hook, _) => runtime_args(hook, &spec.args, host)?,
    };
    let mut args: Vec<String> = hooked.iter().map(|arg| expand(arg, lookup)).collect();
    if let Some(config) = config {
        args = with_config(&args, &config, host)?;
    }
    let mut env: BTreeMap<String, String> = INHERITED
        .iter()
        .filter_map(|name| {
            let value = host.env.get(*name)?;
            // The SDK skips shell functions.
            (!value.starts_with("()")).then(|| ((*name).to_owned(), value.clone()))
        })
        .collect();
    env.extend(
        spec.env
            .iter()
            .map(|(key, value)| (key.clone(), expand(value, lookup))),
    );
    if command == "npx" {
        env.entry("npm_config_prefer_offline".to_owned())
            .or_insert_with(|| "true".to_owned());
    }
    Ok(Prepared { command, args, env })
}

/// The args after `hook`, as Python's `resolve_runtime_stdio_args` gives them. An unknown hook
/// changes nothing. `loopback_browser` is refused with [`io::ErrorKind::Unsupported`]: only
/// [`prepare`] runs it, and only for a server that declares its config file.
pub fn runtime_args(hook: Option<&str>, args: &[String], host: &Host) -> io::Result<Vec<String>> {
    match hook {
        Some(CHROME_HOOK) => Ok(with_chrome(args, host)),
        Some(LOOPBACK_HOOK) => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "the loopback_browser hook needs a declared loopback config",
        )),
        _ => Ok(args.to_vec()),
    }
}

fn with_chrome(args: &[String], host: &Host) -> Vec<String> {
    let mut runtime = strip_flag(args, "--executable-path");
    if let Some(chrome) = chrome_path(host) {
        runtime.push(format!("--executable-path={chrome}"));
    }
    runtime
}

/// `args` with every copy of the config flag dropped from the option region and the declared
/// file passed once, joined, at the end of that region: before the first `--`, which stays, so
/// the flag is never positional. It runs after expansion, so an expanded argument cannot add a
/// second copy.
fn with_config(args: &[String], config: &LaunchConfig<'_>, host: &Host) -> io::Result<Vec<String>> {
    let root = host.launch_root.as_deref().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "a declared launch config needs a trusted root",
        )
    })?;
    let file = config_file(root, &config.source)?;
    let file = file.to_str().ok_or_else(refused_config)?;
    let boundary = args
        .iter()
        .position(|arg| arg == "--")
        .unwrap_or(args.len());
    let (options, positional) = args.split_at(boundary);
    let mut runtime = strip_flag(options, config.argument);
    runtime.push(format!("{}={file}", config.argument));
    runtime.extend_from_slice(positional);
    Ok(runtime)
}

fn refused_config() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "the declared launch config is not a private file in the trusted root",
    )
}

/// The declared config file in `root`, which is held private (0700, this user's, writable by no
/// one else) for both sources. The held directory must be the one its canonical path names, and
/// every ancestor of that path must belong to root or this user and be writable by no one else
/// unless sticky, so no other user can replace any entry on the path the child opens. Both
/// sources pass a path under that canonical root. Content goes to an owner-only file named by its
/// hash, through a temporary file and a rename, so a running reader never sees a partial file. A
/// path, relative to the root or absolute, must resolve to an owner-only regular file of this
/// user directly in the root.
#[cfg(unix)]
fn config_file(root: &Path, source: &LaunchConfigSource<'_>) -> io::Result<PathBuf> {
    use std::fs::{DirBuilder, File, Permissions};
    use std::io::Write as _;
    use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, PermissionsExt as _};
    use std::sync::atomic::{AtomicU64, Ordering};

    use gobby_core::held_directory;
    use rustix::fs::{AtFlags, Mode, OFlags, openat, renameat, unlinkat};
    use sha2::{Digest as _, Sha256};

    static WRITES: AtomicU64 = AtomicU64::new(0);

    match DirBuilder::new().mode(0o700).create(root) {
        Err(error) if error.kind() != io::ErrorKind::AlreadyExists => return Err(error),
        _ => {}
    }
    let directory = held_directory::open(root).map_err(|_| refused_config())?;
    // SAFETY: geteuid takes no arguments and cannot fail.
    let user = unsafe { libc::geteuid() };
    let held = directory.metadata()?;
    if held.uid() != user || held.mode() & 0o022 != 0 {
        return Err(refused_config());
    }
    if held.mode() & 0o077 != 0 {
        directory.set_permissions(Permissions::from_mode(0o700))?;
    }
    let trusted = fs::canonicalize(root).map_err(|_| refused_config())?;
    let ancestry_trusted = trusted.ancestors().skip(1).all(|ancestor| {
        fs::symlink_metadata(ancestor).is_ok_and(|found| {
            (found.uid() == 0 || found.uid() == user)
                && (found.mode() & 0o022 == 0 || found.mode() & 0o1000 != 0)
        })
    });
    if !ancestry_trusted {
        return Err(refused_config());
    }
    // Only after the ancestry is trusted can the name no longer move: it must still name the
    // held directory.
    let named = fs::symlink_metadata(&trusted)?;
    if named.dev() != held.dev() || named.ino() != held.ino() {
        return Err(refused_config());
    }
    match source {
        LaunchConfigSource::Content(content) => {
            let bytes = serde_json::to_vec(content)?;
            let name = format!("launch-{:x}.json", Sha256::digest(&bytes));
            let temporary = format!(
                ".{name}.{}.{}",
                std::process::id(),
                WRITES.fetch_add(1, Ordering::Relaxed)
            );
            let flags = OFlags::WRONLY
                | OFlags::CREATE
                | OFlags::EXCL
                | OFlags::NOFOLLOW
                | OFlags::NONBLOCK
                | OFlags::CLOEXEC;
            let mut file = File::from(openat(
                &directory,
                temporary.as_str(),
                flags,
                Mode::RUSR | Mode::WUSR,
            )?);
            let opened = file.metadata()?;
            let written = if opened.is_file()
                && opened.uid() == user
                && opened.nlink() == 1
                && opened.mode() & 0o077 == 0
            {
                file.write_all(&bytes)
                    .and_then(|()| file.sync_all())
                    .and_then(|()| {
                        renameat(&directory, temporary.as_str(), &directory, name.as_str())
                            .map_err(io::Error::from)
                    })
            } else {
                Err(refused_config())
            };
            if written.is_err() {
                // Best effort: the temporary name is private to this write.
                let _ = unlinkat(&directory, temporary.as_str(), AtFlags::empty());
            }
            written?;
            Ok(trusted.join(name))
        }
        LaunchConfigSource::Path(path) => {
            let file = fs::canonicalize(trusted.join(path)).map_err(|_| refused_config())?;
            let found = fs::metadata(&file)?;
            // Directly in the root: no component sits between the checked root and the file.
            if file.parent() != Some(trusted.as_path())
                || !found.is_file()
                || found.uid() != user
                || found.mode() & 0o077 != 0
            {
                return Err(refused_config());
            }
            Ok(file)
        }
    }
}

/// This platform has no owner-only check for the config file yet, so a declaration is refused.
#[cfg(not(unix))]
fn config_file(_root: &Path, _source: &LaunchConfigSource<'_>) -> io::Result<PathBuf> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "a declared launch config needs a Unix host",
    ))
}

/// Drops `flag value` and `flag=value`.
fn strip_flag(args: &[String], flag: &str) -> Vec<String> {
    let joined = format!("{flag}=");
    let mut kept = Vec::with_capacity(args.len());
    let mut skip_next = false;
    for arg in args {
        if skip_next {
            skip_next = false;
        } else if arg == flag {
            skip_next = true;
        } else if !arg.starts_with(&joined) {
            kept.push(arg.clone());
        }
    }
    kept
}

/// Python's `resolve_chrome_devtools_executable_path`, in its order: the environment, then
/// `PATH`, then the platform's fixed paths, then the cache globs under the home, newest first.
fn chrome_path(host: &Host) -> Option<String> {
    let from_env = [
        "GOBBY_CHROME_EXECUTABLE_PATH",
        "CHROME_EXECUTABLE_PATH",
        "PUPPETEER_EXECUTABLE_PATH",
    ]
    .iter()
    .filter_map(|name| host.var(name));
    if let Some(found) = first_existing(from_env, host) {
        return Some(found);
    }
    let on_path = [
        "google-chrome",
        "google-chrome-stable",
        "chromium",
        "chromium-browser",
        "chrome",
        "msedge",
    ]
    .iter()
    .filter_map(|command| which(command, host));
    if let Some(found) = first_existing(on_path, host) {
        return Some(found);
    }
    let (fixed, globs) = platform_candidates(host);
    if let Some(found) = first_existing(fixed.iter().map(|path| path.display().to_string()), host) {
        return Some(found);
    }
    let home = glob::Pattern::escape(&host.home.to_string_lossy());
    globs.iter().find_map(|pattern| {
        let mut matches: Vec<PathBuf> = glob::glob(&format!("{home}/{pattern}"))
            .ok()?
            .filter_map(Result::ok)
            .collect();
        matches.sort_unstable_by(|left, right| right.cmp(left));
        first_existing(matches.iter().map(|path| path.display().to_string()), host)
    })
}

fn first_existing(candidates: impl IntoIterator<Item = String>, host: &Host) -> Option<String> {
    candidates
        .into_iter()
        .filter(|candidate| !candidate.is_empty())
        .map(|candidate| expand_user(&candidate, host))
        .find(|path| path.exists())
        .map(|path| path.display().to_string())
}

fn expand_user(candidate: &str, host: &Host) -> PathBuf {
    if candidate == "~" {
        host.home.clone()
    } else if let Some(rest) = candidate.strip_prefix("~/") {
        host.home.join(rest)
    } else {
        PathBuf::from(candidate)
    }
}

/// `shutil.which`: the first executable file named `command` on `PATH`, or on Python's
/// `os.defpath` under the root when `PATH` is unset.
fn which(command: &str, host: &Host) -> Option<String> {
    let directories: Vec<PathBuf> = match host.env.get("PATH") {
        Some(path) => std::env::split_paths(path).collect(),
        None => vec![host.root.join("bin"), host.root.join("usr/bin")],
    };
    let names: Vec<String> = if cfg!(windows) {
        vec![command.to_owned(), format!("{command}.exe")]
    } else {
        vec![command.to_owned()]
    };
    directories
        .iter()
        .flat_map(|directory| names.iter().map(move |name| directory.join(name)))
        .find(|candidate| is_executable(candidate))
        .map(|found| found.display().to_string())
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

/// The platform's fixed browser paths and its cache globs, relative to the home.
fn platform_candidates(host: &Host) -> (Vec<PathBuf>, &'static [&'static str]) {
    if cfg!(target_os = "macos") {
        let chrome = "Applications/Google Chrome.app/Contents/MacOS/Google Chrome";
        let testing =
            "Applications/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing";
        (
            vec![
                host.root.join(chrome),
                host.home.join(chrome),
                host.root.join(testing),
                host.home.join(testing),
            ],
            &[
                ".cache/puppeteer-browsers/chrome/*/chrome-mac*/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
                "Library/Caches/puppeteer/chrome/*/chrome-mac*/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
                "Library/Caches/ms-playwright/chromium-*/chrome-mac*/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
                "Library/Caches/ms-playwright/chromium_headless_shell-*/chrome-headless-shell-mac*/chrome-headless-shell",
            ],
        )
    } else if cfg!(windows) {
        let fixed = ["PROGRAMFILES", "PROGRAMFILES(X86)", "LOCALAPPDATA"]
            .iter()
            .filter_map(|name| host.var(name).filter(|value| !value.is_empty()))
            .flat_map(|root| {
                [
                    "Google/Chrome/Application/chrome.exe",
                    "Google/Chrome for Testing/Application/chrome.exe",
                    "Chromium/Application/chrome.exe",
                    "Microsoft/Edge/Application/msedge.exe",
                ]
                .map(|tail| Path::new(&root).join(tail))
            })
            .collect();
        (
            fixed,
            &[
                ".cache/puppeteer-browsers/chrome/*/chrome-win*/chrome.exe",
                "AppData/Local/ms-playwright/chromium-*/chrome-win*/chrome.exe",
                "AppData/Local/ms-playwright/chromium_headless_shell-*/chrome-headless-shell-win*/chrome-headless-shell.exe",
            ],
        )
    } else {
        (
            [
                "usr/bin/google-chrome",
                "usr/bin/google-chrome-stable",
                "usr/bin/chromium",
                "usr/bin/chromium-browser",
                "snap/bin/chromium",
            ]
            .iter()
            .map(|tail| host.root.join(tail))
            .collect(),
            &[
                ".cache/puppeteer-browsers/chrome/*/chrome-linux*/chrome",
                ".cache/puppeteer/chrome/*/chrome-linux*/chrome",
                ".cache/ms-playwright/chromium-*/chrome-linux*/chrome",
                ".cache/ms-playwright/chromium_headless_shell-*/chrome-headless-shell-linux*/chrome-headless-shell",
            ],
        )
    }
}
