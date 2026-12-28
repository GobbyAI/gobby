//! Identify the installed agent that owns the bound terminal's foreground.
use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use gobby_core::process_identity::{process_descends_from, table};
use gobby_terminals::native_seat::recorded_cli;
use regex::Regex;
use serde_json::Value;

const PROVIDERS: [&str; 5] = ["agy", "claude", "codex", "droid", "grok"];
const SHELLS: [&str; 9] = [
    "ash", "bash", "csh", "dash", "fish", "ksh", "sh", "tcsh", "zsh",
];

pub(in crate::terminal_tools) enum Foreground {
    Agent(&'static str),
    BareShell,
    Unconfirmed,
}

pub(in crate::terminal_tools) struct Process {
    pub(in crate::terminal_tools) pid: u32,
    pub(in crate::terminal_tools) group: u32,
    pub(in crate::terminal_tools) birth: f64,
    pub(in crate::terminal_tools) binary: PathBuf,
    pub(in crate::terminal_tools) script: Option<PathBuf>,
}

impl Process {
    fn read(pid: u32, tty: &str, foreground: u32) -> Option<Self> {
        let born = table::start_time(pid)?;
        let facts = table::terminal_facts(pid)?;
        if facts.tty.as_deref() != Some(tty)
            || facts.pgid != foreground
            || facts.foreground_group != Some(foreground)
        {
            return None;
        }
        let binary = executable(pid)?;
        let script = (name(&binary) == Some("node"))
            .then(|| node_entrypoint(pid))
            .flatten();
        if table::start_time(pid)? != born || table::terminal_facts(pid)? != facts {
            return None;
        }
        Some(Self {
            pid,
            group: facts.pgid,
            birth: born,
            binary,
            script,
        })
    }
}

pub(super) fn inspect(shell: u32, context: Option<&Value>, runner: &Path) -> Foreground {
    let Some(facts) = table::terminal_facts(shell) else {
        return Foreground::Unconfirmed;
    };
    let (Some(group), Some(tty)) = (
        facts.foreground_group.filter(|group| *group > 0),
        facts.tty.as_deref(),
    ) else {
        return Foreground::Unconfirmed;
    };
    let Some(leader) = Process::read(group, tty, group) else {
        return Foreground::Unconfirmed;
    };
    let seat = context.and_then(Value::as_object).and_then(recorded_cli);
    let child = seat.and_then(|(pid, birth)| {
        (pid != leader.pid && process_descends_from(pid, Some(birth), leader.pid, leader.birth))
            .then(|| Process::read(pid, tty, group))
            .flatten()
    });
    let path = std::env::var_os("PATH");
    classify(&leader, child.as_ref(), seat, runner, path.as_deref())
}

pub(in crate::terminal_tools) fn classify(
    leader: &Process,
    child: Option<&Process>,
    seat: Option<(u32, f64)>,
    runner: &Path,
    path: Option<&OsStr>,
) -> Foreground {
    let command = name(&leader.binary);
    if command.is_some_and(|name| SHELLS.contains(&name)) {
        return Foreground::BareShell;
    }
    let Some(path) = path else {
        return Foreground::Unconfirmed;
    };
    if let Some(provider) = installed_agent(&leader.binary, path) {
        return Foreground::Agent(provider);
    }
    if command != Some("node") || leader.pid != leader.group {
        return Foreground::Unconfirmed;
    }
    let Some(script) = leader.script.as_deref().and_then(on_disk) else {
        return Foreground::Unconfirmed;
    };
    let Some((pid, birth)) = seat else {
        return Foreground::Unconfirmed;
    };
    let candidate = if on_disk(runner).as_ref() == Some(&script) {
        child
    } else {
        Some(leader)
    };
    let Some(owned) = candidate
        .filter(|p| p.pid == pid && p.group == leader.group && (p.birth - birth).abs() < 1.0)
    else {
        return Foreground::Unconfirmed;
    };
    if owned.pid != leader.pid {
        if let Some(provider) = installed_agent(&owned.binary, path) {
            return Foreground::Agent(provider);
        }
        if name(&owned.binary) != Some("node") {
            return Foreground::Unconfirmed;
        }
    }
    let npm_claude = launcher(path, "claude").as_deref().and_then(on_disk);
    let owned_script = owned.script.as_deref().and_then(on_disk);
    if owned_script.is_some() && npm_claude == owned_script {
        Foreground::Agent("claude")
    } else {
        Foreground::Unconfirmed
    }
}

fn name(path: &Path) -> Option<&str> {
    path.file_name()?.to_str()
}

fn on_disk(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() {
        return None;
    }
    let path = path.canonicalize().ok()?;
    path.is_file().then_some(path)
}

fn launcher(path: &OsStr, cli: &str) -> Option<PathBuf> {
    std::env::split_paths(path)
        .filter(|base| base.is_absolute())
        .map(|base| base.join(cli))
        .find(|candidate| {
            fs::metadata(candidate)
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        })
}

fn installed_agent(executable: &Path, path: &OsStr) -> Option<&'static str> {
    let running = on_disk(executable)?;
    for cli in PROVIDERS {
        let Some(launcher) = launcher(path, cli) else {
            continue;
        };
        let Some(installed) = on_disk(&launcher) else {
            continue;
        };
        if running == installed {
            return Some(cli);
        }
        let versioned = match cli {
            "claude" => version(name(&running).unwrap_or_default()),
            "grok" => grok_build(name(&running).unwrap_or_default()),
            _ => false,
        };
        if versioned && running.parent() == installed.parent() {
            return Some(cli);
        }
        if cli == "claude"
            && let Some(bundles) = claude_bundles(&installed)
        {
            let versions = bundles.parent();
            if claude_bundles(&running) == Some(bundles)
                || (versioned
                    && running.parent() == versions
                    && versions
                        .is_some_and(|root| follows_version_link(launcher, root, &installed)))
            {
                return Some(cli);
            }
        }
    }
    None
}

fn version(text: &str) -> bool {
    text.contains('.')
        && text.split('.').all(|component| {
            !component.is_empty() && component.bytes().all(|byte| byte.is_ascii_digit())
        })
}

fn grok_build(name: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^grok-[0-9]+(?:\.[0-9]+)+-[a-z0-9_]+-[a-z0-9_]+$")
            .expect("static version pattern")
    })
    .is_match(name)
}

fn claude_bundles(build: &Path) -> Option<&Path> {
    static RE: OnceLock<Regex> = OnceLock::new();
    if !build.ends_with("claude.app/Contents/MacOS/claude") {
        return None;
    }
    let bundle = build.ancestors().nth(4)?;
    let bundles = bundle.parent()?;
    let matched = RE.get_or_init(|| {
        Regex::new(r"^[0-9]+(?:\.[0-9]+)+@[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+$")
            .expect("static bundle pattern")
    });
    (bundles.ends_with("bundles") && matched.is_match(name(bundle)?)).then_some(bundles)
}

fn follows_version_link(mut launcher: PathBuf, versions: &Path, installed: &Path) -> bool {
    let mut visited = HashSet::new();
    let mut version_link = false;
    while let Some(parent) = launcher.parent().and_then(|dir| dir.canonicalize().ok()) {
        let Some(filename) = launcher.file_name() else {
            return false;
        };
        let path = parent.join(filename);
        if path == installed {
            return version_link;
        }
        if !visited.insert(path.clone()) {
            return false;
        }
        let Ok(target) = path.read_link() else {
            return false;
        };
        version_link |= parent == versions && name(&path).is_some_and(version);
        launcher = parent.join(target);
    }
    false
}

fn node_entrypoint(pid: u32) -> Option<PathBuf> {
    let argv = table::cmdline(pid)?;
    if name(Path::new(argv.first()?)) != Some("node") {
        return None;
    }
    let script = PathBuf::from(argv.get(1)?);
    script.is_absolute().then_some(script)
}

#[cfg(target_os = "linux")]
fn executable(pid: u32) -> Option<PathBuf> {
    fs::read_link(Path::new("/proc").join(pid.to_string()).join("exe")).ok()
}

#[cfg(target_os = "macos")]
fn executable(pid: u32) -> Option<PathBuf> {
    use std::ffi::{CStr, OsStr};
    use std::os::unix::ffi::OsStrExt;

    let pid = i32::try_from(pid).ok()?;
    let mut path = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: the libproc call writes at most the supplied buffer length.
    let read = unsafe { libc::proc_pidpath(pid, path.as_mut_ptr().cast(), path.len() as u32) };
    if read <= 0 {
        return None;
    }
    let bytes = CStr::from_bytes_until_nul(&path).ok()?.to_bytes();
    Some(PathBuf::from(OsStr::from_bytes(bytes)))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn executable(_pid: u32) -> Option<PathBuf> {
    None
}
