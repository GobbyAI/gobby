//! Executable resolution, environment policy and the owned child launch.
//!
//! Ports `src/gobby/utils/daemon_git.py:104-139`, `src/gobby/utils/spawn.py:57-71` and
//! `src/gobby/utils/git.py:139-153`.

use std::ffi::{OsStr, OsString};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};

use super::{EnvVars, GIT_FALLBACK_PATHS, GIT_OPTIONAL_LOCKS_ENV, SpawnFailure};

const GIT: &str = "git";

#[cfg(unix)]
const PATH_SEPARATOR: char = ':';
#[cfg(windows)]
const PATH_SEPARATOR: char = ';';

/// `os.defpath`, which `os.get_exec_path` uses for an environment without PATH.
#[cfg(unix)]
const DEFAULT_EXEC_PATH: &str = "/bin:/usr/bin";
#[cfg(windows)]
const DEFAULT_EXEC_PATH: &str = ".;C:\\bin";

/// Return the environment a Git child receives (see the facade's documentation).
pub fn spawn_environment(
    base: &[(OsString, OsString)],
    explicit: Option<&[(OsString, OsString)]>,
) -> EnvVars {
    let mut env: EnvVars = match explicit {
        Some(vars) => vars.to_vec(),
        None => {
            let mut env = base.to_vec();
            let path = lookup(base, "PATH");
            // `shutil.which("git")` with the process PATH, or the system default
            // search path when PATH is absent (git.py:143).
            let search = match path {
                Some(path) => Some(path.to_os_string()),
                None => system_search_path(),
            };
            if search
                .as_deref()
                .and_then(|search| which(GIT, search))
                .is_none()
            {
                let current = path
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let mut parts: Vec<String> = current
                    .split(PATH_SEPARATOR)
                    .filter(|part| !part.is_empty())
                    .map(str::to_owned)
                    .collect();
                for fallback in GIT_FALLBACK_PATHS {
                    if !parts.iter().any(|part| part == fallback) {
                        parts.push(fallback.to_owned());
                    }
                }
                set(
                    &mut env,
                    "PATH",
                    parts.join(&PATH_SEPARATOR.to_string()).into(),
                );
            }
            env
        }
    };
    // The daemon sets this at startup, so every child inherits it (runner.py:99).
    set(&mut env, GIT_OPTIONAL_LOCKS_ENV, "0".into());
    override_configuration(&mut env);
    env
}

/// Turns the file monitor and signature display off, after the configuration `env` already
/// carries in its `GIT_CONFIG_COUNT` entries. Git applies `GIT_CONFIG_PARAMETERS` after those, so
/// it is removed.
fn override_configuration(env: &mut EnvVars) {
    env.retain(|(name, _)| name != "GIT_CONFIG_PARAMETERS");
    // Git refuses a count it cannot read as a C `int`.
    let mut count = lookup(env, "GIT_CONFIG_COUNT")
        .and_then(|count| count.to_str()?.parse::<i32>().ok())
        .filter(|count| (0..i32::MAX - 1).contains(count))
        .unwrap_or(0);
    for key in ["core.fsmonitor", "log.showSignature"] {
        set(env, &format!("GIT_CONFIG_KEY_{count}"), key.into());
        set(env, &format!("GIT_CONFIG_VALUE_{count}"), "false".into());
        count += 1;
    }
    set(env, "GIT_CONFIG_COUNT", count.to_string().into());
}

fn lookup<'a>(env: &'a [(OsString, OsString)], key: &str) -> Option<&'a OsStr> {
    env.iter()
        .rev()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.as_os_str())
}

fn set(env: &mut EnvVars, key: &str, value: OsString) {
    env.retain(|(name, _)| name != key);
    env.push((key.into(), value));
}

/// `os.confstr("CS_PATH")`, falling back to `os.defpath` (`shutil.which`).
fn system_search_path() -> Option<OsString> {
    #[cfg(unix)]
    {
        let mut buffer = vec![0u8; 1024];
        // SAFETY: `confstr` writes at most `buffer.len()` bytes, including the NUL,
        // into the live buffer and returns the full length it needs.
        let needed =
            unsafe { libc::confstr(libc::_CS_PATH, buffer.as_mut_ptr().cast(), buffer.len()) };
        if needed > 0 && needed <= buffer.len() {
            buffer.truncate(needed - 1);
            return Some(String::from_utf8_lossy(&buffer).into_owned().into());
        }
    }
    Some(DEFAULT_EXEC_PATH.into())
}

/// `shutil.which(name, path=search)`: the first existing, executable non-directory.
fn which(name: &str, search: &OsStr) -> Option<PathBuf> {
    if search.is_empty() {
        return None;
    }
    let search = search.to_string_lossy();
    search
        .split(PATH_SEPARATOR)
        .map(|dir| Path::new(dir).join(name))
        .find(|candidate| is_executable(candidate))
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `c_path` is a valid NUL-terminated string for the duration of the call.
    let executable = unsafe { libc::access(c_path.as_ptr(), libc::X_OK) == 0 };
    executable && path.exists() && !path.is_dir()
}

#[cfg(windows)]
fn is_executable(path: &Path) -> bool {
    path.is_file() || path.with_extension("exe").is_file()
}

/// `os.path.abspath`: join with the current directory and fold `.` and `..` lexically.
pub(super) fn absolute(path: &Path) -> std::io::Result<PathBuf> {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut out = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !matches!(
                    out.components().next_back(),
                    None | Some(Component::RootDir | Component::Prefix(_))
                ) {
                    out.pop();
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    Ok(out)
}

/// What one launch needs: the absolute cwd, Git's arguments and the child environment.
pub(super) struct SpawnPlan {
    pub cwd: PathBuf,
    pub args: Vec<OsString>,
    pub env: EnvVars,
    /// Holds the launch, as the slow-spawn test's patched `_spawn_git` does
    /// (`tests/utils/test_daemon_git.py:test_deadline_includes_slow_spawn`).
    #[cfg(test)]
    pub spawn_delay: std::time::Duration,
}

/// Start Git in `cwd` as the leader of its own process group.
///
/// POSIX runs `git -C <cwd> args` with `process_group(0)` and no `pre_exec`, so std
/// launches with posix_spawn and never forks the daemon. Windows launches the direct
/// child with the original argv and its cwd set, as Python's Popen fallback does
/// (`daemon_git.py:131-139`).
pub(super) fn spawn_child(
    plan: &SpawnPlan,
    stdin: Stdio,
    stdout: Stdio,
    stderr: Stdio,
) -> Result<Child, SpawnFailure> {
    #[cfg(test)]
    std::thread::sleep(plan.spawn_delay);
    if !plan.cwd.is_dir() {
        // Callers read a missing directory as Git never starting (daemon_git.py:118-120).
        return Err(SpawnFailure::MissingCwd(plan.cwd.clone()));
    }
    #[cfg(unix)]
    let mut command = {
        let exec_path =
            lookup(&plan.env, "PATH").map_or_else(|| DEFAULT_EXEC_PATH.into(), OsStr::to_os_string);
        let executable =
            which(GIT, &exec_path).ok_or_else(|| SpawnFailure::MissingExecutable(GIT.into()))?;
        let executable =
            absolute(&executable).map_err(|error| SpawnFailure::Os(error.to_string()))?;
        let mut command = Command::new(executable);
        command.arg("-C").arg(&plan.cwd);
        command
    };
    #[cfg(windows)]
    let mut command = {
        let mut command = Command::new(GIT);
        command.current_dir(&plan.cwd);
        command
    };
    command
        .args(&plan.args)
        .env_clear()
        .envs(plan.env.iter().map(|(key, value)| (key, value)))
        .stdin(stdin)
        .stdout(stdout)
        .stderr(stderr);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    command
        .spawn()
        .map_err(|error| SpawnFailure::Os(error.to_string()))
}

/// Kill the owned process group, falling back to the direct child (daemon_git.py:776-789).
pub(super) fn kill_group(child: &mut Child) {
    #[cfg(unix)]
    {
        if let Ok(pid) = libc::pid_t::try_from(child.id()) {
            // SAFETY: `pid` leads the process group this runner created and has not been
            // reaped, because only the owning worker waits on it.
            if unsafe { libc::killpg(pid, libc::SIGKILL) } == 0 {
                return;
            }
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                return;
            }
        }
    }
    let _ = child.kill();
}

/// Python's `returncode`: the exit code, or the negated signal number.
pub(super) fn exit_code(status: ExitStatus) -> i32 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return -signal;
        }
    }
    status.code().unwrap_or(-1)
}
