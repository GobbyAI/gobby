//! The sealed CLI observer's sandbox: the stub-first `PATH` and the per-case timeout.
//!
//! Both mirror the Python recorder's CLI sandbox (`tests/contracts/recorder_v3_cli.py`), so a
//! replayed CLI case runs as its recording ran:
//!
//! - The sandbox root holds a stub directory with one argv-capturing stub per external tool that
//!   `tests/contracts/cli_stubs/tools.json` lists, the list Python reads. Each stub runs
//!   `tests/contracts/cli_stubs/argv_stub.py` under the checkout's venv interpreter in isolated
//!   mode, appending its argv to the sandbox's capture file, which the run reads back once the
//!   child ends ([`captured_argv`]). The child's `PATH` is that stub
//!   directory, then the checkout's venv `bin`, then the system directories, and a run is refused
//!   before its child starts when any listed tool resolves anywhere but its stub.
//! - The child leads its own process group and gets the case's `invocation.timeout_s` (a positive
//!   number, else [`CLI_TIMEOUT_SECONDS`]). On expiry the whole group is killed, and the run is a
//!   [`CliRun`] whose `timed_out` is true and whose stderr ends with the notice Python writes,
//!   naming the case's raw argv.
//! - The home holds one native binary, the checkout's own gdaemon build, hard-linked to
//!   `<home>/.gobby/bin/gdaemon` and `<home>/bin/gdaemon` from one read-only copy that every case
//!   home shares ([`install_gdaemon`]), and the checkout, its venv and the venv
//!   interpreter's base prefix are declared roots of the run's text aliases ([`host_roots`]).
//!   A checkout with no venv interpreter is a [`HostRootError::MissingInterpreter`] naming the
//!   path and `uv sync --frozen`, which the replay reports as its typed missing CLI error.
//! - The home's `machine_id` file holds the machine the isolated daemon of the run runs as,
//!   Python's `SANDBOX_MACHINE_ID` ([`write_machine_id`]), so the CLI and its daemon run as one
//!   machine, the one a family seed registers.

use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::cli_observe::RunWitness;
use super::cli_send_policy::UNINSTALLED_HOME_KEY;
use super::db_delta::Row;
use super::{DriverError, shape};

#[path = "cli_sandbox/edge.rs"]
mod edge;
#[cfg(test)]
#[path = "cli_sandbox/edge_tests.rs"]
mod edge_tests;
#[cfg(test)]
#[path = "cli_sandbox/tests.rs"]
mod tests;

pub(super) use edge::{ChildRelay, CliEdge, ClosedEdge, edge_env};

/// The timeout of a case whose invocation gives none, as Python's `CLI_TIMEOUT_SECONDS`.
pub(super) const CLI_TIMEOUT_SECONDS: f64 = 120.0;
/// The stub directory under the sandbox root, first on the child's `PATH`.
pub(super) const STUB_DIR_NAME: &str = "stub-bin";
/// The stubs' shared capture file, under the sandbox root and outside its home.
const CAPTURE_FILE_NAME: &str = "external-argv.jsonl";
/// The system directories after the venv on the child's `PATH`, as Python's `SYSTEM_PATH_DIRS`.
const SYSTEM_PATH_DIRS: [&str; 4] = ["/usr/bin", "/bin", "/usr/sbin", "/sbin"];
const CONTRACTS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/contracts");
const VENV_BIN: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../.venv/bin");
/// How often a running child is polled for its exit.
const POLL: Duration = Duration::from_millis(10);
/// The checkout's own gdaemon build, the binary the Python sandbox installs from
/// `build_checkout_gdaemon`.
const GDAEMON_BIN: &str = env!("CARGO_BIN_EXE_gdaemon");
/// The checkout root, before it is resolved.
const CHECKOUT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");

/// The directory under the system temp directory that holds one shared gdaemon copy per build.
const SHARED_GDAEMON_DIR: &str = "gobby-cli-sandbox-gdaemon";

/// The home's bin directories, as Python's `INSTALL_BIN_DIR` and `MANAGED_BIN_DIR`: `bin`
/// (`GOBBY_HOME/bin`, where the CLI's install check looks for gdaemon) and `.gobby/bin`
/// (`HOME/.gobby/bin`, where its native binary resolver looks first).
const BIN_DIRS: [&str; 2] = ["bin", ".gobby/bin"];
/// The two files the CLI's install check reads, relative to the sealed home, as Python's
/// `UNINSTALLED_HOME_FILES`: the only files an `uninstalled_home` case removes.
const UNINSTALLED_HOME_FILES: [&str; 2] = ["bootstrap.yaml", "bin/gdaemon"];

/// Hard-link the shared copy of the checkout's gdaemon ([`shared_gdaemon`]) to
/// `<home>/.gobby/bin/gdaemon`, where the CLI's native binary resolver looks first, so a verb
/// that opens the hub applies schema with the code under test, and to `<home>/bin/gdaemon`, where
/// its install check looks, so both name one file. Every case home links the same read-only
/// file, so no case copies the binary again. A home whose `bin`, `.gobby` or `.gobby/bin` is a
/// link or leads out of the run root (the home's parent) is refused before anything is written.
pub(super) fn install_gdaemon(home: &Path) -> Result<(), String> {
    check_bin_layout(home)?;
    let shared = shared_gdaemon()?;
    for relative in BIN_DIRS {
        let bin = home.join(relative);
        std::fs::create_dir_all(&bin)
            .map_err(|error| format!("the bin directory {relative}: {error}"))?;
        std::fs::hard_link(shared, bin.join("gdaemon"))
            .map_err(|error| format!("the shared gdaemon {}: {error}", shared.display()))?;
    }
    Ok(())
}

/// Refuse a home whose `bin`, `.gobby` or `.gobby/bin` is a link, or resolves outside the run
/// root that holds the home, as Python's `_check_bin_layout` refuses it.
fn check_bin_layout(home: &Path) -> Result<(), String> {
    let root = home
        .parent()
        .ok_or_else(|| format!("the CLI home {} has no run root", home.display()))?
        .canonicalize()
        .map_err(|error| format!("the run root of {}: {error}", home.display()))?;
    for relative in ["bin", ".gobby", ".gobby/bin"] {
        let path = home.join(relative);
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.file_type().is_symlink() {
            return Err(format!(
                "the CLI home's {relative} is a link that may leave the run root"
            ));
        }
        let resolved = path
            .canonicalize()
            .map_err(|error| format!("the CLI home's {relative}: {error}"))?;
        if !resolved.starts_with(&root) {
            return Err(format!(
                "the CLI home's {relative} leaves the run root {}",
                root.display()
            ));
        }
    }
    Ok(())
}

/// The one copy of the checkout's gdaemon every case home links, made once per build: a
/// read-only file named by the build's SHA-256 under [`SHARED_GDAEMON_DIR`] in the system temp
/// directory, the filesystem the case sandboxes live on. A copy is staged under a unique name
/// and published without replacing an existing one, so concurrent test processes all link the
/// same file. This process hashes the build once.
fn shared_gdaemon() -> Result<&'static Path, String> {
    static SHARED: OnceLock<Result<PathBuf, String>> = OnceLock::new();
    SHARED
        .get_or_init(|| {
            publish_shared_gdaemon()
                .map_err(|error| format!("the shared copy of {GDAEMON_BIN}: {error}"))
        })
        .as_deref()
        .map_err(Clone::clone)
}

fn publish_shared_gdaemon() -> std::io::Result<PathBuf> {
    use sha2::{Digest, Sha256};

    let mut hasher = Sha256::new();
    std::io::copy(&mut std::fs::File::open(GDAEMON_BIN)?, &mut hasher)?;
    let dir = std::env::temp_dir().join(SHARED_GDAEMON_DIR);
    std::fs::create_dir_all(&dir)?;
    let shared = dir.join(format!("gdaemon-{:x}", hasher.finalize()));
    if shared.is_file() {
        return Ok(shared);
    }
    let staged = tempfile::Builder::new()
        .prefix(".gdaemon-staged-")
        .tempfile_in(&dir)?;
    std::fs::copy(GDAEMON_BIN, staged.path())?;
    std::fs::set_permissions(staged.path(), std::fs::Permissions::from_mode(0o555))?;
    match staged.persist_noclobber(&shared) {
        Ok(_) => Ok(shared),
        Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => Ok(shared),
        Err(error) => Err(error.error),
    }
}

/// Remove the install a case's `uninstalled_home` key asks to remove from its sealed `home`, as
/// Python's `uninstall_case_home` does. Only `bootstrap.yaml` and `bin/gdaemon` of `home` are
/// ever removed. The key's one admitted value is `true`; any other value is refused, as is a
/// removal through a link (`bin`, `bootstrap.yaml` or `bin/gdaemon` planted as one), before
/// anything is removed.
pub(super) fn uninstall_case_home(home: &Path, invocation: &Value) -> Result<(), String> {
    let Some(value) = invocation.get(UNINSTALLED_HOME_KEY) else {
        return Ok(());
    };
    if value != &Value::Bool(true) {
        return Err(format!(
            "{UNINSTALLED_HOME_KEY} must be true; it names no path"
        ));
    }
    for relative in ["bin", "bootstrap.yaml", "bin/gdaemon"] {
        let linked = std::fs::symlink_metadata(home.join(relative))
            .is_ok_and(|metadata| metadata.file_type().is_symlink());
        if linked {
            return Err(format!(
                "the CLI home's {relative} is a link; {UNINSTALLED_HOME_KEY} removes nothing \
                 through one"
            ));
        }
    }
    for relative in UNINSTALLED_HOME_FILES {
        match std::fs::remove_file(home.join(relative)) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("the CLI home's {relative}: {error}")),
        }
    }
    Ok(())
}

/// The machine every CLI case runs as, Python's `SANDBOX_MACHINE_ID`: the isolated daemon's own
/// machine, which `tests/contracts/cli_machine_identity.json` pins for both sides.
const SANDBOX_MACHINE_ID: &str = "21000000-0000-4000-8000-000000000002";

/// Write [`SANDBOX_MACHINE_ID`] to `<home>/machine_id` at mode 0600, where the CLI's machine id
/// resolver reads it.
pub(super) fn write_machine_id(home: &Path) -> Result<(), String> {
    let path = home.join("machine_id");
    write_private(&path, SANDBOX_MACHINE_ID.as_bytes())
        .map_err(|error| format!("the machine id {}: {error}", path.display()))
}

/// Write `data` to `path`, created at mode 0600 and held there, as Python's `_write_private`.
pub(super) fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .and_then(|mut file| file.write_all(data))
        .and_then(|()| std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)))
}

/// The bytes of the envelope key file `path` a sealed home is to hold as its own `.secret_kek`,
/// read once it is checked as Python's `_check_envelope_key` checks it: a path that is a link, is
/// not a regular file, or lies under the account's home (`HOME`) is refused. The refusal names
/// the path, never the key.
pub(super) fn sealed_envelope_key(path: &Path) -> Result<Vec<u8>, String> {
    let metadata = std::fs::symlink_metadata(path)
        .map_err(|error| format!("the envelope key {}: {error}", path.display()))?;
    if metadata.file_type().is_symlink() {
        return Err(format!(
            "the envelope key {} is a link, not a file of its own",
            path.display()
        ));
    }
    if !metadata.is_file() {
        return Err(format!("the envelope key {} is not a file", path.display()));
    }
    let resolved = path
        .canonicalize()
        .map_err(|error| format!("the envelope key {}: {error}", path.display()))?;
    let account = std::env::var_os("HOME")
        .map(PathBuf::from)
        .and_then(|home| home.canonicalize().ok());
    if account.is_some_and(|account| resolved.starts_with(account)) {
        return Err(format!(
            "the envelope key {} lies under the real home",
            resolved.display()
        ));
    }
    std::fs::read(&resolved)
        .map_err(|error| format!("the envelope key {}: {error}", resolved.display()))
}

/// A host root the sealed CLI sandbox cannot derive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum HostRootError {
    /// The checkout's venv interpreter does not exist.
    MissingInterpreter { path: PathBuf },
    /// Any other failure, as its message.
    Unresolved(String),
}

impl std::fmt::Display for HostRootError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingInterpreter { path } => write!(
                f,
                "no venv interpreter at {}; run `uv sync --frozen` in the checkout",
                path.display()
            ),
            Self::Unresolved(detail) => f.write_str(detail),
        }
    }
}

impl HostRootError {
    /// This error as the replay's error for the case named `case`: a missing interpreter is the
    /// replay's typed missing CLI error naming the interpreter, any other failure a shape error.
    pub(super) fn into_driver_error(self, case: &str) -> DriverError {
        match self {
            Self::MissingInterpreter { path } => DriverError::MissingCli {
                case: case.to_owned(),
                path,
            },
            Self::Unresolved(_) => shape(format!("{case}: {self}")),
        }
    }
}

/// The venv interpreter `python`'s `sys.base_prefix`, as it reports it in isolated mode with an
/// empty environment. An interpreter path that names no file is
/// [`HostRootError::MissingInterpreter`].
pub(super) fn interpreter_prefix(python: &Path) -> Result<String, HostRootError> {
    if !python.exists() {
        return Err(HostRootError::MissingInterpreter {
            path: python.to_path_buf(),
        });
    }
    let output = Command::new(python)
        .args(["-I", "-c", "import sys; print(sys.base_prefix)"])
        .env_clear()
        .stdin(Stdio::null())
        .output()
        .map_err(|error| {
            HostRootError::Unresolved(format!(
                "the venv interpreter {}: {error}",
                python.display()
            ))
        })?;
    String::from_utf8(output.stdout)
        .ok()
        .filter(|_| output.status.success())
        .map(|text| text.trim_end().to_owned())
        .filter(|text| !text.is_empty())
        .ok_or_else(|| {
            HostRootError::Unresolved(format!(
                "the venv interpreter {} reports no base prefix",
                python.display()
            ))
        })
}

/// The host paths CLI output can name, as Python's `cli_run_text` declares them: the resolved
/// checkout, its venv, and the venv interpreter's `sys.base_prefix` ([`interpreter_prefix`]).
pub(super) fn host_roots() -> Result<[(&'static str, String); 3], HostRootError> {
    static ROOTS: OnceLock<Result<[(&'static str, String); 3], HostRootError>> = OnceLock::new();
    ROOTS
        .get_or_init(|| {
            let checkout = Path::new(CHECKOUT).canonicalize().map_err(|error| {
                HostRootError::Unresolved(format!("the checkout root {CHECKOUT}: {error}"))
            })?;
            let venv = checkout.join(".venv");
            let prefix = interpreter_prefix(&venv.join("bin/python"))?;
            Ok([
                ("checkout", checkout.to_string_lossy().into_owned()),
                ("venv", venv.to_string_lossy().into_owned()),
                ("interpreter", prefix),
            ])
        })
        .clone()
}

/// One CLI run: its `{exit, stdout, stderr}` response, whether its timeout expired, and the
/// `{"tool", "argv"}` calls its stubbed external tools captured, which the sealed run reads from
/// its sandbox's capture file ([`captured_argv`]), and the before and after rows of each
/// `db_delta` entry's table that the sealed run read from its run database. A sealed run also
/// carries the witness of the child it launched; a bare [`run_with_timeout`] result carries none.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct CliRun {
    pub response: Value,
    pub timed_out: bool,
    pub external_argv: Vec<Value>,
    pub file_effects: Vec<(usize, Value)>,
    pub db_snapshots: Vec<(Vec<Row>, Vec<Row>)>,
    pub witness: Option<RunWitness>,
}

/// The case's `timeout_s` (a positive number), or [`CLI_TIMEOUT_SECONDS`] when it gives none.
pub(super) fn invocation_timeout(invocation: &Value) -> Result<f64, String> {
    match invocation.get("timeout_s") {
        None => Ok(CLI_TIMEOUT_SECONDS),
        Some(Value::Number(number)) => number
            .as_f64()
            .filter(|seconds| *seconds > 0.0 && seconds.is_finite())
            .ok_or_else(|| format!("invocation timeout_s must be a positive number, not {number}")),
        Some(other) => Err(format!(
            "invocation timeout_s must be a positive number, not {other}"
        )),
    }
}

/// The external tools a CLI case may reach, read from the list the Python sandbox reads.
fn stub_tools() -> Result<Vec<String>, String> {
    let path = Path::new(CONTRACTS).join("cli_stubs/tools.json");
    let text = std::fs::read_to_string(&path).map_err(|error| {
        format!(
            "the CLI stub tools {} cannot be read: {error}",
            path.display()
        )
    })?;
    serde_json::from_str(&text).map_err(|error| {
        format!(
            "the CLI stub tools {} are not a name list: {error}",
            path.display()
        )
    })
}

/// `text` quoted for a POSIX shell word.
fn shell_word(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// Write one argv-capturing stub per listed tool under `root`, and return the child's `PATH`.
///
/// The run is refused when any listed tool resolves anywhere but its stub on that `PATH`.
pub(super) fn stub_path(root: &Path) -> Result<String, String> {
    let stubs = root.join(STUB_DIR_NAME);
    std::fs::create_dir_all(&stubs).map_err(|error| format!("the stub directory: {error}"))?;
    let capture = root.join(CAPTURE_FILE_NAME);
    let python = Path::new(VENV_BIN).join("python");
    let argv_stub = Path::new(CONTRACTS).join("cli_stubs/argv_stub.py");
    let tools = stub_tools()?;
    for tool in &tools {
        let command = [
            python.to_string_lossy().as_ref(),
            "-I",
            argv_stub.to_string_lossy().as_ref(),
            tool,
            capture.to_string_lossy().as_ref(),
        ]
        .map(shell_word)
        .join(" ");
        let stub = stubs.join(tool);
        std::fs::write(&stub, format!("#!/bin/sh\nexec {command} \"$@\"\n"))
            .and_then(|()| std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)))
            .map_err(|error| format!("the stub {tool}: {error}"))?;
    }
    let directories: Vec<PathBuf> = [stubs.clone(), PathBuf::from(VENV_BIN)]
        .into_iter()
        .chain(SYSTEM_PATH_DIRS.iter().map(PathBuf::from))
        .collect();
    for tool in &tools {
        let resolved = directories
            .iter()
            .map(|directory| directory.join(tool))
            .find(|candidate| is_executable(candidate));
        if resolved.as_deref() != Some(stubs.join(tool).as_path()) {
            return Err(format!(
                "the external tool {tool} resolves to {resolved:?}, not its stub under {}",
                stubs.display()
            ));
        }
    }
    let path = std::env::join_paths(&directories).map_err(|error| format!("the PATH: {error}"))?;
    Ok(path.to_string_lossy().into_owned())
}

/// Each `{"tool", "argv"}` call the stubs under `root` appended to its capture file, in call
/// order: none when no stub ran, and an error naming the line when one is not JSON.
pub(super) fn captured_argv(root: &Path) -> Result<Vec<Value>, String> {
    let capture = root.join(CAPTURE_FILE_NAME);
    let text = match std::fs::read_to_string(&capture) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("the stub capture {}: {error}", capture.display())),
    };
    text.lines()
        .filter(|line| !line.is_empty())
        .enumerate()
        .map(|(index, line)| {
            serde_json::from_str(line).map_err(|error| {
                format!(
                    "the stub capture {} call {} is not JSON: {error}",
                    capture.display(),
                    index + 1
                )
            })
        })
        .collect()
}

fn is_executable(path: &Path) -> bool {
    path.metadata()
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

fn drain(pipe: Option<impl Read + Send + 'static>) -> JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(mut pipe) = pipe {
            // A read error ends the capture with what was read; the exit status still reports.
            let _ = pipe.read_to_end(&mut bytes);
        }
        bytes
    })
}

/// Kill `child`'s whole process group, which it leads.
fn kill_group(child: &Child) {
    if let Ok(pid) = libc::pid_t::try_from(child.id()) {
        // SAFETY: the pid is this run's own child, which leads its own process group
        // (`process_group(0)`) and has not yet been reaped, so the group id names only it and
        // what it started.
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
        }
    }
}

/// Run `command` with `stdin` (the empty string when the case gives none) and `timeout_s`.
///
/// The child leads its own process group, so an expired timeout kills everything it started and
/// its pipes close; the expiry is returned as a timed-out run whose stderr ends with a notice
/// naming `shown_argv`, the case's raw argv. The run knows no sandbox, so its `external_argv` is
/// empty and the caller fills it from its sandbox's capture file.
pub(super) fn run_with_timeout(
    mut command: Command,
    stdin: Option<&str>,
    timeout_s: f64,
    shown_argv: &[String],
) -> std::io::Result<CliRun> {
    command
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn()?;
    let stdout = drain(child.stdout.take());
    let stderr = drain(child.stderr.take());
    // The stdin is written on its own thread, so a child that never reads it still meets its
    // timeout. The pipe closes when the thread ends, which is the child's end of input.
    let input = stdin.unwrap_or_default().as_bytes().to_vec();
    let mut pipe = child.stdin.take();
    let writer = std::thread::spawn(move || {
        if let Some(pipe) = pipe.as_mut() {
            // A child that exits without reading its stdin closes the pipe; that is not a failure.
            let _ = pipe.write_all(&input);
        }
    });
    // A timeout too large for an `Instant` never expires.
    let deadline = Duration::try_from_secs_f64(timeout_s)
        .ok()
        .and_then(|timeout| Instant::now().checked_add(timeout));
    let (status, timed_out) = loop {
        if let Some(status) = child.try_wait()? {
            break (status, false);
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            kill_group(&child);
            break (child.wait()?, true);
        }
        std::thread::sleep(POLL);
    };
    // The writer ends once the child, or its killed group, closes the pipe's read end.
    let _ = writer.join();
    let text = |handle: JoinHandle<Vec<u8>>| {
        String::from_utf8_lossy(&handle.join().unwrap_or_default()).into_owned()
    };
    let (stdout, mut stderr) = (text(stdout), text(stderr));
    if timed_out {
        stderr.push_str(&format!(
            "gobby {} timed out after {timeout_s:?}s\n",
            shown_argv.join(" ")
        ));
    }
    let exit = status
        .code()
        .or_else(|| status.signal().map(|signal| -signal))
        .unwrap_or(-1);
    Ok(CliRun {
        response: json!({"exit": exit, "stdout": stdout, "stderr": stderr}),
        timed_out,
        external_argv: Vec::new(),
        file_effects: Vec::new(),
        db_snapshots: Vec::new(),
        witness: None,
    })
}
